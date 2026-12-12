# Daemon lifecycle and follower measurements

This screen measures the Rust daemon with durable storage, shell execution,
and independent socket followers. It does not establish whole-harness parity
with Pi, Codex, or FX. The earlier streaming-only results measure different work.

Measured 2026-09-14 America/New_York (captures dated 2026-09-15 UTC), on Cabal,
Linux x86_64, external power, Python 3.14.7 and psutil 7.2.2. All 24 runs passed,
including six excluded warmups. Every run reached its requested provider
concurrency, validated the expected history and tool results, and had no quality
warnings. Socket runs also passed follower/replay equality checks.

## Results

Medians of three measured runs. Memory is sampled peak RSS in MiB; CPU is
observed cumulative seconds for the daemon plus descendants over the entire
lifecycle workload, including restart.

| Transport | Agents | Daemon RSS | Total tree RSS (range) | Tree CPU s | Peak processes | Peak tree threads |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Stdio | 1 | 9.42 | 19.25 (19.16–19.38) | 0.04 | 3 | 6 |
| Stdio | 8 | 9.98 | 88.38 (88.37–88.39) | 0.24 | 17 | 20 |
| Stdio | 32 | 12.86 | 168.94 (167.86–169.22) | 0.79 | 33 | 36 |
| Socket | 1 | 9.59 | 19.39 (19.36–19.41) | 0.04 | 3 | 4 |
| Socket | 8 | 10.45 | 88.48 (88.36–88.89) | 0.25 | 17 | 18 |
| Socket | 32 | 13.32 | 168.58 (168.54–168.87) | 0.78 | 33 | 34 |

At 32 agents, socket daemon peaks ranged from 13.28 to 13.34 MiB. The bulk of
the summed target RSS belonged to tool descendants: at most 16 shell/sleep pairs
ran concurrently. Summed RSS can count shared pages more than once; these are
not PSS or unique physical-memory measurements. The results support retaining
explicit tool-concurrency limits and measuring tool costs separately from the
agent loop. They do not demonstrate that arbitrary tools fit this footprint.

Median observed turn p99 was 1,064 ms for the 32-agent socket case, with run
p99 values from 1,045 to 1,177 ms. Stdio run p99 ranged from 1,050 to 1,766 ms.
These are small synthetic samples, not production tail-latency estimates or
evidence that one transport is faster. The provider deliberately delays tokens
and the shell deliberately sleeps. The socket provider's median peak RSS was
29.62 MiB at 32 agents, outside the charged target tree.

## Follow-up: shared versus private memory

A separate 32-agent socket screen on the same Linux runner enables
`--memory-detail`. One warmup and two measured runs all passed, each reaching
32 simultaneous provider requests and 33 target processes. All 53 measured
samples had readable detailed counters. The workload and tool registry match
the socket case above; the extra counter collection changes observer overhead.

| Sampled peak, MiB | Measured run 1 | Measured run 2 |
| --- | ---: | ---: |
| Summed target RSS | 168.82 | 168.83 |
| Target PSS | 18.36 | 18.59 |
| Target private memory (USS) | 15.94 | 16.38 |
| Daemon RSS | 13.40 | 13.63 |

PSS apportions shared resident pages among the processes mapping them. USS counts
private resident pages. These are entire target-tree counters, including the
daemon and tool descendants. PSS is not a hard bound on physical memory freed
when a workload exits; kernel allocations, unmapped file cache, and other
processes are outside it. Samples are not atomic or exhaustive transient peaks.

This corrects the interpretation of summed RSS. It is not a ninefold memory
optimization, and it does not predict the footprint of compilers, browsers, or
other real tools. Native read/write/edit tools avoid spawning a process for
common file operations. Arbitrary external programs still own their allocations;
the existing 16-shell concurrency cap bounds simultaneously admitted tool calls,
not the descendants or memory each command can create.

Capture: `.local/memory-detail-cabal/.local/memory-detail`, dated
2026-09-15T01:11:49Z, from source `31ed8e62152d` plus the working-tree snapshot.
Binary SHA-256: `d2be39058f04841f40cecaebc5017fb56e84fcce132c61ccfa33387073b9519c`.
Observer SHA-256: `dce0b7ebb97edb7feeef672c933577d0cd0258bd8359f8394b3d7bd2a4e5e1c1`.
This binary precedes the output-buffer optimization below; it must not be used
as evidence of that optimization's effect on daemon RSS or PSS.

## Parked turns

Observed 2026-09-15 on Darwin arm64 (10 logical CPUs, 32 GiB, external power)
with an ad hoc probe, not the lifecycle screen: one stdio daemon with
`echo,shell,wait` and `--max-active 0`; one anchor bot whose model call is held
open by the synthetic provider; N bots each submitting one turn whose only tool
call is `wait` on the anchor's turn handle. Daemon RSS was sampled by psutil
after all bots existed (baseline), one second after the Nth `turn_waiting`
event, and one second after the anchor was released and every waiter finished.

| Parked turns | Baseline RSS | Parked RSS | Bytes per parked turn | Threads | After all finished |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 500 | 10.69 MiB | 13.27 MiB | 5,407 | 4 | 23.92 MiB |
| 2,000 | 12.52 MiB | 35.58 MiB | 12,091 | 4 | 41.34 MiB |
| 4,000 | 12.58 MiB | 51.05 MiB | 10,084 | 4 | 51.05 MiB |

Parking 4,000 turns took 20 seconds, about 5 ms each, dominated by one model
call and three `synchronous=FULL` commits per park. Thread count did not grow.
RSS did not fall after the waiters finished, so the per-turn figure is the
allocator's high-water mark from processing each turn (history load, request
body, parser buffers), not the live state of a parked turn, which is a store
row and a registry entry of a few hundred bytes. Separating retained from live
memory needs the instrumented-allocator probe used for the tool-output change,
and this probe should move onto the lifecycle screen with the binary and
observer hashes recorded. Binary SHA-256 for these runs:
`5bd96bc606ef8a413bbf6f73a76ab157534c0bee542e9c85933f392201560ffe`.

## Contract

Each case creates 1, 8, or 32 named bots, each with its own synthetic workspace,
and executes three turns per bot. Each turn adds 4 KiB of user text, executes a
shell command that writes a known file and holds a child for 250 ms, then receives
twenty 256-byte text chunks at 25 ms intervals. A separate synthetic provider
validates every retained message and tool result. The registered tools are
echo, shell, read, write, and edit; only shell is executed by this workload.

The daemon uses SQLite FULL durability. The observer kills and restarts it,
verifies exact resume, replay, item retrieval and idempotent submission, then
forks each first completed checkpoint into another workspace. Forking must not
repeat historical tool side effects. In socket mode, one follower per original
bot is attached before work starts. Each follower's durable events must exactly
match database replay, both before and after restart.

Stdio uses the existing single firehose. Socket mode uses one control connection
plus one follower connection per bot. These are different client contracts,
reported as feature-cost observations rather than like-for-like speedups.

## Measurement boundaries

- Target tree: native daemon and its shell/sleep descendants. Daemon RSS is also
  reported separately; it must not substitute for the target-tree total.
- Python controller/follower readers and the synthetic provider are outside the
  target tree. Provider memory and observer CPU are recorded separately.
- Rust CLI client processes, live providers, file-tool workloads, sustained slow
  followers, and arbitrary long-history compaction are not measured here.
- Sampling is every 200 ms with wider process-group discovery every 500 ms.
  Idle phases last 450 ms. Startup completes before the first target sample;
  transient allocations and short-lived children can be missed. CPU is the
  observed cumulative total, not an exhaustive accounting of exited children.
- Bounds: 30 seconds per run, 512 MiB per target/provider tree, 48 target
  processes. Each case has one excluded warmup and three measured repetitions.

Reproduce from the repository root after a release build:

```sh
.local/venv/bin/python -m bench.lifecycle --transport socket --agents 32 \
  --mode shell --tools echo,shell,read,write,edit \
  --out .local/bench/daemon-socket-32
```

Repeat with `--transport stdio` and with `--agents 1` or `8`. Use a new output
directory each time. Results use `rust_lifecycle_v2`, retain the binary hash and
observer fingerprint, and record configured versus achieved provider concurrency.

## Correctness and allocation checks

The later output-buffer change reuses valid UTF-8 pipe buffers, skips replacement
allocation when a credential is absent, and shrinks spare capacity before
retaining a large artifact. Lossy decoding, redaction, preview truncation, and
full artifact content are preserved.

A matched local macOS probe executes one shell command producing 1 MiB of ASCII
output with two configured, absent synthetic credential values. An instrumented
Rust allocator records requested live heap and cumulative allocations during
tool execution. Three runs of each isolated debug build gave:

| Counter | Before | After |
| --- | ---: | ---: |
| Peak additional live heap | 4,195,990 B (4.00 MiB) | 2,229,910 B (2.13 MiB) |
| Cumulative allocation requests | 7,900,586 B | 5,803,434 B |
| Retained artifact length | 1,048,576 B | 1,048,576 B |

This is about 47% less peak additional heap for this specific output path,
not a 47% reduction in daemon or child-process RSS. Allocator metadata, physical
reallocation overlap, and shell descendants are not included. Native counters
and end-to-end workloads remain necessary. Shrinking the retained allocation
adds allocator work but avoids keeping a pipe buffer's excess capacity.

Probe sources, independent build outputs, hashes, and captures are under
`.local/tool-output-allocation/`, with the final measurements in `result.json`.
Before/after tool-source SHA-256 values are
`906d03e1c8a3a634abf4edf5512ee44b4f7f0d43acaef409b6dc4aebf6798339` and
`1e72892a61dada84b7326f31826a1afef45aaa1452adb37d9dac7d139137ca67`.
Final local validation: 30 Rust tests and 43 Python tests passed, with four
optional external-engine tests skipped. The final buffer-capacity adjustment
also passed the four focused tool contracts and all-target Clippy.

The fixes preceding this screen cover edit expansion bounds, observable follower
eviction, paged artifact retrieval, and shutdown. A socket whose event queue fills
is closed even if its writer is blocked; the client exits with an error and can
recover durable completion by following from its last received cursor. Burst
eviction is tested separately, not included in the successful-stream timings.

Artifact pages reconstruct a 1 MiB shell output through the real protocol.
Storage tests additionally cover escaped Unicode, byte boundaries, EOF, invalid
offsets, and ownership. Shutdown tests require the stdio process to exit without
stdin EOF and the socket client to receive its acknowledgment.

A separate local allocation probe replaces 2,000 occurrences of a one-byte string
with a 64 KiB string. Before the fix, it allocated the expanded output before
rejecting it, reaching 140,083,200 bytes peak RSS. The corrected path rejects it
before allocation and reached 6,979,584 bytes. These are single macOS measurements
of a debug-linked tool probe using `/usr/bin/time -l`, not daemon capacity claims.
The input file is unchanged on rejection.

Local validation: 30 Rust tests and 42 Python tests passed, with four optional
external-engine tests skipped. Clippy with warnings denied, formatting, and diff
checks passed. All provider traffic in these checks is synthetic.
The final Cabal snapshot passed the same 30 Rust tests and 42 Python tests before
the matrix ran.

## Provenance

- Source: `31ed8e62152d4f7dfe533362546db530be38b88c` plus the uncommitted
  implementation and review fixes in the final Errand snapshot.
- Final job: `cabal/01M2H8J37AA2MTBT2SK770WQS4`.
- Release binary SHA-256:
  `26d5c614c8f4c36b5feccbb59767c2bccd6bca25bd0403f9145ee3b5792474db`.
- Observer SHA-256:
  `8ab90ff512fcbd3ce905962d7871a64484a66cd3676e38a90407f439285480e5`.
- Ignored raw captures:
  `.local/bench/daemon-cabal-final/.local/bench/daemon-final/`.
- Ignored validation log:
  `.local/fable-review/cabal-final-validation/.local/daemon-validation.log`.

The local observer fingerprint matches all six captures. A preceding job,
`cabal/01M2H875NE06X978P7MN9XSF48`, was stopped after the additional shutdown
acknowledgment fix was identified; its output is excluded. No remote source
changes were applied locally. Only documentation/comment changes followed the
final measured snapshot.

## Accounting and artifact regression screen

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0, Python
3.12.9 and psutil 7.2.2. This compares the working-tree binary before and after
fixing incomplete-call accounting, idle-daemon result lookup, and inherited
artifact access. It is a same-engine regression screen, not a capacity claim.

Both binaries used the unchanged `bench.lifecycle` socket workload: 32 agents,
three turns each, one echo call per turn, all five file/echo/shell tools
registered, one follower per bot, SQLite FULL durability, replay, restart and
historical forks. Each run completed 192 provider calls and 96 tool results,
reached 32 concurrent provider requests, and passed follower/replay equality.
The observer reported no quality warnings. Tool subprocess cost is not exercised
by this echo workload.

Six measured runs per binary, plus two excluded warmups each: an initial
three-run screen followed by three alternating before/after pairs to check a
slow tail-latency observation. All measurements are retained, including that
observation. Values below are medians, with the full measured range in parentheses.

| Metric | Before | After |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.12 (17.03–17.17) | 17.00 (16.86–17.03) |
| Observed target CPU, seconds | 0.303 (0.273–0.310) | 0.290 (0.280–0.313) |
| Per-run p95 turn latency, ms | 594.6 (590.8–602.0) | 594.4 (588.3–651.1) |
| Provider request body bytes per run | 3,254,232 | 3,254,232 |
| Provider response body bytes per run | 2,948,154 | 2,948,154 |

This screen shows preserved median latency and network traffic, with slightly
lower sampled memory and median CPU. CPU ranges overlap, and the after binary
had one slower p95 sample; these results do not establish a general speedup or
an improved worst-case bound. Host exclusivity was not established.

The successful-call path still uses one atomic transcript/usage commit.
Budget checks no longer fetch and copy bot metadata on every model round.
Model-facing artifact line pages are assembled on the storage worker, so the
async runtime receives the bounded page instead of the whole retained blob.
The echo screen does not quantify that artifact-read improvement. Dedicated
regressions verify failed-call accounting, idle query restart, inherited output
access and rejection of later source turns.

Raw captures and the alternating driver are under ignored `.local/review-fixes/`.
The initial screens use `python -m bench.lifecycle --agents 32 --mode echo
--tools echo,shell,read,write,edit --transport socket --repeat 3`, with separate
`--binary` and `--out` paths. Both records have identical workload, observer,
host, transport and sampling settings. Binary SHA-256:

- Before: `7dad3b893e7b3a77d10620c710fa9c33a716d860b55370d5e16f8536fe0e7afe`
- After: `b20d0b20159e3aa64a1d5e860a56cf9f85215d8536d121a4128b89d56326358f`


## Caching and fork slice regression check

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. The same
32-agent socket echo workload as the accounting screen above, one excluded
warmup and three measured runs, on the binary that adds Anthropic cache
breakpoints, cache-inclusive input accounting, and fork-from-any-message
(SHA-256 `362b1af4ddbcb1e1fc63056ff459e48cfc141988807108ed6a48c628d6d38fea`). All runs passed with 32 concurrent provider requests and
no quality warnings.

| Metric | Accounting screen "after" | This binary |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.00 (16.86–17.03) | 17.09 (16.92–17.19) |
| Observed target CPU, seconds | 0.290 (0.280–0.313) | 0.299 |
| Per-run p95 turn latency, ms | 594.4 (588.3–651.1) | 600.3 |

Within the earlier ranges; no regression is indicated for this short-history
workload. It does not constrain long-history fork cost (see below). The fork validation
parses a lineage once per fork and this workload forks each bot once, so its
cost is inside these numbers. Capture: ignored
`.local/bench/slice-fork-cache-socket-32/`.

## Fork validation fixes

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. Compare the
caching/fork binary above with the fixed binary
`d80773f0d9db9260deb4efc56a39386652b7dad02fcf20823a8c5f6641965b22`.
The fixes reject forks ending on Responses reasoning, omit empty Anthropic
system blocks, and replace the full-history fork scan with indexed checkpoint
lookups and backward validation of only the uncheckpointed suffix. The selected
item's type is checked even at an existing checkpoint; reasoning bytes are never
rewritten. The added checkpoint index is compatible with existing version-6 stores.

The long-history probe seeds identical synthetic 3,000-node, 6,186,000-byte
histories and a completed head checkpoint. Each run starts a stdio daemon,
performs one excluded warmup fork, then measures 24 independent forks at that
same head. Three runs per binary alternate order. Seeding and daemon startup
are outside the measured interval; the controller and fixture are excluded from
daemon counters. RSS is sampled every 2 ms; CPU is the daemon's user plus system
time over the 24 forks. Values are medians of run metrics, with ranges.

| Long-history fork metric | Before | After |
| --- | ---: | ---: |
| Per-run median fork latency, ms | 31.28 (30.76–33.20) | 0.217 (0.193–0.229) |
| Daemon CPU for 24 forks, seconds | 0.697 (0.680–0.708) | 0.0047 (0.0043–0.0050) |
| Sampled peak daemon RSS, MiB | 16.03 (16.03–16.06) | 9.47 (9.44–9.52) |

This establishes an improvement for known-checkpoint forks of this history.
It does not establish constant-time arbitrary-node forks: a first fork inside
a turn still validates the suffix since its nearest checkpoint, and ancestry
checks still walk node metadata. These are sampled RSS measurements, not PSS
or total physical memory. One before run had a 293 ms individual fork outlier;
it remains in the raw capture and is not represented by the per-run medians.

The existing 32-agent socket echo screen was also rerun with identical workload,
observer, host, sampling, tools, and transport fields. One warmup and three
measured runs per binary alternated order. All eight runs passed, each reaching
32 simultaneous provider requests, completing 96 turns and 192 provider calls,
and verifying follower/replay equality without quality warnings.

| Socket lifecycle metric | Before | After |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.22 (17.19–17.22) | 17.11 (17.08–17.14) |
| Observed target CPU, seconds | 0.265 (0.262–0.266) | 0.252 (0.252–0.258) |
| Per-run p95 turn latency, ms | 591.3 (589.0–609.2) | 590.4 (584.2–603.5) |
| Provider request body bytes per run | 3,254,232 | 3,254,232 |
| Provider response body bytes per run | 2,948,154 | 2,948,154 |

CPU and sampled memory improved slightly in this screen; latency ranges overlap
and network traffic is unchanged. Host exclusivity was not established, so
these small samples do not establish a general speedup or a worst-case bound.
The substantial improvement is confined to the measured long-history fork path.
Raw captures, immutable binaries, and the synthetic comparison driver are under
ignored `.local/fable-slice-review/`; the matched results are in
`performance-fixes/`. No live provider calls were used for these fixes.

## Long history

Observed 2026-09-15 on Darwin arm64 (10 logical CPUs, 32 GiB, external power),
Rust 1.98.0, Python 3.12 and psutil 7.2.2, with `bench.long_history` on binary
`6fe30277db21586883a6b0b96b90117d9ad599c3771cec9858cbad2696c0ffb0` (the
long-history working tree before the schema migration was added; the store
code paths measured here are unchanged by it). One bot is seeded with N items
(N/2 turns of one ~300-byte prompt and one ~300-byte reply) through a stdio
daemon and a synthetic Responses provider, then the daemon is restarted and
each operation below is timed once from the controller, so these are single
observations with process-spawn and JSONL round trips included, not medians.
The context window is fixed at 64 KiB and 256 items throughout.

| Stored items | 1,000 | 10,000 | 100,000 |
| --- | ---: | ---: | ---: |
| Store files on disk, MiB (with WAL) | 4.8 | 11.7 | 82.5 |
| Request body, bytes / items | 64,279 / 222 | 64,392 / 222 | 64,505 / 222 |
| Daemon startup to readiness, ms | 9.5 | 11.3 | 17.5 |
| `resume` alone, ms | 0.14 | 0.14 | 5.8 |
| One turn, ms | 2.2 | 2.6 | 3.1 |
| Fork from the head, ms | 0.32 | 0.30 | 0.40 |
| Fork from the first checkpoint, ms | 0.61 | 4.3 | 42.1 |
| Turn on the head fork, ms | 1.7 | 1.8 | 2.1 |
| `history` read of turn 1 (one turn), ms | 3.5 | 11.0 | 87.1 |
| Daemon RSS after the turn, MiB | 10.5 | 12.3 | 12.6 |

In these single observations, request bytes and turn latency stayed close
from 1,000 to 100,000 stored items; post-turn RSS grew from 10.5 to 12.6 MiB.
This one-bot result cannot establish a memory improvement over the 32-agent
socket screen. The measured revision persisted its window start but walked
the suffix twice, once to validate ancestry and once to select items; the
review fixes below remove the redundant walk. Seeding ran at about 1.5 ms per
turn (three FULL commits and one synthetic model call) with no observed growth.

What still grows: anything that must prove an old node belongs to the current
lineage walks node metadata from the head to that node. A fork from the first
checkpoint and a `history` read of turn 1 are both linear in the distance from
the head (about 0.4 and 0.9 µs per node). Reads of recent turns stay cheap.
The `resume` figure at 100,000 items is one cold observation after a restart
on an 82 MiB file and is not separated from page-cache effects. Checkpoint
indexes for lineage membership are the remaining item in
[LONG_HISTORY.md](LONG_HISTORY.md). Captures: ignored `.local/bench/history-1k/`,
`history-10k/`, and `history-100k/`.

## Long history slice regression check

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. The same
32-agent socket echo workload as the accounting screen, one excluded warmup
and three measured runs, on the long-history binary
`a5afce4fb5f7ab471122c0172e04041aa9f5fc0f876e0ec2c074721ab249006f` (streamed
context windows, the `history` tool, and the version-7 migration). All runs
passed with 32 concurrent provider requests and no quality warnings.

| Metric | Caching and fork check | This binary |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.09 (16.92–17.19) | 16.28 (16.17–16.30) |
| Observed target CPU, seconds | 0.299 | 0.311 (0.306–0.315) |
| Per-run p95 turn latency, ms | 600.3 | 598.7 (596.6–609.0) |

Peak RSS fell by about 0.8 MiB with no transcript in memory; CPU is within the
earlier spread for a workload whose histories are a few items long. The store
now reads each request's window in 64-item batches instead of one load, and
this screen does not exercise histories longer than the window. Capture:
ignored `.local/bench/slice-long-history-socket-32/`.

## Long-history review fixes

Observed 2026-09-15 on the same Darwin arm64 host, external power, Rust 1.98.0.
This comparison reruns the committed runtime, the long-history slice, and its
review fixes serially with the same observer, workload, and configuration.
Each binary has one excluded warmup and three measured runs, with execution
order rotated across rounds. An earlier warmup attempt exceeded the sampler
cost threshold and is retained separately; all runs in the completed matrix
passed without quality warnings.

Binary SHA-256 identifiers:

- Committed runtime (`00549d6`, runtime unchanged since `c2306fa`):
  `d80773f0d9db9260deb4efc56a39386652b7dad02fcf20823a8c5f6641965b22`.
- Long-history slice before fixes:
  `a5afce4fb5f7ab471122c0172e04041aa9f5fc0f876e0ec2c074721ab249006f`.
- Fixed working tree:
  `c4025ad99e30484484ad1c136ae436292cda3ea1f10b3cce88fbe8a3e70ada4a`.

The exercised contract is the 32-agent socket echo workload: three turns per
bot, 20 chunks of 256 bytes at 25 ms intervals, 4,096-byte initial history,
`echo,shell,read,write,edit` registered, FULL SQLite durability, replay, restart,
resumption, idempotent submission, and historical forks. Every run reached 32
concurrent provider requests and completed 192 requests and 96 tool results.
All three binaries sent exactly 3,254,232 request-body bytes and received
2,948,154 response-body bytes. Context omission and the new history tool are
not exercised by this short-history workload.

Values are medians, with the minimum and maximum across the three measured runs.

| Metric | Committed runtime | Slice before fixes | Fixed working tree |
| --- | ---: | ---: | ---: |
| Observed target CPU, seconds | 0.2912 (0.2870–0.3087) | 0.3198 (0.3024–0.3255) | 0.2937 (0.2918–0.2998) |
| Sampled peak target RSS, MiB | 17.03 (17.03–17.20) | 16.30 (16.23–16.36) | 16.44 (16.44–16.44) |
| Per-run p95 turn latency, ms | 596.8 (592.7–629.2) | 592.4 (590.8–594.1) | 590.2 (585.3–622.0) |

The fixes reduce median observed CPU by 8.2% against the slice, bringing it
within the committed runtime's measured range. Peak RSS is 144 KiB higher than
the slice and 0.59 MiB below the committed runtime. This is a small memory
tradeoff, not a claim that every resource metric improved. Cached SQLite
statements retain memory to avoid repeated compilation; the measurements do
not isolate their individual contribution. Latency ranges overlap and do not
establish a latency improvement. The hot path now combines window metadata
queries, removes redundant ancestry validation, caches recurring statements,
and copies blobs directly into streaming batches.

A separate direct-store probe seeds 100 independent bots with 2,000 items
(1,000 two-item turns) each. Both builds read turn 1 of the first and last bot
three times in alternating order, checking the two-item result. Seed data and
operation boundaries match; seeding is excluded from timings. These are lookup
costs, not end-to-end model-turn timings or active-agent capacity measurements.

| Median history lookup, ms | Slice before fixes | Fixed working tree |
| --- | ---: | ---: |
| First bot | 1.467 | 0.876 |
| Last bot | 136.469 | 0.774 |

The lookup now discovers both turn boundaries along the selected bot's ancestry
instead of testing every other bot's matching ordinal. It still walks metadata
between the requested turn and the selected head; checkpoint indexes remain
future work. The measured revision included the version 6 to 7 store
migration, which the working tree keeps. Historical-fork tests check exact
turn boundaries after both branches acquire different turns with the same
ordinal.

Raw runs, binary copies, probe source, and the excluded warmup attempt are under
ignored `.local/long-history-fixes/`. Observer SHA-256:
`2a988504abe984112ea42977b4ae92583968d49fae2d9ae3976654a9d74b0c59`.

## Recoverable history pages and benchmark boundary fixes

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. The history
reader now returns original provider JSONL with byte offsets and bounded UTF-8
pages, including content beyond the former 2,000-character preview. It passes
at most 64 KiB of message data into Rust per page using SQLite blob slices,
avoiding the former full-item JSON parse and preview allocations. SQLite's
internal allocation cost is not isolated by this screen. Benchmark daemon
input accepts its 1 MiB event bound, including framing, before normalizing
large text deltas. The observer also closes its target stdin after teardown.

The matched 32-agent socket echo workload, tools, durability, and measurement
boundaries are the same as the preceding review-fix screen. Before and after
were run serially in alternating order, with one excluded warmup per binary.
The initial three measured runs were extended to five because CPU readings
were noisy; all five are included below. Every measured run passed without
quality warnings. One excluded after warmup exceeded the sampler overhead
threshold. All runs reached 32 active provider requests, 192 completed
requests, and 96 tool results. Network bodies were identical at 3,254,232
request bytes and 2,948,154 response bytes.

| Metric, median (minimum–maximum) | Before | After |
| --- | ---: | ---: |
| Observed target CPU, seconds | 0.3132 (0.2992–0.3383) | 0.3184 (0.2948–0.3510) |
| Sampled peak target RSS, MiB | 16.52 (16.41–16.66) | 16.33 (16.19–16.39) |
| Per-run p95 turn latency, ms | 598.7 (593.6–606.8) | 602.4 (597.6–623.0) |

Sampled peak RSS fell by 192 KiB. CPU and latency medians rose by 1.7% and 0.6%,
respectively, with overlapping ranges; this small screen does not establish a
CPU or latency improvement. It exercises the common lifecycle path, not the
new history paging behavior, so it cannot attribute the RSS difference to the
paging implementation or rank the old preview against complete retrieval.

Separate regressions reconstruct an omitted long Unicode message through the
actual history tool across multiple pages, check invalid offsets and exact
historical fork boundaries, and pass 65,536- and 131,072-byte chunks through
the real daemon benchmark driver. A 1,000-item long-history smoke run succeeded
with the corrected v2 fields: `startup_ms=10.03`, `resume_op_ms=0.14`, and
`history_read_ok=true`. These are single functional smoke observations, not a
before/after performance comparison. The earlier long-history table's startup
row is relabeled to reflect its actual boundary; its old captures excluded
resume despite the `restart_and_resume_ms` field name.

Captures, saved binaries, and test logs: ignored `.local/history-paging-fixes/`.
Before binary SHA-256:
`0c6f70d25a2df934ff3b637b289b8ef8fe05dc4bf264851d4c2244e9ee672441`.
After binary SHA-256:
`fe4ee38073f92122ffe4e4311084511bfefc8b1edfab5fc8ce3614f5282759c3`.
Observer SHA-256:
`6a8892631a81d7db39bbfb8ed3eda7c4bc1e46adcebd1b280a07f48a0c999009`.

## Context-aware history pages and bounded migration

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. History
pages now respect the space remaining in the active turn, including the JSON
escaping and provider envelope of the stored tool result. Older turns can leave
the context window. A caller may request a smaller page with `limit`; the runtime
reserves half the remaining byte budget for subsequent work. A regression
reconstructs an omitted Unicode message under a 64 KiB context budget, including
a retrieval after 56,000 bytes of assistant work in the same turn.

The schema 6 to 7 migration now reads accepted events one at a time and reuses
prepared statements. A synthetic 72.71 MiB store contains 100 bots with 1,000
turns each, 200,000 message nodes, and 300,000 events. Each bot fits the old
schema's per-bot caps. Three fresh copies per binary were upgraded in alternating
order, with no excluded warmups. File copying is outside the measurement; these
are not cold-disk observations. Peak RSS is sampled every 5 ms, and CPU and
elapsed time end at daemon readiness. Every run verified schema 7, all message
nodes, and all 100,000 turn markers after migration.

| Migration metric, median (minimum–maximum) | Before | Fixed migration |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 33.09 (33.08–34.28) | 13.83 (13.77–14.02) |
| Target CPU to ready, seconds | 0.7281 (0.6938–0.7309) | 0.5318 (0.5243–0.5759) |
| Process start to ready, seconds | 0.8241 (0.7424–0.8349) | 0.6129 (0.5967–0.7031) |

For this fixture, median peak RSS decreased 58.2%, CPU 27.0%, and startup time
25.6%. This measures store upgrade cost, not active-agent capacity or the cost
of reading history during a turn. Migration regression coverage also verifies
that a malformed final accepted event rolls back the schema and earlier
backfill, and that repairing it allows retry without changing fork ordinals.

Migration baseline binary SHA-256:
`fe4ee38073f92122ffe4e4311084511bfefc8b1edfab5fc8ce3614f5282759c3`.
Fixed migration binary SHA-256:
`3c6d390c58a8b4179ab0806ec5fb6027af08a8db6a48b7fc1413c1a85125e497`.
Raw captures, binaries, and synthetic drivers: ignored
`.local/context-budget-fixes/`.

The final binary keeps the history future behind a box to isolate its state
from ordinary tool dispatch. A longer matched lifecycle screen uses the same
32-agent socket echo contract, tools, FULL durability, resume/replay, and fork
checks as above, with **10 turns per bot**. Three measured runs per binary follow
one excluded warmup, alternating order. All passed without quality warnings;
each reached 32 active requests, 640 completed requests, and 320 tool results.
Request bodies were identical at 32,411,360 bytes and response bodies at
9,827,180 bytes. This workload does not invoke the history tool.

| Lifecycle metric, median (minimum–maximum) | Before | Final |
| --- | ---: | ---: |
| Observed target CPU, seconds | 0.8975 (0.8654–0.9580) | 0.8990 (0.8812–0.9354) |
| Sampled peak target RSS, MiB | 17.23 (17.12–17.28) | 17.48 (17.34–17.55) |
| Per-run p95 turn latency, ms | 599.5 (596.3–615.7) | 602.5 (596.7–680.6) |

Median CPU rose 0.2%, RSS rose 256 KiB (1.5%), and median p95 latency rose 0.5%.
CPU and latency ranges overlap, but the final binary has one slower tail run.
This small screen supports similar median common-path cost, not strict
performance equivalence, an improvement, or the absence of tail regressions.
The initial three-turn screen of the unboxed implementation showed a 6.6%
median CPU increase. Its repeat was also noisy. Those captures are retained;
the longer final screen cannot by itself attribute a change to boxing.

Final lifecycle captures: `boxed-final-{before,boxed}.json`; final migration
capture: `migration-final-results.json`, under the ignored directory above.
The initial unboxed migration screen also reduced peak RSS and CPU; its binary
and captures are retained separately. Observer SHA-256 for lifecycle screens:
`6a8892631a81d7db39bbfb8ed3eda7c4bc1e46adcebd1b280a07f48a0c999009`.

## Filtered reasoning in history-tool reads

Observed 2026-09-15 on Darwin arm64, external power, Rust 1.98.0. The history
tool now omits only top-level `encrypted_content` from reasoning items. It
keeps their readable summaries and all records. Stored bytes, native provider
replay, raw item access, and Anthropic thinking/signatures remain unchanged.
Offsets address UTF-8 bytes in this filtered reading view. SQLite transforms
one item at a time outside the ordered ancestry query, then returns bounded
blob slices to Rust. SQLite can still parse/copy the entire individual item;
this is not a constant-memory JSON transformation.

A synthetic local Responses fixture seeds a six-item turn: one user prompt,
four reasoning items with Unicode summaries, and one assistant reply. In the
reasoning-heavy case, each reasoning item also has a 42,000-byte synthetic
opaque field. Five subsequent turns put the source outside an eight-item
context window. Each measurement then retrieves that complete earlier turn
30 times through the actual history tool, following every page to completion.
The fixture checks identical readable facts and preserved native reasoning on
an ordinary continuation before the source leaves context. It also runs the
same scenario with the opaque fields absent.

Before and after use saved release binaries and identical fixture code. Each
case has one excluded warmup per binary and three measured runs in alternating
order. CPU and elapsed time cover the 30 complete retrievals, excluding seeding
and teardown. RSS is sampled every 5 ms during retrieval, for the daemon only;
the observer/provider are excluded. Request bytes include the full JSON bodies
sent to the synthetic provider, including retained previous tool results and
tool schemas. These short local runs do not measure provider inference, token
billing, tail latency, or fleet capacity.

| Metric, median (minimum–maximum) | Before | Filtered view |
| --- | ---: | ---: |
| No blobs: daemon CPU, seconds | 0.0559 (0.0547–0.0581) | 0.0536 (0.0510–0.0540) |
| No blobs: sampled peak RSS, MiB | 11.08 (11.05–11.09) | 11.03 (11.00–11.08) |
| No blobs: complete retrievals elapsed, seconds | 0.0737 (0.0716–0.0794) | 0.0704 (0.0643–0.0829) |
| With blobs: daemon CPU, seconds | 0.2611 (0.2466–0.2692) | 0.0583 (0.0572–0.0601) |
| With blobs: sampled peak RSS, MiB | 14.55 (14.55–14.58) | 12.27 (12.09–12.42) |
| With blobs: complete retrievals elapsed, seconds | 0.3816 (0.3672–0.4378) | 0.0874 (0.0850–0.1017) |
| With blobs: history pages, total | 90 | 30 |
| With blobs: provider calls, total | 180 | 60 |
| With blobs: provider request bytes, total | 15,683,063 | 373,562 |

On this reasoning-heavy retrieval workload, median CPU decreased 77.7%, peak
RSS 15.7%, elapsed time 77.1%, and request bytes 97.6%. This deliberately
compares raw versus filtered reading semantics with identical readable facts,
not identical wire bytes or provider call counts. Savings include avoiding
repeated transmission of opaque blobs as retained tool results. The no-blob
case had 30 pages and 60 calls for both binaries, with identical history text;
its request bytes fell from 379,466 to 376,346 because the updated tool
description is 52 bytes shorter. No regression was observed in that control,
but it is too small to establish a general CPU or memory improvement.

Tests reconstruct filtered Unicode pages, verify byte-identical replay after
retrieval, preserve non-target fields and Anthropic blocks, and exercise actual
provider continuation plus history retrieval under a 64 KiB context budget.
Validation: 46 Rust tests and 88 Python tests passed, with four Python skips;
strict Clippy, formatting, and diff checks passed. No real provider calls.

Captures, fixture, binaries, and test log: ignored `.local/history-reading-view/`.
Before binary SHA-256:
`3c6d390c58a8b4179ab0806ec5fb6027af08a8db6a48b7fc1413c1a85125e497`.
After binary SHA-256:
`39723ae151d8a3626440a3804d428f705aae094472199ab8ea2fb3e0f43c6407`.
Fixture SHA-256:
`61068f0d404dfb8a5479573248ce5eb81f7306fbf0fd85a9df621735d97052f1`.

## Multiline history JSONL correction

Observed 2026-09-15 on the same Darwin arm64 host, external power, Rust 1.98.0.
History reads now compact multiline JSON items before counting or slicing their
reading-view bytes. Already single-line items retain their whitespace. Stored
items and provider replay remain byte-identical, and encrypted reasoning
filtering still applies. Regression coverage reconstructs four-byte Unicode
pages and exercises multiline SSE responses through the actual provider loop.

The same complete-retrieval fixture described above compares the filtered-view
binary against this correction: one excluded warmup and three alternating
measured runs per binary and case. This fixture emits single-line provider JSON,
so it measures the common-path cost; multiline correctness is tested separately.
Both versions return identical history text and request bytes, with 30 pages
and 60 provider calls per run. Measurement boundaries remain as described above.

| Metric, median (minimum–maximum) | Before | Corrected JSONL |
| --- | ---: | ---: |
| No blobs: daemon CPU, seconds | 0.0571 (0.0569–0.0605) | 0.0565 (0.0542–0.0587) |
| No blobs: sampled peak RSS, MiB | 11.047 (11.000–11.078) | 11.188 (11.172–11.203) |
| No blobs: retrievals elapsed, seconds | 0.0935 (0.0823–0.0979) | 0.0865 (0.0800–0.0939) |
| With blobs: daemon CPU, seconds | 0.0599 (0.0581–0.0619) | 0.0575 (0.0561–0.0577) |
| With blobs: sampled peak RSS, MiB | 12.375 (12.328–12.391) | 12.438 (12.359–12.625) |
| With blobs: retrievals elapsed, seconds | 0.0841 (0.0806–0.0886) | 0.0783 (0.0777–0.0826) |

CPU medians fell 1.0% and 4.0%; sampled peak RSS rose 144 KiB and 64 KiB.
This is a small memory increase, not strict performance equivalence. The short
screen does not establish a general speedup or tail-latency behavior. An initial
candidate compacted every item and showed 1.4–1.6% higher median CPU, 48–144 KiB
higher RSS, and a noisy 20% elapsed-time increase in the blob case. Its captures
are retained; the final implementation skips unnecessary single-line rewrites.

Captures and binaries: ignored `.local/history-jsonl-fix/`, including final
`results.json` and initial `normalize-all-results.json`. Before binary SHA-256:
`39723ae151d8a3626440a3804d428f705aae094472199ab8ea2fb3e0f43c6407`.
Final binary SHA-256:
`5cc8f7b7a1195c0d7e194cd2fe5728513a423d5b57c1c36f2df00acf2877fa2b`.
Final fixture SHA-256:
`83e25315cf471339e3dd6645b03148e73eed01ed4f73297c18866ce64f04bdb8`.

## Query plan audit

The initial audit was recorded 2026-09-16 on the same Darwin arm64 host,
SQLite 3.54, against a migrated copy of the five-minute sustained store.
The corrected `bench.query_plans` expands 93 distinct runtime statements,
including every table variant of deletion and pruning, and checks foreign-key
plans. It rejects unindexed scans of growing tables; structural scan exemptions
use exact names so `SCAN checkpoints` cannot be mistaken for recursive `SCAN c`.
Flags were full table scans on growing tables and temporary B-trees; `SCAN
CONSTANT ROW` from `EXISTS` subqueries, the recursive-CTE step scans that are
bounded by the window or one turn, and per-turn `ORDER BY rowid` over a turn's
few tool rows are structural and not counted.

Four statements scanned a growing table by an unindexed `status`: startup
recovery (`turns WHERE status='running'`, `processes ... status='running'` marked
lost), parked-turn resumption at startup (`turns WHERE status='waiting'`), and
the idle-exit check (`count(*) FROM processes WHERE status='running'`). One
more, the schema 6 to 7 migration's read of accepted events, is a one-time
scan by design. Partial indexes on the two active statuses fix the four; each
holds one entry per active row.

On a copy with 1,009,050 turn rows and 1,000,000 process rows (one million
synthetic completed turns added to the sustained store), warm in the page
cache:

| Statement | Before | After |
| --- | ---: | ---: |
| `turns WHERE status='running'` | 76 ms, SCAN turns | 0.5 ms, COVERING INDEX turns_running |
| `turns WHERE status='waiting' ORDER BY id` | 52 ms, SCAN turns | 0.02 ms, COVERING INDEX turns_waiting |
| `count(*) FROM processes WHERE status='running'` | 44 ms, SCAN processes | 0.01 ms, COVERING INDEX processes_running |

Warm figures understate the difference: a cold scan of a million-row table
reads the whole table from disk, and the idle-exit check ran the process scan
on every idle tick. After the indexes the re-run audit reports no full scan on
a growing table. The store-scale screen in NEXT.md item 3 remains the place to
measure these on a store that does not fit the cache.

Validation of the corrected offline guard used Python SQLite 3.47.1: the
current schema passed, while separate removal of `checkpoints_head`,
`processes_turn`, `turns_running`, `turns_waiting`, or `processes_running`
failed with a scan of the affected table. Its summary reports the actual
SQLite version; plans can differ from the daemon's bundled version. The timing
table above remains the initial observation, not a new runtime benchmark.
These audit fixes change no daemon code or runtime work.

## Heap profile at the fleet peak

Observed 2026-09-16 on the same host with a dhat build of the daemon
(`--features heap-profile`, debug info kept, own target directory) running the
synthetic ten-thousand-bot shape: 10,000 bots, `--max-active 1024`, 5,000
parked, replies held 5 s so the bound stayed full under the profiler's
order-of-magnitude slowdown. The profile records every allocation's stack;
`bench.heap_profile` attributes the bytes live at the global peak, which came
73 s into a 156 s run with 1,024 turns in flight.

Live at the peak: 34.22 MiB. Sampled RSS at the same phase was about 59 MiB,
so roughly 25 MiB of the process is allocator retention, mapped code, thread
stacks, and the SQLite cache rather than live data.

| Bytes at peak | Share | What |
| ---: | ---: | --- |
| 8.78 MiB | 25.7% | hyper's per-connection request dispatch channel (a preallocated block per connection) |
| 8.00 MiB | 23.4% | hyper's HTTP/1.1 read buffer, 8 KiB per connection |
| 8.00 MiB | 23.4% | hyper's HTTP/1.1 write buffer, 8 KiB per connection |
| 3.11 MiB | 9.1% | the boxed turn task: the turn loop's future, about 3.1 KB per active turn |
| 1.06 MiB | 3.1% | reqwest's connection wrappers |
| 1.02 MiB | 3.0% | byte copies (request and response bodies in flight) |
| 0.93 MiB | 2.7% | bot records loaded for turns in flight |
| 0.61 MiB | 1.8% | hyper's connection tasks |
| 0.41 MiB | 1.2% | one cancellation channel per active turn |
| under 0.1 MiB | | everything in this crate's own allocations |

By crate: tokio 39%, hyper 25%, bytes 24%, reqwest 3%, this crate 0.3%.

What it says: at 1,024 in flight about 25 MiB, three quarters of the live
heap, is HTTP/1.1 per-connection state, because the synthetic provider speaks
HTTP/1.1 and each in-flight request holds a connection. Real providers speak
HTTP/2 over the 41 sharded connections, so that block does not scale with
turns there, which is consistent with the 41 MiB peak at 1,024 live turns on
OpenAI. The daemon's own cost per active turn is the 3.1 KB task future plus
a few hundred bytes of channels; per parked turn it is under 1 KB; per bot
that merely exists it is nothing resident. The shaving list this yields, in
order of what it would buy: the turn future's size (boxing its large arms),
which is the only per-turn term the daemon controls; hyper's HTTP/1.1 buffer
sizes if an HTTP/1.1 provider ever matters; and allocator retention, which is
the largest gap between live heap and RSS and would need a different
allocator to test. None of these is worth taking before a workload needs it.
Capture: ignored `.local/bench/fleet-screen-10k-heap.json` with the run's
`fleet-screen-10k-heap/`.

## Pacing slice regression check

Observed 2026-09-16 on the same Darwin arm64 host, external power, Rust
1.98.0. The 32-agent socket echo workload as before, one excluded warmup and
three measured runs, on the pacing binary `58b839a5…` (per-model pools with a
fair gate at every model call, header learning, retries, 64 streams per
connection; the final binary `6f1b1429…` differs only in how a learned level
is merged and how the retry budget is counted, neither on the hot path). All runs passed with 32 concurrent provider requests and no
quality warnings. The synthetic provider sends no rate-limit headers, so the
pools stay unbounded and every call pays the gate's lock and arithmetic and
nothing else, which is the common path on a provider that has not refused.

| Metric | Query-plan check | This binary |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.52 (17.52–17.69) | 17.59 (17.59–17.69) |
| Observed target CPU, seconds | 0.289 (0.287–0.294) | 0.328 (0.322–0.335) |
| Per-run p95 turn latency, ms | 602.2 (591.6–602.6) | 598.7 (596.0–604.4) |

RSS and latency are unchanged. CPU is 39 ms higher over 192 calls, about
0.2 ms per call, which is more than the gate should cost and within the
spread this screen has shown between runs of the same binary before (0.289
to 0.328 across earlier checks); it is recorded, not explained, and the
next screen on an unchanged hot path will say whether it persists. Capture:
ignored `.local/bench/slice-pacing-socket-32/`.

## Pacing review fixes

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. The
review fixes reject token estimates above a learned allowance instead of
holding the model's queue forever, count failed-attempt usage before retries
and later tool rounds, and separate successful work from failed terminal
outcomes in `fleet_screen_v2`. Budget checks update the loaded bot record;
they add no store reads or writes to successful model calls.

The final matched screen compares the original pacing binary `6f1b1429…`
with the fixed binary `f42ec74a…`. Seven before/after pairs alternate order;
each run warms up for 16 turns and measures 1,000 turns on one bot, two model
calls per turn, an eight-item context window, and eight retained turns.
The local synthetic provider uses TCP_NODELAY. CPU is the daemon's user plus
system time over the measured turns; peak RSS is sampled every 10 ms.
All 14,000 measured turns completed. Each run sent 2,000 model requests with
identical normalized payload hashes and 3,465,230 normalized request bytes.
There were no credentials or paid calls.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 1.854 | 1.902 |
| Sampled peak daemon RSS, MiB | 13.078 | 13.125 |
| Per-run p95 turn latency, ms | 3.048 | 3.017 |

CPU was 2.6% higher, RSS 48 KiB higher, and p95 latency 1.0% lower. Treat
this as roughly flat on this workload, not an established speedup or a claim
about long-context fleet capacity. The deterministic improvements are removal
of an indefinite queue stall and prevention of calls after reported usage
exhausts a bot's budget.

An earlier 32-bot socket comparison included the pre-pacing commit `608e11f`,
the original pacing binary, and an initial fix candidate `32f6dfc2…`: one
warmup and five measured runs each. Every run verified 192 model calls,
96 tool results, 32 overlapping provider requests, replay/follower equality,
and matching request/response byte counts. Five of the 15 measured runs
triggered sampling-overhead warnings, and tail latency varied substantially;
those results do not establish a speedup or explain the earlier 13% CPU
difference. Shorter sequential screens also showed enough variation to
motivate the longer, balanced final comparison above.

Validation: 56 Rust tests, strict Clippy, the budget/retry integration
regressions, mixed-outcome benchmark accounting, and a synthetic fleet
creation/run/park/restart check passed. Captures and scripts are ignored under
`.local/pacing-fix/`: the socket comparison at the root, exploratory sequential
runs in `sustained/` and `recheck/`, and the final comparison in `final/`.

## Allowance and retry accounting fixes

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. This
follow-up compares `f42ec74a…` with `d87b5b04…` using the same sequential
echo contract above: seven alternating before/after pairs, 16 warmup turns
and 1,000 measured turns per run, two model calls per turn, an eight-item
context window, and eight retained turns. All 14,000 turns completed;
every run had the same normalized request hash and 3,465,230 request bytes.
The provider is synthetic and local; no credentials or paid calls were used.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 1.973 | 2.009 |
| Sampled peak daemon RSS, MiB | 13.109 | 13.125 |
| Per-run p95 turn latency, ms | 3.244 | 3.380 |

CPU rose 1.8%, peak RSS 16 KiB, and p95 latency 4.2%. The per-run ranges
overlap for all three metrics; this screen shows roughly flat cost, not a
normal-path speedup or proof of exact performance equality. Reservation
accounting uses a counter and notification per model pool and a stack guard
per call; the turn-wide round check adds no database operations.

A separate matched allowance probe ran three sequential calls on fresh bots,
with a 1,000-token/minute limit, an 800-token output cap, and ten billed tokens
per call. Headers reported 990, 980, then 970 tokens remaining. The third
turn fell from 49,927 ms before the fix to 1.46 ms after it, with identical
request-body hashes. This is one deterministic stall reproduction, not a
general throughput ranking; its logs are in `allowance-results.json`.

The behavioral improvements are removal of false allowance stalls, immediate
failure for a recognized permanent quota error instead of 64 attempts, and
enforcing 200 durable model rounds where the alternating billed-failure/tool
fixture previously made 400 calls. Committed tool plans still execute at the
limit. Cancellation releases reservations, settlement wakes waiting callers,
and out-of-order high token balances cannot replenish spent allowance.

Validation: all 58 Rust tests, strict Clippy with all features, and 13 focused
Python integration tests passed, including error redaction, lifetime budgets,
transient rate retries, and the round limit across parking and daemon restart.
Captures, full binary hashes, and scripts are ignored under
`.local/pacing-accounting-fix/`.

## Streaming admission and benchmark timing fixes

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. Token
headers now release their accounted reservation immediately, while the
response may continue streaming. Reconciliation and release share one lock;
completion or cancellation cannot refund it again. This removes a redundant
completion-time lock on calls with token headers and adds no allocation or
database operation.

The matched normal-path screen compares `d87b5b04…` with `bcbc2516…` using
the same seven alternating pairs described above: 16 warmup turns and 1,000
measured turns per run, two model calls per turn, eight context items and
eight retained turns. All 14,000 measured turns completed with identical
normalized payload hashes and 3,465,230 request bytes per run.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 1.854 | 1.852 |
| Sampled peak daemon RSS, MiB | 13.125 | 13.188 |
| Per-run p95 turn latency, ms | 2.859 | 2.869 |

CPU fell 0.09%, p95 latency rose 0.33%, and sampled RSS rose 64 KiB. The
per-run ranges overlap; this is effectively flat, not a normal-path speedup.

A separate streaming probe used five alternating pairs. Each run submitted
two identical requests on fresh bots with a 1,000-token/minute limit, an
800-token output cap, ten billed tokens per call, and token-balance headers.
The first stream stayed open for a controlled 300 ms after its first delta.
Median submission-to-receipt latency for the second turn fell from 307.96 ms
to 2.09 ms. It completed while the first stream was open in all five fixed
runs and none of the baseline runs. Both binaries sent the same two request
bodies in every run. This demonstrates removal of unnecessary serialization,
not a general provider-throughput speedup.

`fleet_screen_v3` separately corrects its latency boundary to submission
through terminal-event receipt, excluding later observer batch delay. That
measurement correction is not a runtime performance improvement. A regression
with a one-second processing delay still reports the actual 20 ms turn time.
One-slot parking is rejected before startup; an eight-bot, two-slot synthetic
screen passed creation, completion, parking four turns, release, and restart.

Validation: 58 Rust tests, 16 focused Python tests, strict all-feature Clippy,
formatting, and diff checks passed. All provider traffic was synthetic and
local, with no credentials or paid calls. Captures, scripts, and full binary
hashes are ignored under `.local/streaming-pacing-fix/`.

## Unsent reservation refunds and unbounded fleet submission

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. A pacing
reservation now distinguishes waiting for an HTTP startup slot from dispatch.
Cancellation or admission timeout before dispatch refunds its token estimate
and any request allowance actually debited. After dispatch, existing header
and usage accounting remains unchanged. This adds guard flags and arithmetic,
with no new allocation, lock acquisition, or database operation.

The normal-path screen compares `bcbc2516…` with `3f70009f…`: seven alternating
pairs, 16 warmup turns and 1,000 measured turns per run, two synthetic model
calls per turn, eight context items, and eight retained turns. All 14,000
measured turns completed. Every run sent the same normalized payload hash and
3,465,230 request bytes.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 1.956 | 1.893 |
| Sampled peak daemon RSS, MiB | 13.125 | 13.047 |
| Per-run p95 turn latency, ms | 3.132 | 2.933 |

CPU fell 3.2%, p95 latency 6.4%, and peak RSS 80 KiB. Per-run ranges overlap:
CPU 1.879–2.012 versus 1.865–2.058 ms/turn; RSS 12.984–13.203 versus
13.016–13.125 MiB; p95 2.877–3.187 versus 2.873–3.357 ms. This screen found
no regression; it does not establish a statistically significant speedup.

A separate cancellation probe warmed a 1,000-token/minute pool, occupied the
single HTTP startup slot with another model, and interrupted a queued call
with an 800-token output cap before it reached the provider. After releasing
the slot, the next call remained blocked past the one-second observation
window on the baseline; the fixed binary completed it in 1.98 ms. The provider
confirmed that the cancelled request was never sent in either run. This is a
bounded stall reproduction, not a general throughput comparison.

The fleet-driver probe used the same current binary with eight bots,
`--max-active 0`, and 100 ms synthetic replies. The old driver completed in
0.85 s with one turn in flight; the corrected driver completed in 0.11 s with
eight. This corrects the workload's concurrency, not runtime execution speed.

Validation: 60 Rust tests, 18 focused Python tests, strict all-feature Clippy,
formatting, and diff checks passed. Regression coverage includes cancellation,
admission timeout, request limits learned while queued, and positive versus
unbounded fleet submission. No credentials or paid providers were used.
Scripts, captures, and full binary hashes are ignored under
`.local/unsent-pacing-fix/`.

## Request refunds and controlled restart recovery

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. Request
allowance now uses reservation accounting alongside token allowance. A newer
provider balance is reconciled net of pending requests before any cancellation
refund, including requests acquired before a limit became known. Request
reservations resolve at headers; absent request headers, the sent debit stays
spent. The change adds one counter per model pool, with no new allocation,
lock acquisition, or database operation.

The matched screen compares `3f70009f…` with `67001acb…` in two modes: ordinary
synthetic echo, and the same responses with request-limit headers (600,000 per
minute, 100,000 remaining). Each mode has seven alternating before/after pairs,
16 warmup turns and 1,000 measured turns per run, two calls per turn, eight
context items, and eight retained turns. All 28,000 measured turns completed.
Every run sent the same normalized payload hash and 3,465,230 request bytes.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Ordinary echo: daemon CPU, ms/turn | 1.896 | 1.897 |
| Ordinary echo: sampled peak RSS, MiB | 13.094 | 13.094 |
| Ordinary echo: per-run p95 latency, ms | 3.046 | 3.089 |
| Request headers: daemon CPU, ms/turn | 1.865 | 1.867 |
| Request headers: sampled peak RSS, MiB | 13.078 | 13.109 |
| Request headers: per-run p95 latency, ms | 2.927 | 2.933 |

CPU changed by +0.07% in both modes. P95 changed by +1.43% without request
headers and +0.19% with them. Median sampled RSS was unchanged or up 32 KiB.
Ranges overlap: ordinary CPU 1.851–2.178 versus 1.860–2.003 ms/turn, RSS
13.016–13.156 versus 13.047–13.188 MiB, and p95 2.962–16.950 versus
2.943–3.608 ms. With request headers, CPU was 1.859–1.900 versus 1.858–1.959,
RSS 13.047–13.109 versus 13.094–13.141 MiB, and p95 2.902–3.167 versus
2.902–3.594 ms. These screens show essentially flat overhead, not a speedup
or proof of exact equality.

The pacing regression uses a paused clock: after a fresh zero request balance
and cancellation of an unsent call, the baseline admitted another request
immediately. The fixed pool waits for the required one-second refill at
60 requests/minute. Coverage also checks out-of-order reports and responses
without request headers.

`fleet_screen_v4` now submits a bounded wave of synthetic turns held open until
the daemon is killed and its exit confirmed. It verifies that the expected
number of bots recover as interrupted. This removes the half-completed-fleet
race and works with a single bot. Restart timings have a new workload and
must not be compared to v1–v3 as equivalent work. A full eight-bot, two-slot
screen completed eight turns, parked four, drained five including the anchor,
and recovered two interrupted bots. Separate restart regressions cover one
bot, eight unbounded bots, and eight bots with a two-slot limit, followed by
successful new work after recovery.

Validation: 61 Rust tests, 19 focused Python tests, strict all-feature Clippy,
formatting, and diff checks passed. All traffic was synthetic and local;
no credentials or paid providers were used. Scripts, captures, and full binary
hashes are ignored under `.local/request-restart-fix/`.

## Retry accounting across interruption

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. Compare
`67001acb…` with `64c2e927…`. Retry counters now outlive cancellation of a
model-call future, include partially elapsed pacing waits, and flush once per
execution segment on completion, failure, interruption, or parking. Unsent
retries cancelled during backoff or admission do not count as dispatched
attempts. An interrupt arriving during the flush is honored before retirement.
Hard process termination can still lose the current segment's unflushed counters.

The ordinary screen repeats the preceding section's contract: seven alternating
pairs per mode, 16 warmup and 1,000 measured turns per run, two calls per turn,
eight context items, and eight retained turns. All 28,000 measured turns
completed. Each run sent the same normalized payload hash and 3,465,230 bytes.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Ordinary echo: daemon CPU, ms/turn | 1.622 | 1.626 |
| Ordinary echo: sampled peak RSS, MiB | 13.094 | 13.141 |
| Ordinary echo: per-run p95 latency, ms | 2.494 | 2.509 |
| Request headers: daemon CPU, ms/turn | 1.599 | 1.608 |
| Request headers: sampled peak RSS, MiB | 13.078 | 13.109 |
| Request headers: per-run p95 latency, ms | 2.460 | 2.491 |

CPU changed by +0.24% and +0.58%; p95 changed by +0.59% and +1.25%.
Median sampled RSS increased by 48 KiB and 32 KiB. Run ranges overlap in
all three metrics. This is effectively flat overhead within local variability,
not proof of exact equality.

A separate affected-path screen runs seven alternating pairs, one warmup and
five measured turns per run, 256 context items, and eight retained turns. Each
turn reaches the same `tool_round_limit` after 100 successful echo tool rounds
and 100 billed retry failures. Both binaries record 100 retries, 200 model
rounds, and 1,000 input plus 1,000 output tokens per turn. All 70 measured turns
meet that contract; each run sends 1,000 requests, the same normalized payload
hash, and 12,965,452 request bytes. Batching reduces accounting updates from
100 to one per turn, while response, usage, and tool commits remain unchanged.

| Retry-heavy screen, median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 122.054 | 118.623 |
| Per-run mean turn latency, ms | 179.159 | 175.454 |
| Sampled peak RSS, MiB | 12.969 | 12.969 |

CPU decreased 2.81%, improving in six of seven pairs. Mean turn latency
decreased 2.07%, with substantial timing noise in two pairs. Memory was flat.
This supports a modest CPU improvement for repeated retries across tool rounds;
it is not a fleet-capacity or real-provider throughput claim.

Validation: 61 Rust tests, 23 focused Python tests, strict all-feature Clippy,
formatting, and diff checks passed. Three cancellation regressions fail against
the saved baseline and pass after the fix. Coverage includes dispatched versus
unsent retries, partial pacing waits, persistence after interrupt and restart,
and parking/resumption without double-counting. All traffic was synthetic and
local. Scripts, captures, and full hashes are ignored under
`.local/retry-accounting-fix/`.

## Top-level Responses rate-limit errors

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. The
`64c2e927…` baseline is compared with `7663633c…`. The fix recognizes a
Responses `error` event's top-level `code=rate_limit_exceeded` regardless of
message wording. It adds a check only in the error branch, with no allocation,
lock, database operation, or change to successful-response parsing.

Seven alternating pairs use the preceding section's ordinary echo contract:
16 warmup and 1,000 measured turns per run, two calls per turn, eight context
items and eight retained turns. All 14,000 measured turns completed. Every run
sent identical normalized payloads and 3,465,230 request bytes. A separate seven
pairs use the preceding retry-heavy contract: one warmup and five measured
turns per run, each with 100 billed failures and 100 successful tool rounds.
All 70 measured turns reached the expected round limit with equal durable
usage/retry totals; every run sent 1,000 requests and 12,965,452 normalized
request bytes with matching payload hashes. This uses the existing nested
error format so both binaries perform equivalent work; top-level errors fail
prematurely on the baseline and therefore cannot form a throughput comparison.

| Median across seven runs | Before | Fixed |
| --- | ---: | ---: |
| Ordinary echo: daemon CPU, ms/turn | 1.897 | 1.886 |
| Ordinary echo: per-run p95 latency, ms | 2.969 | 2.921 |
| Ordinary echo: sampled peak RSS, MiB | 13.172 | 13.141 |
| Retry-heavy: daemon CPU, ms/turn | 132.835 | 133.610 |
| Retry-heavy: per-run mean latency, ms | 190.813 | 191.681 |
| Retry-heavy: sampled peak RSS, MiB | 12.906 | 12.922 |

Ordinary CPU changed by -0.55% and p95 by -1.63%; retry-heavy CPU changed by
+0.58% and mean latency by +0.46%. Sampled memory changed by -32 KiB and
+16 KiB. These small variations indicate effectively flat overhead, not a
speedup claim.

Validation: 62 Rust tests, 18 focused runtime tests, strict all-feature Clippy,
formatting, and diff checks passed. The new classification regression fails
before the fix. Runtime coverage verifies that a top-level error with different
message wording paces, retries, completes, and records one retry; non-rate-limit
errors remain terminal. All provider traffic was synthetic and local. Scripts,
captures, and full hashes are ignored under `.local/top-level-rate-fix/`.

## Fleet controller slice regression check

Observed 2026-09-17 on the same Darwin arm64 host, external power, Rust
1.98.0. The 32-agent socket echo workload as before, two series of one
excluded warmup and three measured runs, on binary `f3001f7f…` (follow-all,
any-mode waits, the `stats` op, and storage-worker counters). All runs passed
with 32 concurrent provider requests and no quality warnings. On this path the
slice adds three clock reads and three relaxed atomic adds per storage job, and
one hash lookup per fan-out for `*` followers.

| Metric | Pacing tree (Astra's review) | Series 1 | Series 2 |
| --- | ---: | ---: | ---: |
| Sampled peak target RSS, MiB | 17.52 (17.25–17.94) | 17.58 (17.52–17.73) | 17.78 (17.66–17.92) |
| Observed target CPU, seconds | 0.294 (0.294–0.311) | 0.315 (0.312–0.335) | 0.326 (0.296–0.351) |
| Per-run p95 turn latency, ms | 594.9 (593.6–600.6) | 617.2 (607.6–618.4) | 606.1 (595.4–624.8) |

The two series disagree with each other by as much as they disagree with the
baseline, and the second's ranges (0.296 to 0.351 s, 595 to 625 ms) span every
earlier reading of this screen. The host was not quiet: during the screens
the window server, a media analysis daemon, and a system predictor were each
using a third to a half of a core. Nothing added here runs per byte or per
message; the recorded cost is within this screen's own noise on this host,
and the sequential 1,000-turn screen Astra used for the pacing fixes is the
better instrument if a difference needs to be established. Captures:
ignored `.local/bench/slice-controller-socket-32/` and `-32b/`.

## Controller fixes and CLI consistency

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. The
uncommitted controller baseline `f3001f7f…` is compared with final binary
`80941699…`. The fixes publish creation/fork events, preserve global replay
gaps after deletion, and correct `wait --any` exit status. CLI validation,
help, and JSON formatting now follow [one documented contract](CLI.md),
without a new dependency. Retention checks only whether a bot exists instead
of copying its full configuration. A single persistent watermark replaces
the fleet scan on each global replay page.

Seven rotating rounds compare the original, correctness-only (`5fab5e5e…`),
and final builds. Each run excludes 16 warmup turns and measures 1,000 turns,
two model calls per turn, eight context items, and eight retained turns.
All 21,000 measured turns completed; every run sent 2,000 requests with equal
normalized payload hashes and 3,697,230 normalized request-body bytes.
Provider and observer costs are outside daemon CPU/RSS. RSS is sampled every
10 ms; latency runs from submission through receipt of the terminal event.

| Median across seven runs | Original | Final |
| --- | ---: | ---: |
| Ordinary echo: daemon CPU, ms/turn | 2.023 | 1.983 |
| Ordinary echo: per-run p95 latency, ms | 3.607 | 3.512 |
| Ordinary echo: sampled peak RSS, MiB | 13.203 | 13.203 |
| Global replay: daemon CPU, ms/operation | 2.201 | 0.067 |
| Global replay: per-run p95 latency, ms | 2.973 | 0.236 |
| Global replay: ending RSS, MiB | 13.094 | 10.609 |

Ordinary CPU changed by -1.98%, p95 by -2.65%, and median peak RSS was
unchanged. These are effectively flat results, not a throughput speedup
claim: ordinary CPU ranges overlap (1.871–2.198 versus 1.892–2.047 ms/turn),
and one final run had a 9.646 ms p95. The correctness-only build's CPU median
was 1.995 ms/turn with the same median RSS; the small existence-check change
does not establish an independent speedup.

The separate global replay screen uses 10,000 **stored, idle** bots, with
16 warmups and 500 measured operations per run, seven alternating pairs.
Each operation subscribes from the latest cursor, receives `follow_live`,
and unsubscribes on the same socket; it verifies that no durable events are
replayed. Neither build calls a provider. CPU fell 96.97%, p95 fell 92.06%,
and ending RSS fell 2.484 MiB. This measures cursor catch-up across fleet
metadata, not active-agent capacity or full-transcript replay throughput.
The final query reads one watermark row instead of scanning every bot.

An experiment caching five additional retention statements was rejected:
in its seven-round comparison, CPU increased from 1.919 to 2.172 ms/turn
and median peak RSS from 13.219 to 13.453 MiB. Those extra cached statements
are not in the final implementation. The schema-14 migration scans existing
event IDs once to reconstruct older gaps; migration time is outside these
steady-state measurements.

All traffic is synthetic and local. Scripts, full hashes, raw measurements,
and rejected-experiment evidence are ignored under `.local/controller-fixes/`.
Validation on the final implementation: 65 Rust tests, 74 focused Python
integration tests, strict all-feature Clippy, formatting, and diff checks passed.

## Stats accounting fixes

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. The
preceding binary `80941699…` is compared with `b6bc4ac2…`. Stats now reports
the shared transport's request loads once, retains provider-scoped model
pools, counts the stdio session, and reads database/WAL sizes using the
canonical path already resolved at open. No model-request counters, locks,
or path lookups were added. Transport load vectors fall from one per provider
to one per stats response.

Both screens use seven alternating before/after pairs, run sequentially.
Stats polling registers eight providers sharing 64 HTTP client shards,
excludes 32 warmup requests, then measures 4,000 stats requests per run.
All providers and pools remain idle; it verifies the same zero-load state
through each build's response shape. No provider calls occur. Ordinary echo
uses the preceding screen's 16 warmups, 1,000 measured turns per run, eight
context items, and eight retained turns. All 14,000 measured turns completed;
each run made 2,000 requests with equal normalized payload hashes and
3,697,230 normalized request-body bytes. Observer and synthetic provider
CPU/RSS are excluded.

| Median across seven runs | Before | After |
| --- | ---: | ---: |
| Stats: daemon CPU, ms/operation | 0.0485 | 0.0388 |
| Stats: per-run p95 latency, ms | 0.141 | 0.103 |
| Stats: ending RSS, MiB | 10.875 | 11.000 |
| Stats: encoded transport/provider fields, bytes | 1,315 | 328 |
| Ordinary echo: daemon CPU, ms/turn | 1.925 | 1.949 |
| Ordinary echo: per-run p95 latency, ms | 3.123 | 3.273 |
| Ordinary echo: sampled peak RSS, MiB | 13.203 | 13.219 |

Stats polling uses 20.0% less CPU, its p95 falls 27.3%, and its
transport/provider fields shrink 75.1%. Those bytes exclude the rest of the
response and its changing counters. Ending stats RSS rises 128 KiB, so this
is a CPU and response-size improvement, not a demonstrated memory saving.
Ordinary echo CPU rises 1.2%, p95 rises 4.8%, and peak RSS rises 16 KiB.
The ordinary CPU ranges overlap (1.853–2.008 versus 1.857–2.055 ms/turn),
as do p95 ranges (3.000–4.094 versus 3.009–3.548 ms). This screen does not
establish a meaningful ordinary-turn performance change or an active-fleet
capacity improvement. RSS is sampled every 10 ms for echo and once after
polling for stats; it is not a live-heap measurement.

Captures and scripts: ignored `.local/stats-fixes/`. Regression tests cover
an active request shared by two providers and WAL reporting through an alias,
including after that alias is removed. Validation: 65 Rust tests, 49 Python
CLI/daemon/runtime tests, strict all-feature Clippy, formatting, and diff
checks passed.

## Reservation labels and zero-timeout polling

Observed 2026-09-17 on Darwin arm64, external power, Rust 1.98.0. Baseline
`b6bc4ac2…` is compared with `43b61a78…`. Stats labels the existing pacing
counter `reserved_requests`; it adds no request-path bookkeeping. Zero-timeout
waits now return ready outcomes and pending handles in the CLI, protocol, and
tool. After checking outcomes, an expired deadline completes directly without
allocating a timer task or waiting for a timer tick.

Seven alternating before/after pairs each exclude 16 warmup turns and measure
1,000 synthetic echo-tool turns, with eight context items and eight retained
turns. Only `echo` is registered in both builds so the changed wait-tool
description/schema does not change the comparison's requests. All 14,000
measured turns completed; every run sent 2,000 requests with equal normalized
payload hashes and 2,097,230 normalized request-body bytes. CPU/RSS cover the
daemon only, with RSS sampled every 10 ms; latency runs from submission to
receipt of the terminal event. This is an ordinary-turn regression screen,
not a measurement of the new polling operation versus the old validation error.

| Median across seven runs | Before | After |
| --- | ---: | ---: |
| Daemon CPU, ms/turn | 1.8160 | 1.8169 |
| Per-run p95 latency, ms | 2.925 | 2.935 |
| Sampled peak RSS, MiB | 13.203 | 13.109 |

CPU changed by +0.05%, p95 by +0.36%, and median peak RSS fell 96 KiB.
Treat this as effectively flat ordinary-turn performance, not a speedup:
CPU ranges overlap (1.783–1.843 versus 1.813–1.854 ms/turn), as do p95
ranges (2.859–3.247 versus 2.876–3.101 ms). Captures and scripts are in
ignored `.local/poll-fixes/`.

Validation: 65 Rust tests, 51 Python CLI/daemon/wait tests, strict all-feature
Clippy, formatting, and diff checks passed. Regressions verify completed and
pending CLI polls, mixed tool results, pending process handles, waiter cleanup,
and a request whose pacing reservation ends while its stream remains active.

## Foreground commands in the running count (#716)

`stats.running_processes` counted only the store's running process rows, so
a bot's foreground command, holding a process slot, showed as nothing
running. The registry now keeps one counter of foreground commands holding
a slot (one atomic add when the slot is taken, one subtract when the
command ends), and another of those a steer moved to the background, which
the store counts as a process of their own from then on; `stats` adds the
difference. Each foreground command pays two relaxed atomic operations, and
a lifted one two more; nothing is read or written in the store.

The Perf workflow's matched screen, base `main` against this branch at
65d224b (the counter before lifted commands were taken out of it, which
adds work only to a lift), on a GitHub runner:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 39.774 | 38.834 | -2.4% |
| Burst submit p99, ms | 6.392 | 6.478 | +1.3% |
| Release to terminal p99, ms | 13.994 | 13.9 | -0.7% |
| Idle RSS, MiB | 20.814 | 20.883 | +0.3% |
| Per idle bot, KiB | 1.526 | 1.484 | -2.8% |
| RSS after a turn each, MiB | 29.186 | 29.504 | +1.1% |
| Daemon CPU per turn, ms | 1.278 | 1.264 | -1.1% |
| Lifecycle CPU, s | 1.17 | 1.17 | -0.0% |
| Lifecycle p95 turn, ms | 581.848 | 579.764 | -0.4% |
| Lifecycle peak RSS, MiB | 26.795 | 27.488 | +2.6% |

Nothing moved past noise, and the gate counted no more store work per
turn. Sonny's rows moved within their noise.

## Background admission bound

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. The 32-agent socket echo workload as before, one excluded warmup and
three measured runs, on binary `46c617f2…` (background admission refused with
`capacity_exhausted` once as many jobs wait for a slot as can run, the
`queued_processes` stats field, and request read-ahead batches capped at 256
KiB as well as 64 items). The comparison binary `43b61a78…` is the tree at
the previous commit. All runs passed with 32 concurrent provider requests and
no quality warnings. On this path the slice adds one relaxed atomic load per
background start and one atomic decrement when the job takes its slot; the
read-ahead cap only sums per-item sizes the window query already returns.

| Metric | Previous commit | This slice |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.69 (17.50–17.69) | 17.73 (17.56–18.44) |
| Observed target CPU, seconds | 0.324 (0.322–0.329) | 0.299 (0.295–0.304) |
| Per-run p95 turn latency, ms | 596.8 (595.0–600.4) | 591.7 (590.6–642.4) |

Flat within this screen's noise; the echo workload starts no background
processes, so the admission check is never reached, and its windows are far
below the byte cap. The bound's behavior is covered by the wait-tool
regressions (a refused third job under a budget of one, and eight jobs
completing through a four-slot queue). Captures: ignored
`.local/bench/slice-backlog-socket-32/` and `slice-astra-controller-socket-32/`.

## Delivery modes

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. The 32-agent socket echo workload as before, one excluded warmup and
four measured runs. Three binaries, screened back to back within a few
minutes: the previous commit `fd8ad1d8…` rebuilt from a worktree, the slice
with a storage round trip at every round boundary (`b29bb992…`), and the
slice as committed (`e4e7bccc…`), where the store keeps an exact count of
queued steers and a boundary with nothing to absorb costs one atomic load.
The workload queues nothing and steers nothing, so this is the cost the
mechanism adds to ordinary turns: three boundary checks per two-round turn,
plus one indexed `UPDATE` that finds no queued turn at each finish.

| Metric | Previous commit | Round trip per boundary | As committed |
| --- | ---: | ---: | ---: |
| Sampled peak target RSS, MiB | 17.59 (17.52–17.72) | 17.76 (17.72–17.81) | 17.79 (17.77–17.81) |
| Observed target CPU, seconds | 0.337 (0.331–0.357) | 0.337 (0.323–0.350) | 0.323 (0.316–0.333) |
| Per-run p95 turn latency, ms | 628.6 (618.2–646.0) | 619.5 (613.4–627.0) | 619.5 (616.7–640.6) |

The host was busier than for the admission-bound screen a few hours earlier
(the same previous-commit tree then read 0.299 s and 592 ms), which is why
the three are compared against each other and not against that section. As
committed, CPU and p95 are level with the previous commit within the
screen's noise; RSS is up about 200 KiB, inside the range this screen has
shown for one binary. Captures: ignored `.local/bench/slice-prev-socket-32/`,
`slice-delivery-socket-32/`, and `slice-delivery-b-socket-32/`.

Validation: 68 Rust tests including two store contracts for the line (queue,
steer, ready, promotion at finish, ending a queued turn, the exact steer
count) and 131 Python tests including five daemon-level delivery tests
(ordering, steer at a shell boundary, a steer during the final call, ready
turns under `--max-active 1` with interrupt and delete, restart) and one CLI
test for `run --delivery`.

### Delivery review fixes

Observed 2026-09-18 on Darwin arm64, external power, Rust 1.98.0. The saved
pre-fix binary is `1a432379…`; the final candidate is `796e1c41…`. The fixes
preserve queued cancellation while a bot runs, wake queued successors after
parked interruption or retirement of an already-released task, preserve FIFO
admission when capacity opens, and preserve one ready head on restart.
Retention protects unfinished work and its preceding retained turns. Completion
is captured before pruning so a later steer's row cannot erase a current
waiter's answer.

Admission uses one cached, indexed ready-head lookup on an idle bot. The
retention boundary uses existing active/queued/ready indexes and a cached
statement, with no new index or schema. The query-plan audit planned 113 runtime
statement variants with no growing-table scans (Python SQLite 3.47.1).

Three matched synthetic screens, each with one excluded warmup and three
measured runs per binary. Values below are medians; these small screens do not
establish a general speedup or a tail-latency guarantee.

| Workload | CPU seconds, before → after | Peak RSS MiB, before → after | Per-run p95 ms, before → after |
| --- | ---: | ---: | ---: |
| 32-bot socket echo lifecycle | 0.330 → 0.289 | 17.828 → 17.859 | 590.9 → 590.4 |
| 16 bots, 128 submissions, 112 queued | 0.175 → 0.174 | 13.203 → 13.078 | 104.1 → 105.1 |
| 16 bots, 128 turns, retention 1 | 0.183 → 0.187 | 12.750 → 12.891 | 13.9 → 12.9 |

The socket screen uses the existing lifecycle boundary and observer. Every run
completed 96 turns with 32 simultaneous provider requests and no invalid
requests. Its candidate p95 ranged from 585.7 to 682.5 ms, versus 589.9–590.9 ms
for the baseline; one slower candidate run remains visible despite similar
medians. Candidate RSS ranged from 17.797 to 18.281 MiB. Earlier alternating
screens also varied in CPU and latency, so the lower final CPU median is not
attributed to an optimization of ordinary turns.

The two additional screens alternate binaries against a local synthetic
Responses fixture, with FULL SQLite durability and default limits. They measure
daemon CPU and sample daemon RSS every 10 ms, excluding fixture/controller
resources and daemon startup. The queue screen gates each bot's first request
until all 128 submissions are accepted, verifies exactly 112 queued admissions,
and checks all 128 final answers. Timing spans submission through completion;
answer verification follows the timed interval. The retention screen drains and
checks each 16-turn round before the next, including result reads in its timed
interval. It exercises retention without the pre-fix queue crash. Queue plus
retention, steering, and cancellation are covered by regressions, not ranked
against the failing baseline.

An initial retention screen showed extra CPU. In the subsequent three-way
comparison, CPU medians were 0.183 s for baseline, 0.192 s for the uncached
candidate (`6d4b3274…`), and 0.187 s for the final cached candidate. Baseline
CPU ranged from 0.180 to 0.194 s; the final candidate ranged from 0.186 to
0.187 s. Caching avoids repeated SQL preparation, but the small samples do
not establish a broader throughput improvement. Final queued-work CPU and
latency ranges overlap the baseline; retention's median RSS increase is
144 KiB, and the socket median increase is 32 KiB.

Validation: 71 Rust tests, strict Clippy, and 72 focused Python tests across
delivery, CLI, wait, and runtime behavior, with affected tests rerun after the
final changes. Regression coverage includes queued and steer cancellation,
parked and released-slot completion wake-ups, retention of live tool intents,
completion under queued/steered retention, FIFO admission, and ready-head
recovery. Captures and bounded probe scripts are in ignored
`.local/delivery-fix/`: `baseline-cached-screen/`, `candidate-cached-screen/`,
`queue-cached-results.json`, `retention-cached-results.json`, and
`queue_bench.py`. Earlier diagnostic screens are retained there too.

### Bounded steering absorption and explicit overrides

Observed 2026-09-18 on Darwin arm64, Rust 1.98.0. The saved pre-fix release
binary is `796e1c41…`; the final candidate is `d14b6879…`. Incompatible explicit
workspace/model overrides now leave a steer queued to run separately, without
letting later steers overtake it. Each round boundary drains a finite snapshot
through storage batches capped at 32 steers and 256 KiB of raw UTF-8 prompts.
Each batch is released before the next is loaded. A partial queued-steer index
keeps these reads independent of ordinary queued work; the query-plan audit
planned 114 statement variants with no growing-table scans (SQLite 3.47.1).

The matched release-daemon screen gates the first request for each of 16 bots,
then queues seven steers per bot before releasing the gate. Both binaries
completed 16 original turns, absorbed 112 steers, returned the expected final
answers, and made exactly 32 provider requests. The fixture also checked the
request histories: 16 contained one user item and 16 contained eight. Batching
does not add provider calls; a separate 70-steer regression verifies this across
multiple storage batches.

One warmup per binary was excluded, followed by three measured runs per binary
in alternating order. Values are medians (ranges). The stdio daemon uses FULL
SQLite durability and default limits against a synthetic Responses fixture.
Daemon CPU is measured after bot creation through completion, RSS is sampled
every 5 ms, and latency runs from submission to receipt of the original turn's
terminal event. Startup, bot creation, and controller/fixture resources are
excluded.

| Metric | Before | After |
| --- | ---: | ---: |
| Daemon CPU, seconds | 0.0605 (0.0588–0.0668) | 0.0633 (0.0567–0.0672) |
| Sampled peak daemon RSS, MiB | 13.063 (13.047–13.063) | 13.063 (13.047–13.109) |
| Per-run p95 turn latency, ms | 65.7 (62.7–67.1) | 65.9 (60.7–71.7) |

Memory and latency medians are similar. The CPU median increased by 2.8 ms,
with overlapping ranges; this short screen establishes neither a CPU speedup
nor a general performance non-regression guarantee.

A separate debug-build storage probe drains the entire backlog of 128 prompts,
each 256 KiB, in both versions. Seeding is excluded. Both use a file-backed
store with a 2 MiB SQLite cache; the baseline absorbs everything in one call,
while the candidate releases each bounded result before continuing. This
changes one large transaction into 128 bounded transactions. Three runs per
binary alternate order; RSS is sampled every 2 ms after seeding through exit.

| Storage probe metric | Before | After |
| --- | ---: | ---: |
| Sampled peak RSS, MiB | 47.188 (47.031–47.906) | 15.156 (15.078–15.156) |
| Absorption CPU, seconds | 1.238 (1.229–1.245) | 1.184 (1.184–1.188) |

The same full-backlog storage work uses about 68% less peak RSS. These are
debug storage-probe measurements, not daemon capacity or model-context results.
A one-prompt control measured median peak RSS of 11.109 → 11.453 MiB and CPU
of 0.0131 → 0.0132 seconds, with overlapping ranges. Captures and bounded probe
scripts are in ignored `.local/steer-fix/`: `bench.py`, `memory.rs`,
`runtime-results.json`, and `memory-results.json`. Full release-binary hashes
are recorded in the runtime capture.

Validation: 73 Rust tests, strict Clippy, and 74 focused Python tests across
delivery, CLI, wait, and runtime behavior. The affected ten-test delivery suite
was rerun after the final snapshot refinement. New regressions cover explicit
workspace/model overrides, deferred-steer ordering, byte and item limits,
late-arrival exclusion from the current snapshot, and exact provider-call
counts across multiple batches.

### Cancellation-safe steering completion and queued retention

Observed 2026-09-18 on Darwin arm64, AC power, Rust 1.98.0. Saved pre-fix
release binary: `d14b6879…`; candidate: `f4fe934b…`. Interrupting an absorbing
turn now finishes its in-flight bounded batch, including event publication and
waiter notifications, then stops before another batch. Two inline atomic flags
coordinate the execution future with its cancellation branch; there is no
additional task, allocation, store query, or provider call on ordinary turns.
Cancelled and failed queued work now applies configured retention in the same
storage job as completion, after capturing the outcome for existing waiters.

The deterministic cancellation regression blocks event output after the first
32 steers commit, interrupts the absorbing turn, then releases output. All 32
terminal events and steer events arrive, all registered waiters resolve, and
the next batch stays queued. It failed before the fix. The original daemon
probe also found no stranded steered outcomes in six candidate runs. With
`--retain-turns 1`, cancelling eight queued turns now leaves only the newest
turn's terminal event; an existing waiter for the oldest still receives its
captured result even when that completion prunes itself.

The two matched release screens use 16 bots and 128 submissions against a
synthetic Responses fixture, FULL SQLite durability, and default limits.
The steering screen above verifies 112 steered outcomes, 16 completed turns,
32 provider calls, and exact request history counts. The queue screen verifies
112 queued admissions and 128 completed turns with their expected final text.
It gates the first request per bot until all submissions are accepted. Daemon
CPU excludes startup and bot creation; daemon RSS is sampled every 5 ms for
steering and 10 ms for queueing. Latency spans submission through terminal-event
receipt. Controller and fixture resources are excluded. Retention is disabled
in both performance screens; the formerly incorrect cancellation/retention
path is validated for behavior, not ranked as equivalent work.

An initial five-run alternating screen, after one excluded warmup per binary,
showed median CPU of 0.0581 → 0.0623 s for steering and 0.1618 → 0.1768 s for
queueing. Queue p95 increased from 100.8 to 108.9 ms. This prompted a second
alternating screen of ten measured runs per binary, again excluding one warmup.
Repeat-screen values below are medians (ranges):

| Metric | Before | After |
| --- | ---: | ---: |
| Steering CPU, seconds | 0.0632 (0.0578–0.0687) | 0.0620 (0.0544–0.0658) |
| Steering peak RSS, MiB | 13.125 (12.953–13.141) | 13.070 (12.969–13.125) |
| Steering per-run p95, ms | 65.2 (61.5–78.8) | 64.7 (55.4–111.0) |
| Queue CPU, seconds | 0.1738 (0.1581–0.1839) | 0.1790 (0.1634–0.1873) |
| Queue peak RSS, MiB | 13.211 (13.078–13.250) | 13.234 (13.078–13.281) |
| Queue per-run p95, ms | 107.3 (97.4–113.6) | 109.3 (102.1–114.9) |

The larger initial CPU difference did not repeat. Memory is similar; the
repeat queue CPU median is about 3% higher, with overlapping ranges. One
candidate steering run has a 111 ms p95 outlier. These observations establish
neither a general speedup nor a tail-latency non-regression guarantee.

Validation: 74 Rust tests, strict Clippy, 75 focused Python tests across
delivery, CLI, wait, and runtime behavior, formatting and diff checks. Captures,
full binary hashes, and probe scripts are in ignored `.local/completion-fix/`:
`steering-results.json`, `queue-results.json`, `steering-repeat-results.json`,
`queue-repeat-results.json`, and `interrupt-probe.log`.

## Explicit configuration

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. The 32-agent socket echo workload as before, one excluded warmup and
four measured runs. The store no longer binds a provider set or toolset at
open; a turn compares its provider's family with the bot's at start, and the
client compares its stated daemon flags with `ready` at attach. Neither runs
per byte or per message. A first screen of the slice (`fad51e30…`, CPU
0.374 s) read well above the delivery slice's 0.323 s, so the committed tree
`e1ebc942…` was rebuilt from a worktree and screened back to back with the
slice binary.

| Metric | Committed tree | This slice |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.80 (17.66–17.89) | 17.96 (17.91–18.00) |
| Observed target CPU, seconds | 0.365 (0.335–0.371) | 0.373 (0.362–0.379) |
| Per-run p95 turn latency, ms | 618.3 (612.1–626.9) | 620.9 (615.4–625.0) |

The committed tree itself moved from 0.323 s to 0.365 s between the two
sessions, so the first reading was the host, not the slice. Side by side, CPU
and p95 are level within the screen's noise; RSS is up about 160 KiB, which
this screen has shown between runs of one binary before. Captures: ignored
`.local/bench/slice-prev2-socket-32/`, `slice-config-socket-32/`, and
`slice-config-b-socket-32/`.

Validation: 74 Rust tests, strict Clippy, formatting, and 139 Python tests,
including one runtime test that reopens a store without a bot's provider,
with the same provider name under another family, and with the provider back,
and one CLI test that attaches with unstated, restated, and mismatched
providers, tools, limits, and model.


## Configuration admission fixes

Observed 2026-09-18 on Darwin arm64, external power. Compared the pre-fix
working-tree binary `7b6fd12b…` with `33dcd025…`. Provider validation now runs
inside the existing admission/start storage job, before transcript mutation;
explicit model overrides no longer need a separate bot-inspection job. Duplicate
requests reconcile before validation. Client limit checks compare normalized
values and share the daemon's context minimums.

Four measured 32-agent socket echo runs per binary, each preceded by an excluded
warmup, alternating before/after order. Same workload, tools, observer, full
SQLite durability, follower/replay equality, resume and fork checks. All runs
completed 96 turns with no invalid provider requests. Values are medians of
per-run metrics, with ranges in parentheses.

| Metric | Before fix | After fix |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.766 (17.656–17.875) | 17.625 (17.562–17.641) |
| Observed target CPU, seconds | 0.3307 (0.3237–0.3309) | 0.3198 (0.3119–0.3269) |
| Per-run p95 turn latency, ms | 595.2 (591.0–597.6) | 591.1 (589.1–592.6) |

A separate warm-daemon CLI attachment screen ran `stats` with explicit matching
provider, model, tool and context flags. Each of four groups per binary excluded
five warmups and measured 40 invocations. Wall time includes process startup,
configuration validation, the stats request and JSON output. CPU and peak RSS
are per-client `wait4` measurements, excluding the already-running daemon and
Python controller. The table reports medians of each group's medians.

| CLI metric | Before fix | After fix |
| --- | ---: | ---: |
| Wall time, ms | 8.799 | 8.663 |
| CPU, ms | 5.530 | 5.437 |
| Peak RSS, MiB | 6.703 | 6.734 |

This screen shows no material slowdown; daemon CPU and RSS are modestly lower.
CPU and latency ranges overlap, so this is not a general speedup claim. The
client's temporary peak RSS rose by about 32 KiB. Network work and completed
lifecycle contracts match. These short synthetic conversations do not establish
long-history or large-fleet capacity.

Validation: 74 Rust tests, strict Clippy, 57 Python tests covering CLI, runtime,
and delivery, formatting and diff checks. Regression coverage includes disabled
idle exit and clamped limits, unchanged history on provider rejection, queued
work after a provider change, and idempotent replies after configuration changes.
Captures, binary hashes, measurement script and summaries are in ignored
`.local/config-fixes/` (`results.json`, `summary.json`, `measure.py`).


## Inherited-steer provider validation

Observed 2026-09-18, Darwin arm64 on external power, Rust 1.98.0. Compared
`33dcd025…` before the fix with retained candidate `40f6e761…`. An omitted
steer model can inherit the active override when the default provider is
unavailable or incompatible. The existing admission job performs one cached
primary-key lookup only after default validation fails; ordinary submissions
and steers with valid defaults gain no query, storage round trip, or retained
per-agent state. A steer that starts separately still validates its default
before appending its prompt.

The matched screen uses 16 active bots, seven steers per bot (112 total),
full SQLite durability, and a gated synthetic provider. Every run verifies 16
completed turns, 112 absorbed steers, exactly 32 provider requests, and the
expected input history and final answers. Daemon CPU spans submission through
completion; RSS is sampled every 5 ms. Latency spans initial submission through
completion, including the gate and steer submissions. It uses stdio, not CLI
processes or socket followers.

An initial four-pair screen suggested higher CPU. Ten alternating measured
runs per binary, after one excluded warmup each, did not repeat that result:
CPU medians were 0.05826 to 0.05739 seconds, p95 medians 61.26 to 61.62 ms.
A further ten-run comparison included an experimental cold helper (`1f3596e…`)
that reduced RSS but increased CPU relative to the inline fix; it was discarded.
The final comparison's per-run medians and ranges are:

| Metric | Before | Retained fix |
| --- | ---: | ---: |
| Daemon CPU, seconds | 0.05950 (0.05724–0.08639) | 0.05839 (0.05435–0.06286) |
| Sampled peak RSS, MiB | 13.109 (12.984–13.188) | 13.172 (13.047–13.250) |
| Per-run p95, ms | 63.14 (57.24–128.68) | 62.43 (60.21–96.98) |

CPU and latency overlap the baseline; there is no demonstrated general speedup.
Sampled RSS increased by about 64–120 KiB across the repeated screens. The newly
working missing-default case has regression coverage but no valid pre-fix
performance baseline. These measurements cover the equivalent valid-default
steering path, not long histories or fleet capacity.

Validation: 74 Rust tests, strict Clippy, 33 runtime/delivery tests plus two
query-plan tests. The focused inheritance regression also covers an incompatible
default, explicit matching and mismatching workspaces, an explicitly invalid
model, an idle bot, and cancellation that forces separate execution without
history mutation. Captures and scripts are in ignored `.local/inherited-steer-fix/`:
`runtime-results.json`, `repeat-results.json`, `cold-results.json`, and their
measurement scripts; the `inline` series in the final comparison is retained.

## Commit-ordered publication, per-bot steer flag, strict steering

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. Compared the committed tree `8bd5fd5b…` (rebuilt from a worktree)
with the slice binary `c35037ce…`, back to back. The storage worker now
publishes each job's committed events, and the outcomes of turns the job
ended, to one publisher before taking the next job; tasks and the service
publish nothing durable and resolve no waiters. Per job that is one indexed
read past the watermark (empty for most jobs) and, per event, one JSON parse
and one bounded channel send; the task-side entry publishing it replaces is
gone, as is the absorbing turn's cancellation guard. Each live turn carries
its own steer flag, answered by the job that starts or resumes it. A
completion's retention pass keeps that turn's own records.

The 32-agent socket echo workload as before, one excluded warmup and four
measured runs per binary:

| Metric | Committed tree | This slice |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.75 (17.70–17.81) | 17.92 (17.70–18.20) |
| Observed target CPU, seconds | 0.332 (0.327–0.346) | 0.344 (0.331–0.351) |
| Per-run p95 turn latency, ms | 627.3 (618.1–651.2) | 621.7 (618.9–631.9) |

CPU is up 3.6% at the median with overlapping ranges; p95 and RSS are within
noise. The read-back per job is the candidate if that difference holds up on
a quieter host; it is not attributed here.

The one-parked-bot screen (ignored `.local/steer-hint/bench.py`): 48 bots run
ten two-round `shell` turns each against the instant synthetic model, with
and without one further bot parked on a held peer and holding a queued
steer. Daemon CPU and storage jobs span the 480 turns; three alternating
pairs after one warmup, medians:

| Binary | Case | Daemon CPU, s | Storage jobs | Wall, s |
| --- | --- | ---: | ---: | ---: |
| Committed tree | no steer | 0.875 | 6,564 | 0.677 |
| Committed tree | one parked steer | 0.890 | 7,993 | 0.698 |
| This slice | no steer | 0.894 | 6,551 | 0.690 |
| This slice | one parked steer | 0.901 | 6,561 | 0.698 |

On the committed tree one bot's pending steer added about 1,430 storage
jobs to 480 unrelated turns, three per two-round turn, exactly the boundary
checks its global flag forced. On the slice the parked bot adds its own ten
jobs and nothing else. Captures: `.local/bench/slice-prev3-socket-32/`,
`slice-order-socket-32/`, and `.local/steer-hint/{prev,new}.json`.

Validation: 76 Rust tests, strict Clippy, formatting, and 144 Python tests.
New regressions: a store test that the worker publishes only committed rows
in commit order with outcomes after the events that end their turns; a
cancellation test where every committed steer batch is published and its
waiters answered although the task was cancelled, in rising cursor order,
exactly once; a daemon test where the firehose over eight bots with queued
and steered work receives strictly rising cursors equal to the replay;
strict-steer tests at store, protocol, and CLI level; and the two retention
tests adjusted for a completion keeping its own records.

### Bounded publisher shutdown

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. A background result task can retain the store after shutdown drops
the service. The publication stream then stays open; timing out an owned
publisher task handle detached it and left its stdout sender alive. Joining
the writer blocked the current-thread runtime indefinitely. Shutdown now
borrows that handle during the existing five-second drain and, on timeout,
cancels and awaits the publisher before joining stdout. The fix adds no
normal-turn queries, messages, allocations, or processing branches.

Compared the pre-fix binary `c35037ce…` with `af3c5811…`: one excluded
warmup each and four alternating measured pairs of the 32-agent socket echo
lifecycle workload, 96 completed turns and 192 synthetic provider requests
per run. SQLite FULL durability, follower/replay equality, restart, resume,
item retrieval, duplicate reconciliation, and historical forks were checked.
The Python controller/provider are outside the target accounting; these
figures do not measure Rust CLI invocation costs or background shutdown time.

| Metric | Before fix | After fix |
| --- | ---: | ---: |
| Sampled peak daemon RSS, MiB | 17.84 (17.83–17.94) | 17.66 (17.62–17.75) |
| Observed target CPU, seconds | 0.344 (0.340–0.357) | 0.334 (0.314–0.356) |
| Per-run p95 turn latency, ms | 629.0 (618.8–645.9) | 621.9 (620.0–623.1) |

No regression observed in this screen. CPU and latency ranges overlap;
these small samples do not establish a general speedup. Captures and the
paired driver are in ignored `.local/publisher-shutdown-fix/`.

The new regression starts a 30-second background command, keeps stdin open
and stdout draining, then shuts down. The baseline exceeded its eight-second
exit deadline; the fixed binary exits within it, releases the store for
restart, and preserves the completed turn's replay. Validation: 76 Rust tests,
20 focused Python tests, strict Clippy, formatting, and diff checks passed.

### Rechecking steers after queued cancellation

Observed 2026-09-18 on the same Darwin arm64 host with Rust 1.98.0. When
an incompatible workspace/model steer blocked absorption, the per-bot flag
was cleared. Cancelling that blocker did not re-arm it, so a strict steer
behind it could fail as stale despite another boundary remaining. The
cancellation job now sets the affected live turn's existing flag after the
queued turn ends. There is no added query in that job or change to ordinary
turn processing; only that bot rechecks its queue at the next boundary.

Compared `af3c5811…` with `c86e8d94…` on the one-parked-bot screen described
above: 48 workers, ten two-round shell turns each, with and without one
additional parked bot holding a steer. One warmup per binary/scenario was
excluded, followed by four alternating measured pairs. Medians:

| Case | Metric | Before | After |
| --- | --- | ---: | ---: |
| Ordinary work | Daemon CPU, s | 0.906 | 0.906 |
| Ordinary work | Storage jobs | 6,564 | 6,560 |
| Ordinary work | Wall time, s | 0.712 | 0.710 |
| Ordinary work | Daemon RSS after work, MiB | 14.41 | 14.46 |
| Unrelated parked steer | Daemon CPU, s | 0.902 | 0.904 |
| Unrelated parked steer | Storage jobs | 6,553.5 | 6,556.5 |
| Unrelated parked steer | Wall time, s | 0.702 | 0.703 |
| Unrelated parked steer | Daemon RSS after work, MiB | 14.55 | 14.46 |

No material steady-work regression observed, and no per-boundary storage
work returned on unrelated bots. This is a daemon-only screen using the
instant synthetic provider, not a peak-memory or cancellation-latency
measurement. One candidate ordinary-work run took 0.996 s; other measured
runs took 0.690–0.738 s. The small samples establish no speedup. Raw runs
and the driver are in ignored `.local/steer-rearm-fix/`.

A deterministic regression holds provider responses around the blocked
boundary, cancels the incompatible head, and checks both absorption into
the original turn and the model's subsequent input and answer. Both workspace
and model variants failed on the baseline and pass with the fix. Validation:
76 Rust tests, 19 focused Python tests, strict Clippy, formatting, and diff
checks passed.

## Explicit model and instructions

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. Compared the committed tree `2580e39a…` (rebuilt from a worktree)
with the slice binary `cd07f38f…`, back to back. `serve` no longer takes a
model or instructions; `create` requires both; the CLI resolves them from
`--model` or `AGENT_MODEL` and from `--instructions` or its built-in text;
shell tool children receive `AGENT_MODEL`, the running turn's effective
model, so a bot's peers default to its own. On ordinary turns the only new
work is one environment variable per shell child.

The 32-agent socket echo workload as before, one excluded warmup and four
measured runs per binary:

| Metric | Committed tree | This slice |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.70 (17.59–17.80) | 17.77 (17.73–17.91) |
| Observed target CPU, seconds | 0.336 (0.334–0.339) | 0.342 (0.333–0.347) |
| Per-run p95 turn latency, ms | 619.3 (615.0–622.8) | 621.6 (619.9–622.5) |

Level within the screen's noise on every metric, as expected for a change
that moves a string from the daemon to the client. Captures: ignored
`.local/bench/slice-prev4-socket-32/` and `slice-defaults-socket-32/`.

Validation: 76 Rust tests, strict Clippy, formatting, and 148 Python tests.
New regressions: `create` without a model or without instructions is
refused by name; a bot created with stated values keeps them across a
daemon restarted by a client with other ideas; the CLI refuses a new bot
without `--model` or `AGENT_MODEL` and accepts the environment default;
`stats --model` is a usage error; `--instructions-file` resolves in the
client. The test helpers now state a model and instructions on `create`,
as any client must.

### Existing-peer model fix

Observed 2026-09-18 on Darwin arm64, external power, Rust 1.98.0.
Compared the pre-fix working tree binary `7850585e…` with `ab2e6f78…`.
The client now reads `AGENT_MODEL` only on creation; continuing a peer
keeps its stored model unless `--model` explicitly overrides that turn.
This removes an environment lookup and string allocation from continuation
and inspection commands, with no extra RPC or storage work.

Two synthetic local screens, each with one excluded warmup per binary and
four measured runs, alternating binary order:

- Peer screen: 16 callers each submit four detached turns through shell/CLI
  to 16 existing peers. All 128 turns complete, with 192 provider requests.
  Whole-tree CPU uses waited-child resource accounting, including the daemon,
  shells and CLI processes; provider/controller work is excluded.
- CLI screen: 32 sequential detached continuations, with completion checked
  after each. Each binary sends exactly 113,248 provider-request bytes.
  macOS `time -l` records each CLI's actual peak RSS. CPU includes the
  daemon, CLI processes and the identical timing wrappers.

| Metric, median across measured runs | Before | After |
| --- | ---: | ---: |
| Peer screen CPU, seconds | 0.678 | 0.679 |
| Peer screen p95 parent-turn latency, ms | 45.6 | 42.9 |
| CLI screen median per-process peak RSS, MiB | 6.67 | 6.62 |
| CLI screen CPU, seconds | 0.248 | 0.256 |
| CLI screen median invocation time, ms | 8.90 | 9.05 |

Peer CPU is level; CLI peak memory is slightly lower in this screen.
CPU and latency ranges overlap, so these short screens establish no speedup.
Whole-tree RSS sampling misses short-lived CLI processes and varied widely;
it does not establish a peak-memory comparison. The per-CLI measurements
above use actual process high-water marks instead. Captures and probe scripts:
ignored `.local/model-default-fix/` (`performance.json`, `cli-peaks.json`).

The peer regression fails before the fix and passes after it. It covers new
peer inheritance, continuation with a different stored provider/model, explicit
turn overrides, and preservation of the stored choice. Validation: 76 Rust
tests, 28 focused Python tests, strict Clippy, formatting, and diff checks.

## Per-bot tools

Observed 2026-09-18 on the same Darwin arm64 host, external power, Rust
1.98.0. Compared the committed tree `df1d4563…` (rebuilt from a worktree and
screened with its own bench code, since its `create` does not know a `tools`
field) with the slice binary `4682cf7d…`. The daemon registers every tool
this build knows and `serve` takes no `--tools`; `create` requires the bot's
selection; the model is shown that selection and dispatch enforces it with a
`tool_not_available` result; definitions live once in the registry and the
request encoding once per distinct selection and family, in a bounded map.
Per turn that is one map lookup at start and one scan of the bot's names per
tool call.

The 32-agent socket echo workload as before, one excluded warmup and four
measured runs per binary:

| Metric | Committed tree | This slice |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.66 (17.62–17.78) | 17.64 (17.56–17.78) |
| Observed target CPU, seconds | 0.323 (0.298–0.343) | 0.344 (0.315–0.351) |
| Per-run p95 turn latency, ms | 597.1 (591.3–623.0) | 604.6 (594.9–625.8) |

The CPU medians differ by 6% with ranges that overlap almost entirely; RSS
is level and p95 within noise. The two were not run back to back (the
baseline followed a full rebuild), so the median gap is not attributed to
the slice's per-turn lookup. Captures: ignored
`.local/bench/slice-prev5-socket-32/` and `slice-tools-socket-32/`.

Validation: 76 Rust tests, strict Clippy, formatting, and 152 Python tests.
New regressions: `create` refuses an unknown or repeated tool and a missing
selection by name; a bot created with `echo` alone is shown only `echo` and
gets `tool_not_available` when its model calls `shell`, while a bot with
both is shown both; a fork keeps its source's selection; a daemon restarted
with other ideas changes nothing; `run --tools` on an existing bot is a
usage error, as `--instructions` now is; `ls` lists each bot's tools.

### Tool-selection review fixes

Observed 2026-09-18, Darwin arm64 on external power, Rust 1.98.0. Compared
the pre-fix per-bot-tools binary `06fcc5ec…` with `1d3c41a8…`, using the same
current observer and 32-agent socket echo workload above. Run order was
baseline, candidate, candidate, baseline; each batch had one excluded warmup
and two measured runs, giving four measured runs per binary. Builds and tests
finished before measurement. Every run passed, achieved the requested provider
concurrency, and reported no quality warnings.

| Metric | Before fixes | After fixes |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.74 (17.59–17.86) | 17.78 (17.58–17.91) |
| Observed target CPU, seconds | 0.316 (0.298–0.323) | 0.307 (0.302–0.311) |
| Per-run p95 turn latency, ms | 590.7 (586.8–601.0) | 589.5 (587.8–599.6) |

These overlapping ranges show no material regression from the fixes; the
2.8% lower CPU median is not evidence of a speedup. This isolates the review
fixes, not the entire per-bot-tools slice versus the earlier committed runtime.
The workload checks durable replay/follow equality, restart, resume, and forks;
it measures the daemon tree, excluding Python observers and Rust CLI invocations.
Captures and the alternating driver are under ignored `.local/toolset-fix/`.

The migration now refuses populated stores whose tool selection was never
recorded, leaving their data and schema version intact; empty stores migrate.
It uses an existence query only on migration, with no turn-loop work added.
The live fleet driver now supplies its same five tools to every measured bot
and the warmup. Its regression checks actual synthetic provider requests;
this restores the intended workload rather than claiming an efficiency gain
from removing the accidentally advertised `history` tool. No paid calls ran.
Validation: 77 Rust tests, 66 Python tests, strict Clippy, formatting, and diff
checks. Both new regression assertions failed before the fixes.

## Cache-hit accounting

Observed 2026-09-18 on Darwin arm64, external power, Rust 1.98.0. The store
now keeps `cached_input_tokens` per turn and `input_tokens` plus
`cached_input_tokens` per bot, both reporting `cache_hit`, and `stats`
carries daemon-lifetime totals from three atomics. Per usage report that is
two more columns in the same `UPDATE`s and three relaxed adds; no new
statement, hop, or index.

The live check is one long conversation per provider through the real
endpoints (ignored `.local/cache-hit/run.py`): 48 turns of a fixed
500-byte prompt answered with one word, `--context-bytes 12288` so the
window's hysteretic start moves several times during the run, and the ratio
read back from `turns` after each turn. Spend was cheap tokens only.

| | gpt-5.6-luna | claude-sonnet-5 |
| --- | ---: | ---: |
| Overall cache hit, whole conversation | 0.724 | 0.851 |
| Turns whose prefix missed (window moved) | 13 of 48 | 6 of 48 |
| Cache hit on the other turns, median (min) | 0.911 (0.797) | 0.951 (0.938) |
| Largest request, input tokens | 3,672 | 7,927 |
| Turn latency, median, miss / hit, s | 1.04 / 0.80 | 1.48 / 1.57 |

The shape is the same on both: between window moves the provider serves
everything but the new prompt from its cache, and every move costs one turn
that misses in full, because the request prefix after the instructions
begins with a different item. The miss turns fell at
0, 1, 2, 3, 12, 16, 20, 24, 29, 32, 38, 43, 46 on luna (the first four are the cache warming up
below the provider's minimum prompt) and at 0, 20, 26, 32, 38, 44 on
Sonnet, whose tokenizer fits about twice as many turns in the same bytes.
So the hit ratio is set by move frequency, and move frequency by the
three-quarters target: dropping a quarter of the window per move here meant
a full miss every three turns on luna and every six on Sonnet. A lower
target would move less often, at the price of less context on the average
turn; with luna's numbers, a half-window target would raise the overall hit
from about 0.72 to about 0.83 while the average request shrank by a sixth.
Whether that trade is worth it is a context-quality question (item 15), not
a cost one, and the rule stays at three quarters until that evaluation
exists. Captures: `.local/cache-hit/luna.json` and `sonnet.json`.

The 32-agent socket echo screen, committed tree `a2140ed5…` (rebuilt from
a worktree, screened with its own bench) against the slice binary
`b28804b6…`, one excluded warmup and four measured runs each: RSS 17.75
(17.58–17.91) versus 17.90 (17.84–17.92) MiB, CPU 0.345 (0.328–0.351)
versus 0.339 (0.320–0.351) s, p95 604.3 (596.8–641.7) versus 604.6
(591.9–617.3) ms. Level within noise, as two more columns in existing
updates and three atomic adds should be. Captures: ignored
`.local/bench/slice-prev6-socket-32/` and `slice-cache-socket-32/`.

Validation: 78 Rust tests, strict Clippy, formatting, and 153 Python tests.
New regressions: a store test for per-turn and per-bot cached counts
and the ratio's rounding and zero case; a daemon test where a fixture that
reports cached tokens on one turn shows the expected per-turn, per-bot,
listing, and `stats` figures.

### Cache-accounting review fixes

The daemon now counts usage once when each provider attempt returns. Recording
a completion's usage after its output was rejected by storage does not add it
again. Schema-19 migration reconstructs cached counts from retained usage
events and validates them against existing turn and bot totals. Pruned or
invalid usage that prevents reconstruction fails the opening transaction with
`store_migration_usage_unavailable`, preserving the store and its version.
Backfill streams events through the turn/kind index, uses prepared updates,
and never loads conversation content. Current-schema startup and the turn loop
do not run the backfill.

Observed 2026-09-18. The matched 32-agent socket echo screen compared the pre-fix binary
`24d3af43…` with `492be79e…`, on Darwin arm64, external power, Rust 1.98.0.
Both used the same current observer. Order: baseline, candidate, candidate,
baseline; each batch had one excluded warmup and two measured runs. Builds and
tests finished before measurement. All runs passed replay/follow equality,
restart, resume, and fork checks, achieved requested provider concurrency, and
reported no quality warnings.

| Metric | Before fixes | After fixes |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.87 (17.66–17.98) | 17.85 (17.72–18.00) |
| Observed target CPU, seconds | 0.305 (0.282–0.315) | 0.288 (0.284–0.296) |
| Per-run p95 turn latency, ms | 588.4 (588.1–615.1) | 590.0 (587.0–606.8) |

Ranges overlap. No material regression is visible; the 5.5% lower CPU median
does not establish a speedup. This measures these fixes against the cache
accounting slice, not the entire slice against an earlier runtime. The charged
boundary is the daemon tree; Python observers and Rust CLI invocations are
outside it. Captures and the alternating driver: ignored `.local/cache-fix/`.

A separate synthetic migration screen seeded 100 bots with one retained usage
event per turn in schema 18, then opened copies with the fixed binary. Across
three runs each, startup through ready **including migration** took 12.9 ms
(12.2–13.3) for 1,000 turns and 30.6 ms (30.2–30.8) for 10,000. RSS at ready
was 11.05 and 13.22 MiB respectively; these are ready samples, not peak-memory
measurements. A bot's migrated totals were checked against the seeded values
in each run. This measures the one-time
reconstruction cost separately from the steady workload.

Validation: 79 Rust tests, 32 focused Python tests, strict Clippy, formatting,
and diff checks. Regressions cover migrated multi-report turns, failed usage,
forks, reopen, rollback when usage was pruned, and exactly-once daemon totals
for rejected completions and failed/retried provider calls. The two new
regressions failed before the fixes. Only synthetic providers were used.

## Paced turns and active slots

Observed 2026-09-19 on Darwin arm64, external power, Rust 1.98.0, binary
`652b9fa`'s tree. Two synthetic providers on one daemon: A refuses every
call with 429 and a one-second Retry-After, so its turns sit in the pacing
gate and retry; B answers instantly. Eight bots on each. Eight A turns are
submitted first and given a second to reach the gate, then eight B turns
with `delivery: queue`; the driver waits fifteen seconds for them
(ignored `.local/pacing-slots/bench.py`).

| `--max-active` | A turns waiting | B admitted as | B finished in 15 s | B latency, max |
| ---: | ---: | --- | ---: | ---: |
| 8 | 0 | running | 8 of 8 | 6 ms |
| 8 | 8 | ready | 0 of 8 | blocked |
| 9 | 8 | ready, then running | 8 of 8 | 4 ms |
| 12 | 8 | ready, then running | 8 of 8 | 6 ms |
| unbounded | 8 | running | 8 of 8 | 8 ms |

A turn waiting on a closed pool holds its active slot for as long as it
retries, up to 64 paced attempts or the 300 s retry budget. When the
throttled provider's turns fill the limit, a healthy provider's work does
not start at all; one free slot is enough for it to proceed, serially. So
the coupling is real and total at the boundary, and it reaches any fleet
that sets an explicit limit and mixes providers: the ten-thousand-bot
screen ran at 1,024, and one throttled provider could have parked 1,024
turns in its gate while every other provider's bots waited as `ready`.

After the fix, the same driver on the slice binary: a turn whose pool is
closed by a rate limit for 250 ms or more parks at the model-call boundary
as a durable `paced` row, holding no task and no slot, and the service
resumes it when its time comes. With the same eight throttled turns:

| `--max-active` | A turns paced | B admitted as | B finished in 15 s | B latency, max |
| ---: | ---: | --- | ---: | ---: |
| 8 | 8 | running | 8 of 8 | 2 ms |
| 9 | 8 | running | 8 of 8 | 7 ms |
| 12 | 8 | running | 8 of 8 | 7 ms |
| unbounded | 8 | running | 8 of 8 | 5 ms |

A throttled turn now costs the limit nothing while it waits; it is live
only for the attempt itself. On ordinary turns the change adds one
comparison per retry decision. Captures: ignored
`.local/pacing-slots/before.json` and `after.json`.

The ordinary-turn screen, committed tree `29cfe068…` (rebuilt from a
worktree, screened with its own bench) against the slice binary
`bbaf9d65…`, one excluded warmup and four measured runs each: RSS 17.59
(17.41–17.64) versus 17.80 (17.75–17.92) MiB, CPU 0.351 (0.347–0.354)
versus 0.344 (0.329–0.354) s, p95 593.4 (591.0–598.6) versus 597.3
(591.6–691.7) ms. CPU and p95 medians are level; one slice run carried a
692 ms p95 outlier with no matching CPU movement, and RSS is up about 200
KiB, both inside what this screen has shown for one binary. Nothing here
runs on an unpaced turn beyond one comparison per retry decision and one
timer arm in the run loop that sleeps while no turn is paced. Captures:
ignored `.local/bench/slice-prev7-socket-32/` and `slice-paced-socket-32/`.

Validation: 79 Rust tests, strict Clippy, formatting, and 156 Python tests.
New regressions: four throttled turns on a four-slot daemon park and a
healthy provider's four queued turns complete within three seconds, with
the paced turn still busy to submit and interruptible; a paced turn
survives a restart, resumes, and ends at the paced-attempt cap with its
retries kept across both segments, after which the bot runs again. The
existing retry and pacing tests hold with retry numbering and pacing time
continuing across a park.

### Paced-admission and retry-scope review fixes

Observed 2026-09-19, Darwin arm64, external power, Rust 1.98.0. The review
found that a call joining an already-closed pool still held an active slot,
and cumulative retries from an earlier model call could exhaust a later
call's budget. Admission now returns long rate-limit waits to the turn for
parking, including FIFO waiters present when another call closes the pool.
The unfinished call's attempts and retry-time budget persist with the park;
the next successful tool round starts a fresh call budget. Cumulative retries
count only dispatched retries. Park state and accounting commit together.

A synthetic four-second pool closure with one active slot compared pre-fix
binary `78ac55d4…` with `74e8cf67…`, in baseline/candidate/candidate/baseline
order. After one turn closed its pool, another bot joined that pool and
healthy-provider work was submitted. Healthy submit-to-finish latency was
4,005–4,012 ms before and 2.3–3.1 ms after. This isolates admission blocking;
it is not a model-throughput measurement.

The ordinary 32-agent socket echo lifecycle screen used the same observer,
three turns per agent, 20 chunks of 256 bytes at 25 ms intervals, a 4 KiB
history fixture, and the `echo,shell,read,write,edit` selection. Four alternating
batches each had one excluded warmup and two measured runs, giving four
measured runs per binary. Builds and tests finished before measurement.
All runs passed the lifecycle checks and reported no quality warnings.

| Metric, median (range) | Before fixes | After fixes |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.73 (17.66–17.81) | 17.90 (17.81–18.06) |
| Observed target CPU, seconds | 0.337 (0.335–0.339) | 0.328 (0.324–0.342) |
| Per-run p95 turn latency, ms | 593.1 (591.8–598.3) | 594.1 (591.5–594.9) |

CPU median is 2.8% lower, but overlapping ranges do not establish a speedup.
P95 is effectively level (+0.18%); RSS median increased 0.16 MiB (+0.9%).
The charged boundary is the daemon and descendants; Python observers and
Rust CLI invocations are excluded. Captures, binaries, and drivers are in
ignored `.local/paced-fix/`.

Validation: 80 Rust tests, 78 relevant Python tests, strict Clippy, formatting,
and diff checks. Both new integration regressions failed before the fixes.
Coverage also checks already-waiting FIFO callers, no reservation or retry
spent by admission parking, and exactly 64 attempts/63 dispatched retries
across a parked restart. Only synthetic providers were used.

### Elapsed parked-time accounting

Observed 2026-09-19, Darwin arm64, external power, Rust 1.98.0. A park now
stores its start timestamp and charges elapsed time when it resumes or
finishes, in the same transaction that clears the park. This includes daemon
downtime and capacity delays past the wake-up deadline, without charging
unused future waiting on interruption. It adds no query or write; ordinary
turns do not read the clock for this accounting.

Before the fix, interruption after roughly 50 ms charged 9,999 ms, and a
restart after 600 ms charged only the scheduled 299 ms. Both regression
tests now pass; another restart preserves the settled counter exactly.

The same 32-agent socket echo workload and charged boundary described above
compared binaries `74e8cf67…` and `bdaa0295…` in baseline/candidate/candidate/
baseline order. Each batch excluded one warmup and measured two runs, giving
four measured runs per binary. Builds and tests finished before measurement;
all lifecycle checks passed with no quality warnings.

| Metric, median (range) | Before elapsed-time fix | After elapsed-time fix |
| --- | ---: | ---: |
| Sampled peak target RSS, MiB | 17.80 (17.77–17.84) | 17.88 (17.80–18.06) |
| Observed target CPU, seconds | 0.335 (0.287–0.371) | 0.350 (0.323–0.367) |
| Per-run p95 turn latency, ms | 589.0 (587.4–594.8) | 596.2 (591.0–597.9) |

RSS median increased 0.08 MiB, CPU 4.5%, and p95 1.2%. Ranges overlap;
this small screen establishes neither a speedup nor a regression and does
not prove exact performance equality. Captures, binary hashes, and the driver
are in ignored `.local/paced-elapsed-fix/`.

Validation: 80 Rust tests, 31 relevant Python tests, strict Clippy, formatting,
and diff checks. The interruption and late-restart regressions failed before
the fix. Only synthetic providers were used.

## Pacing inputs per provider

The following screen records the initial implementation, including its
experimental sixteen-request cold-start cap. That cap was subsequently
removed: unknown pools now admit freely, with reported limits and refusals
providing feedback. These results do not describe the current cold-start
policy; the comparison below records the removal separately.

Observed 2026-09-19 on Darwin arm64, external power, Rust 1.98.0. Compared
the committed tree `8ba85986…` (rebuilt from a worktree) with the slice
binary `e3ee0cde…`. Three changes to the pacing gate: pools are keyed by the
family's idea of a quota, so a dated snapshot shares its alias's pool; the
estimate is a cost with input and output shares, paced per dimension the
provider publishes, which for Anthropic adds the input-token and
output-token limits beside the total; and a cold pool lets sixteen requests
out and holds the rest until any response's headers have arrived. On a
warm pool the gate does what it did, over three buckets instead of one;
the bootstrap branch is one flag test per admission.

The cold-burst screen (ignored `.local/bootstrap/bench.py`): 96 bots submit
one turn each at once to a daemon that has never seen the provider. The
fixture keeps a continuously refilling allowance of 60 requests per minute,
publishes the Responses rate-limit headers on every reply, answers 429 with
a one-second Retry-After when empty, and holds every reply's headers for
500 ms, as a real provider holds them until the first token. Two runs per
binary:

| | Committed tree | This slice |
| --- | ---: | ---: |
| Provider calls for 96 turns | 132 | 96 |
| Refused with 429 | 36 | 0 |
| Turns that retried | 36 | 0 |
| Wall to finish all 96, s | 37.8 | 37.2 |

Before, the whole burst went out before any headers came back, the 36
calls beyond the allowance were refused, and each of those turns retried.
After, sixteen went out, their headers taught the limit half a second
later, and the rest were paced into the allowance; the wall is the
allowance's own 36 seconds either way. With the fixture answering
instantly instead, neither binary is refused: the store spaces turn starts
by a few milliseconds and the first headers arrive within that, which is
why the screen holds headers.

The 32-agent socket echo screen, committed tree against the slice binary,
one excluded warmup and four measured runs each: RSS 17.80 (17.66–18.03)
versus 17.79 (17.69–17.91) MiB, CPU 0.323 (0.308–0.327) versus 0.322
(0.310–0.345) s, p95 592.3 (590.5–593.9) versus 590.8 (584.5–643.1) ms.
Level on every median; one slice run carried a 643 ms p95 outlier. Captures:
ignored `.local/bootstrap/{before,after}.json`,
`.local/bench/slice-prev8-socket-32/`, and `slice-pacing-socket-32/`.

Validation: 83 Rust tests, strict Clippy, formatting, and 159 Python tests.
New unit tests: a cold pool caps at sixteen until headers arrive and never
again after; Anthropic's output limit paces an output-heavy call while an
input-heavy one proceeds, and a dimension the provider never publishes
constrains nothing; dated snapshots map to their alias's pool and version
numbers do not. The startup-bound test warms its pool with one answered
turn first, since it is about `--max-connecting`, not cold pools.

Review follow-up: the first response now wakes bootstrap waiters even when
it carries no rate-limit headers. The same paused-clock probe, with sixteen
initial streams kept open, measured admission delay after those headers at
50 ms before and 0 ms after the fix. This isolates an unnecessary timer
wait; it is not a wall-clock throughput or CPU measurement. The existing
bootstrap test now requires admission within 10 ms of virtual time and
failed before the fix. An informed pool gains no extra notifications, and
the change adds no allocations, locks, or database work. All 83 Rust tests,
strict Clippy, formatting, and diff checks pass after this correction.

### Removing the cold-start cap

Decision and observation, 2026-09-19: unknown provider capacity does not
justify an inferred concurrency limit. The sixteen-request cap, its
`informed` flag, polling branch, and special notification were removed.
Reported limits still teach the shared buckets, and rate-limit refusals
still pause and park affected turns. Caller-selected local resource bounds
remain independent. Initial refusals are an accepted discovery cost.

Compared the capped binary `4b0ef97e…` with uncapped `10bbd5cf…` on Darwin
arm64, external power, Rust 1.98.0. Each run started a fresh daemon and
submitted 32 short synthetic turns. Every case used baseline/candidate/
candidate/baseline order, with two cold runs per binary and no warmup.
Fast fixtures returned headers immediately; slow fixtures delayed them by
200 ms. Ample fixtures allowed 100,000 requests/minute; the constrained
fixture allowed 30, continuously refilled, and returned a one-second
Retry-After with each refusal. Header-less fixtures omitted limit headers.
Builds and tests finished before measurement. All turns completed.

| Fixture | Batch wall ms, capped → uncapped | Per-run p95 ms, capped → uncapped | Refusals per run, capped → uncapped |
| --- | ---: | ---: | ---: |
| Ample, fast | 36.4 → 38.5 | 7.2 → 7.8 | 0 → 0 |
| Ample, slow | 424.8 → 224.5 | 411.2 → 213.0 | 0 → 0 |
| No limit headers, fast | 32.7 → 36.9 | 6.4 → 7.7 | 0 → 0 |
| No limit headers, slow | 425.4 → 228.7 | 409.0 → 217.7 | 0 → 0 |
| Constrained, slow | 4,836.0 → 4,643.4 | 2,609.1 → 2,417.7 | 0 → 2 |

Values are medians of two runs. Slow ample and header-less fixtures finish
about 46–47% sooner because admission no longer waits for the first replies.
The constrained fixture makes 34 provider calls instead of 32, with two
successful retries; slightly lower completion time here does not establish
a general improvement under rate limits.

Initial fast header-less CPU readings increased from 33.9 to 38.3 ms, so
that case received six further cold runs per binary in alternating ABBA
batches. Median CPU was then 37.9 (31.3–38.5) versus 35.8 (30.7–39.8) ms;
batch wall time 32.5 (26.7–32.7) versus 30.3 (26.0–33.9) ms; sampled peak
RSS 12.38 (12.30–12.41) versus 12.37 (12.23–12.44) MiB. These overlapping
ranges establish no fast-provider speedup or regression. Across the initial
matrix, median RSS changes stayed within 0.11 MiB. This is a short cold-start
screen, not sustained-load or active-capacity evidence.

CPU is the daemon's process CPU between submissions and observed completion;
RSS is sampled every 5 ms through bot creation, turns, and result inspection.
The Python controller and provider are excluded; these turns execute no
tools. Latencies use controller receive timestamps. Captures, full ranges,
binary hashes, and the driver are in ignored `.local/unrestricted-pacing/`.

Validation: all 83 Rust tests, 10 targeted Python runtime tests, strict
Clippy, formatting, and diff checks passed. The new burst regression failed
with the cap and now admits 128 requests without waiting for any headers.
The caller-selected startup-bound test again starts cold, without a warmup;
pacing, retry, interruption, and restart tests continue to pass.

## One TLS setup for every connection shard (A2)

`agent serve` to its bound socket, release build, a fresh HOME, no SSL
environment variables, default limits (64 HTTP/2 shards), median of 7 on
a Linux cloud box:

| Build | Median | Fastest |
| --- | ---: | ---: |
| `main` | 215 ms | 164 ms |
| One shared TLS setup | 17 ms | 16 ms |

Each shard's client used to build its own TLS setup, and each build read
the system's root certificates again (248 files under `/etc/ssl/certs`).
The shards and the websocket path now share one `rustls` setup with the
platform verifier, so the certificates load once. Nothing on a turn's
path changes; requests verify as before. With one shard
(`--max-active 64`) start was already about 24 ms, which the shared setup
now matches at any shard count. On macOS the platform verifier asks the
Security framework instead of reading files; that cost per client was
not measured here.

## Storage counters by operation

Observed 2026-09-19 on Darwin arm64, external power, Rust 1.98.0. Every
store job now carries the name of the store method it performs, and the
worker keeps per label a count, queued and ran totals, the slowest run, and
two fourteen-bucket log-spaced latency histograms (bounds in `buckets_us`,
100 µs to 1 s), reported by `stats` under `store.operations`. Per job that
is one uncontended lock and a few adds after the three clock reads it
already paid; the map allocates once per distinct operation.

A sample from sixteen bots running four two-round `shell` turns each
against the instant synthetic model, the eight busiest operations by time
run (percentiles read from the histograms):

| Operation | Jobs | Ran, ms | Slowest, ms | Ran p50 | Ran p99 | Queued p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `append` | 128 | 28 | 0 | <250us | <500us | <2500us |
| `begin` | 64 | 17 | 0 | <500us | <1000us | <2500us |
| `finish` | 64 | 17 | 0 | <250us | <1000us | <2500us |
| `tool_finish` | 64 | 12 | 0 | <250us | <500us | <2500us |
| `tool_start` | 64 | 10 | 0 | <250us | <500us | <2500us |
| `window` | 128 | 5 | 0 | <100us | <500us | <2500us |
| `create` | 16 | 2 | 0 | <250us | <250us | <100us |
| `items_by_ids` | 128 | 2 | 0 | <100us | <100us | <2500us |

The screen the item was written for is the store-scale one (item 3); this
sample shows the shape a controller sees: which operations are slow, how
often, and whether the wait was in the queue or on the disk.

The 32-agent socket echo screen, committed tree `ad739fa2…` (rebuilt from a
worktree) against the slice binary `c47c1be0…`, one excluded warmup and four
measured runs each: RSS 17.77 (17.73–17.81) versus 17.92 (17.83–17.95) MiB,
CPU 0.309 (0.290–0.322) versus 0.315 (0.304–0.326) s, p95 593.4
(591.6–644.0) versus 593.0 (589.8–597.8) ms. Level within noise; RSS is up
about 150 KiB, inside this screen's own spread. Captures: ignored
`.local/bench/slice-prev9-socket-32/` and `slice-counters-socket-32/`.

Validation: 83 Rust tests, strict Clippy, formatting, and 159 Python tests.
The fleet stats test now checks that every job is counted under its method,
that each histogram's buckets sum to that method's count, and that the
per-operation counts sum to the worker's job count.

### Consistent counter snapshots

Review follow-up, 2026-09-19: aggregate atomics and operation counters could
describe different instants. A concurrent regression failed before the fix
with 382 total jobs and 495 in the operation breakdown. Stats now copies the
operation records under one short lock, then derives totals and formats JSON
outside it. This removes three atomic updates per job. Totals sum nanoseconds
before rounding; independently rounded operation times can still differ from
the rounded total by less than one millisecond per operation.

The release probe performed 10,000 storage jobs while repeatedly reading
stats: the original run found 620 inconsistent snapshots in 61,099 reads;
the fixed run found none in 61,880. Read counts depend on scheduling; this
probe establishes reconciliation, not relative throughput.

Matched 32-agent socket echo screen on Darwin arm64, external power,
Rust 1.98.0: pre-fix binary `c47c1be0…` versus fixed `561c7be0…`, in
before/after/after/before batches. Each batch excluded one warmup and measured
two runs, for four measured runs per binary. Identical three-turn workloads
completed with the lifecycle and follower/replay checks intact. Median
(minimum–maximum):

| Metric | Before | Fixed |
| --- | ---: | ---: |
| Daemon CPU, ms | 282.9 (279.0–290.7) | 284.9 (280.2–300.0) |
| Sampled peak RSS, MiB | 17.89 (17.88–17.94) | 17.95 (17.84–18.00) |
| Per-run p95 turn latency, ms | 588.16 (586.11–589.61) | 588.22 (586.64–589.64) |

The ranges overlap; this screen establishes neither a regression nor a
speedup. It does not measure sustained high-frequency stats polling. Captures,
binary hashes, and probes are in ignored `.local/review-store-counters/`.
Validation: 84 Rust tests, two focused daemon stats tests, strict Clippy,
formatting, and diff checks passed.

## Mass interrupt

Observed 2026-09-19 on Darwin arm64, external power, Rust 1.98.0, binary
`437fbc6`'s tree. Two fleets, interrupted all at once (ignored
`.local/mass-interrupt/bench.py`): in `stream` every turn is mid-request
against a provider that holds the response open; in `shell` every turn is
running a foreground `sleep 60`. All N interrupts are written back to back
on one stdio connection. Time runs from the first interrupt written to the
last `turn_finished` received; for `shell`, also until no child process
remains. Daemon CPU is the delta over the stop.

| Fleet | Bots | All sent | Last terminal event | Processes gone | Daemon CPU | Every turn ended |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| stream | 256 | 0.4 ms | 49 ms | n/a | 50 ms | `interrupted` |
| shell | 256 | 0.4 ms | 66 ms | 80 ms | 82 ms | `uncertain` |
| stream | 1,024 | 2.0 ms | 198 ms | n/a | 207 ms | `interrupted` |
| shell | 1,024 | 2.5 ms | 768 ms | 782 ms | 892 ms | `uncertain` |

This single screen observed about 0.2 ms of daemon CPU per streaming turn
and 0.8 ms per shell turn, the latter being the process-group kill, the
reap, and the finish job; the stream fleet's `finish` histogram put 989 of 1,024
finishes under 250 µs. A thousand bots mid-request are durably stopped in
0.2 s and a thousand with live commands in 0.8 s, their processes gone at
the same moment according to the sampler. This is exploratory: child-count
readiness includes both shells and their children, and daemon-descendant
enumeration can miss reparented processes. These samples do not establish
linear scaling or prove every owned process has stopped.

The screen exposed a usability gap: turns stopped mid-shell ended `uncertain`
and their bots refused new work until forked. Streaming turns ended
`interrupted` and stayed usable. The initial fix below recorded cancelled
results for explicit stops. Subsequent review found its claim that every tool
had stopped was too strong: native file I/O and background commands can outlive
cancellation. The current contract records unknown execution outcomes honestly
and keeps the bot usable after either cancellation or crash recovery.
After the change, the same screen at a thousand bots on the slice binary:

| Fleet | Bots | Last terminal event | Processes gone | Daemon CPU | Every turn ended |
| --- | ---: | ---: | ---: | ---: | --- |
| stream | 1,024 | 193 ms | n/a | 200 ms | `interrupted` |
| shell | 1,024 | 712 ms | 724 ms | 866 ms | `interrupted` |

In that initial fix, the shell fleet ended `interrupted` with a `cancelled` result recorded
for each killed command, and every bot accepted new work at once. This was a single interruption screen,
not a repeated performance comparison. The finish job answers the executing call in the
same transaction that ends the turn, one more node and event per bot.

The 32-agent socket echo screen, committed tree `a4215d72…` (rebuilt from a
worktree) against the slice binary `9e14f646…`, one excluded warmup and four
measured runs each: RSS 17.98 (17.81–18.08) versus 17.66 (17.58–17.73) MiB,
CPU 0.302 (0.289–0.321) versus 0.310 (0.296–0.330) s, p95 588.5
(587.7–612.1) versus 593.7 (590.0–596.9) ms. Level within noise; an
ordinary turn never takes the interrupt path. Captures: ignored
`.local/mass-interrupt/{before,after}.json`,
`.local/bench/slice-prev10-socket-32/` and `slice-interrupt-socket-32/`.

Validation: 84 Rust tests, strict Clippy, formatting, and 159 Python tests.
Those checks described the initial slice. The follow-up below replaces the
strong cancellation claim and the blocked recovery contract.

### Usable bots after unknown tool outcomes

2026-09-19 follow-up: cancellation and crash recovery now append an honest
`tool_outcome_unknown` result for executing calls without a committed result,
close planned calls as cancelled, and release the same named bot for more work.
No tool is replayed. Schema 20 repairs previously blocked bots once at startup,
including when operational records were pruned. Normal successful completion
keeps its existing pending-tool query; transcript repair is off that path.

Matched 32-agent socket echo lifecycle screen, pre-fix binary `9e14f646…`
versus candidate `585031a4…`. ABBA batch order, two excluded warmups and four
measured runs per binary. Same tools (`echo,shell,read,write,edit`), three turns,
4 KiB retained history, and restart/replay/fork/follower checks. All runs passed.
These measurements cover normal lifecycle overhead, not interruption latency.

| Metric, median (range) | Before | After |
| --- | ---: | ---: |
| Daemon CPU | 352 (325–371) ms | 346 (339–353) ms |
| Sampled peak RSS | 17.75 (17.67–18.02) MiB | 17.80 (17.61–18.22) MiB |
| Turn p95 | 623 (614–628) ms | 621 (618–650) ms |

Ranges overlap: no clear regression or established speedup. Captures and the
comparison driver are under ignored `.local/review-interrupt/`.

Validation: 85 Rust tests, 55 targeted Python runtime/wait/accounting tests,
strict Clippy, formatting, and diff checks. Coverage includes cancellation,
crash during a shell call followed by successful use of the same bot, queued
continuation, both provider result formats, pruned-record migration, and
idempotent reopening without duplicate tool results.

## Lost processes and pruned artifacts

2026-09-19. Two contract slices, no scheduler or storage-path change on the
ordinary turn. `process_lost` now means supervision ended: the daemon no
longer owns the command and never records its result, and a hard kill of the
daemon leaves the child running. The restart test kills only the daemon while
a background `sleep 1; printf written > survived` is parked on, confirms the
file is absent at the kill, recovers the handle as `process_lost`, and then
observes the write landing about a second later. An artifact read for a turn
retention has emptied answers `artifact_pruned` for the producer and for a
fork whose transcript holds the output node; the check runs only on the miss
path, walks the reader's lineage back to the turn's own prompt node, and
tests the turn's nodes for the call's result.

The 32-agent socket echo screen, committed tree `c971efbe…` (rebuilt from a
worktree) against the slice binary `a17d4b18…`, one excluded warmup and four
measured runs each, run back to back on external power: RSS 17.91
(17.77–18.02) versus 17.77 (17.66–17.81) MiB, CPU 0.323 (0.319–0.335) versus
0.326 (0.310–0.360) s, p95 618.1 (615.1–620.8) versus 624.7 (618.6–630.1) ms.
Level within noise, as expected for a change confined to artifact misses.
Captures: ignored `.local/bench/slice-prev11-socket-32/` and
`slice-retention-socket-32/`.

Validation: 85 Rust tests, strict Clippy, formatting, the query-plan audit,
and 161 Python tests.

## Bot identities

2026-09-19. Bots gained a store-wide integer identity that is never reused
after delete, and `submit` accepts `bot_id` so a retry pinned to an identity
the name no longer holds is refused rather than started as fresh work on the
namesake. The cost on the ordinary path is one primary-key lookup per
submission, on the storage thread inside the same job as `begin`.

The 32-agent socket echo screen, committed tree `c971efbe…` (rebuilt from a
worktree) against the slice binary `e378e056…`, one excluded warmup and four
measured runs each, run back to back on external power: RSS 18.00
(17.77–18.64) versus 18.22 (18.11–18.25) MiB, CPU 0.313 (0.303–0.318) versus
0.313 (0.301–0.321) s, p95 590.3 (588.8–620.0) versus 590.5 (585.8–654.8) ms.
Level within noise. The slice binary also carries the items 11 and 12 changes
screened above. Captures: ignored `.local/bench/slice-prev12-socket-32/` and
`slice-identity-socket-32/`.

Validation: 86 Rust tests, strict Clippy, formatting, the query-plan audit,
and 163 Python tests.

### Identity migration at fleet scale

2026-09-19 follow-up. The first schema-21 backfill counted every preceding bot
for every row, making startup quadratic. It now copies each existing row ID
once and seeds allocation from `MAX(id)`, preserving deletion gaps. Empty
stores start at zero. This changes only migration; ordinary turn execution and
already-migrated stores take the same paths as before.

Two runs per binary in ABBA order, using fresh copies of the same schema-20
store with 40,000 idle bots, empty instructions, and no turns. Pre-fix binary
`e378e056…`, candidate `ad6cff8f…`, Darwin arm64, Rust 1.98.0. No warmups excluded.
Readiness measures process spawn through the stdio `ready` event. CPU and peak
RSS use `/usr/bin/time -l` through clean shutdown; CPU has 0.01-second reporting
resolution. No provider requests occur. Every migrated store was checked for
40,000 distinct positive IDs and a sequence matching the maximum assigned ID.

| Metric | Before, two runs | After, two runs |
| --- | ---: | ---: |
| Ready | 18.766 / 18.721 s | 0.346 / 0.054 s |
| CPU | 18.28 / 18.29 s | 0.04 / 0.03 s |
| Peak RSS | 14.39 / 14.41 MiB | 14.33 / 14.30 MiB |

The CLI's automatic migration/startup path on another identical copy completed
`turns --bot b0` in 0.063 s, below its 10-second deadline. These are migration
measurements, not active-agent throughput claims. Captures and comparison
script: ignored `.local/review-identities/`.

Validation: 41 store-contract tests, strict Clippy, formatting, diff checks,
and the real CLI startup probe. Regression coverage includes sparse and empty
stores, allocation and forking after migration, and non-reuse after deleting
the highest identity and restarting.

## Store scale

2026-09-19. Corrected `bench.store_scale` screen: one store grown past 1 GB
and then 10 GB across 4,096 light bots and 8 heavy bots. The heavy group
receives a quarter of the growth turns. Both groups receive half text turns
(4 KiB prompts) and half shell turns (1,000,000 bytes of requested output,
retained as an artifact with a bounded preview). Each heavy bot receives both
shapes. The result records the actual submitted mix at each growth stage.

Darwin arm64, external power, 32 GiB RAM; binary SHA-256
`ad6cff8f98d0b5fa532fbe7111636000cb9cdf46569a426fd052f3ee9ed2392b`.
The binary is identical to the candidate in the preceding identity-migration
screen. These fixes change only benchmark code and documentation, not the
Rust runtime. This is one exploratory run, not a speedup or regression claim.

Each latency cell covers 32 completed turns. Light batches admit at most 32
turns at once; heavy batches admit at most 8 because each bot runs one turn
at a time. These are bounds, not achieved provider-stream concurrency. The
first/repeat paging columns are consecutive reads on the live store: neither
establishes a cold cache. Request body sizes come from the synthetic HTTP
server and include protocol fields and tool schemas as well as context.

| At target | 1 GB | 10 GB |
| --- | ---: | ---: |
| Store plus WAL before checkpoint probes | 992 MiB | 9,593 MiB |
| Cumulative growth submissions (excludes checkpoint probes) | 1,920 | 18,560 |
| Heavy bot history before deletion | 68 turns | 596 turns |
| Shell turns on the deleted heavy bot | 34 | 298 |
| Growth rate | 169 turns/s | 119 turns/s |
| Light bot, text turn p50 / p95 | 3.8 / 9.6 ms | 7.3 / 10.5 ms |
| Heavy bot, text turn p50 / p95 | 34.2 / 66.7 ms | 114.1 / 125.4 ms |
| Light bot, shell turn p50 / p95 | 206.7 / 362.6 ms | 291.2 / 361.4 ms |
| Heavy bot, shell turn p50 / p95 | 143.8 / 150.2 ms | 314.2 / 333.0 ms |
| Storage per light text turn | 1.3 ms | 1.7 ms |
| Storage per heavy text turn | 4.3 ms | 8.0 ms |
| Heavy text mean request body | 2.03 MiB | 7.24 MiB |
| `window` per call (light / heavy text) | 0.13 / 1.25 ms | 0.53 / 3.13 ms |
| `tool_finish`, 1 MB output, daemon-lifetime mean | 4.4 ms | 4.8 ms |
| `bots`, 17 pages of 256, first / repeat | 27.3 / 30.2 ms | 39.6 / 44.4 ms |
| `turns`, heavy bot, first / repeat | 1.3 / 1.0 ms (2 pages) | 40.8 / 8.1 ms (10 pages) |
| `events`, 256 rows, first / repeat | 1.1 / 0.9 ms | 5.7 / 1.2 ms |
| Fork, delete fork | 1.46, 0.85 ms | 0.55, 0.47 ms |
| Delete heavy bot | 40.2 ms | 692.8 ms |
| Clean restart to `ready` | 13.0 ms | 24.6 ms |
| Crash restart to `ready`, 32 held requests | 25.6 ms | 29.0 ms |
| Held requests observed / interrupted turns verified | 32 / 32 | 32 / 32 |
| Schema-21 migration replayed, restart to `ready` | 20.4 ms | 24.2 ms |
| Sampled daemon peak RSS through checkpoint | 52.8 MiB | 55.7 MiB |
| Sampled WAL peak through checkpoint | 5.0 MiB | 19.5 MiB |

The storage-per-turn rows sum the per-operation count times its mean running
cost during each batch and divide by 32; queue wait is excluded. Counts and
means come from the daemon's storage worker. `tool_finish` is the mean since
that daemon started, including growth and checkpoint turns, not only the
32-turn shell probe. Startup includes process launch and waiting for `ready`.
Every crash probe captures a fresh provider request count, waits for 32 new
held requests, fails on timeout, kills the daemon, and checks all 32 exact
turn IDs after restart. Recovery verification is outside the startup timing.

What this run supports:

- Startup, recovery, and these bounded reads remained in the tens of
  milliseconds on this host. The 10 GB store fits within its 32 GiB RAM;
  this does not establish a cold-storage or page-cache limit.
- Larger heavy histories increase context-reading work: the heavy text
  batch averages 10 `items_by_ids` jobs per call at 1 GB and 35.9 at 10 GB,
  with measured request bodies growing from 2.03 to 7.24 MiB. Storage time
  is only part of end-to-end latency, which also includes the synthetic
  provider's parsing and transport. This run does not isolate store size
  from history length or prove identical costs at other sizes.
- Deletion remains one storage job. The 693 ms deletion with 596 turns
  and 298 shell outputs identifies a concrete stall to address with bounded
  retention work. It does not establish that the cost depends only on the
  deleted bot's data.
- The WAL reached a sampled 19.5 MiB peak. Sampling is every 500 ms, so
  short memory/WAL peaks can be missed. The run does not establish checkpoint
  behavior over hours, and no CPU profile attributes the throughput limit.

The earlier `store-scale-1-10-c` interpretation is superseded: growth gave
heavy bots only text, its crash barrier reused stale counts, and consecutive
reads were labeled cold/warm. Its latency values are not comparable to this
corrected workload. The earlier `store-scale-1-10` and `-b` runs also suffered
from accumulated observer notifications. The current screen clears those
notifications per batch and snapshots phase peaks without later mutation.

Not covered: hours of sustained writes (item 16's soak), a store larger than
host RAM, achieved stream concurrency during growth, model quality, or total
provider/observer/descendant-process resources. RSS here is the daemon alone.
Capture: ignored `.local/bench/store-scale-reviewed-1-10/result.json`; the
10 GB temporary store was removed after completion. Validation: 21 focused
benchmark tests, including workload balance, timeout rejection, and two
successive real crash/restart checkpoints; Python compilation and diff checks.

## Retention in pieces and the storage reader

2026-09-19. Two follow-ups from the store-scale screen, measured with
targeted probes before and after, then the 32-agent socket screen. Slice
binary versus the committed tree `80c97dc` rebuilt from a worktree; Darwin
arm64, external power.

**Context reads.** Eight heavy bots with 300 turns of 32 KiB prompts, so each
model call carries the full 8 MiB default context, and 32 light bots. The
probe (ignored `.local/context-read/bench.py`) runs three batches of 32
turns three times each: heavy only (at most eight in flight, one per bot),
light only, and eight heavy with 24 light. Client latency, and the storage
worker's own per-batch accounting of `items_by_ids`, the batches that stream
window items into the request body.

| Batch | Before p50 / p95 | After p50 / p95 | `items_by_ids` queued, before → after |
| --- | ---: | ---: | ---: |
| Heavy only | 78–85 / 97–98 ms | 32–45 / 46–68 ms | 560–634 ms → 5–6 ms |
| Light only | 2.4–2.5 / 3.5–3.9 ms | 2.3–2.6 / 3.4–3.9 ms | 5–8 ms → 0–1 ms |
| Mixed, all 32 | 13.5–16.5 / 103–107 ms | 2.7–3.5 / 52–55 ms | 284–300 ms → 1–6 ms |

Before, the 34 item batches of every heavy call ran on the writer, and every
other job in the batch queued behind them: a light turn sharing the batch
went from 2.4 to 14 ms at the median. After, those batches run on a second
query-only connection on its own thread. The heavy calls still serialize on
that reader (their total ran time rose from 180 to 245–268 ms per batch,
the reader's cache being cold where the writer's was warm), but nothing else
waits for them: the mixed batch's light turns are back at their light-only
cost, and the mixed p95 is now the heavy turns themselves.

**Deletion.** One bot with 300 shell turns whose 1 MB outputs are artifacts
(307 MiB store), a socket daemon, the `delete` sent on one connection and 64
text turns on 64 other bots run on another connection meanwhile (ignored
`.local/retention-pieces/bench.py`). The same 64 turns with nothing else
running cost 2.9–3.2 ms at the median and at most 7 ms.

| Retention piece | Light turns during the delete, p50 / p95 / max | Delete wall | Jobs, slowest |
| --- | ---: | ---: | ---: |
| One job (before) | 3.1 / 10.1 / 99.8 ms | 155 ms | 1, 97 ms |
| 16 turns | 7.9 / 46.5 / 62.3 ms | 189 ms | 95, 8 ms |
| 4 turns (chosen) | 13.4 / 28.3 / 30.8 ms | 226 ms | 86, 4 ms |

The one-job delete stalls whoever is queued behind it for its whole length,
here 100 ms and at 10 GB 693 ms, and leaves the rest untouched. Pieces
spread that cost: every job of a turn in flight can land behind one piece,
so the worst case falls with the piece size while the median rises with
the number of pieces, and the delete itself takes longer. Four turns bounds
the worst wait at about thirty milliseconds for a 300 MB deletion and is the
default; the constant is one line. The piece loop runs on a task of its
own, not in the service loop: the first version looped inside `dispatch`,
and a turn submitted on another connection still waited the whole delete,
because the loop was holding every request behind it.

**Ordinary path.** The 32-agent socket echo screen, committed tree
`7b36ecd6…` against the slice binary, one excluded warmup and four measured
runs each, run in separate batches an hour apart: RSS 17.84 (17.75–17.91)
versus 18.22 (18.16–18.30) MiB, CPU 0.344 (0.326–0.353) versus 0.334
(0.322–0.369) s, p95 620.0 (615.9–638.2) versus 589.4 (587.6–590.9) ms. The
extra 0.4 MiB is the reader connection and its page cache. The p95 gap is
between batches, not back to back, and matches earlier runs of the same
committed tree at 590 ms, so it is host noise, not a speedup. Captures:
ignored `.local/bench/slice-prev13-socket-32/` and `slice-reader-socket-32/`,
`.local/context-read/{before,after}.json`,
`.local/retention-pieces/socket-{before,after,after4}.json`.

Validation: 87 Rust tests, strict Clippy, formatting, the query-plan audit,
and the Python suite. New coverage: a deletion interrupted between pieces
finishes at the next open and leaves the fork's shared prefix intact; a bot
being deleted refuses `submit` and `fork` and still answers `bot_exists` to
`create`; explicit prune pieces cover the same records as one pass; a
40-turn delete runs as several storage jobs through the protocol.

**Retention shutdown follow-up (2026-09-19).** Pending explicit prune/delete
loops now belong to a reaped task set. Shutdown cancels and awaits them before
joining stdout; committed pieces survive and deletion resumes at next open.
A regression seeds one million small cancelled turns, starts each operation,
and keeps stdin open through shutdown. Both paths timed out before the fix
and now exit within the test's three-second deadline with retention unfinished.
All 89 Rust tests, five focused runtime tests, strict Clippy, and formatting pass.

Matched 32-agent socket echo lifecycle screen on macOS arm64 with AC power:
pre-fix binary `283e7903…` versus candidate `1d6c80e3…`, before/after/after/before
batches, one excluded warmup plus two measured runs per batch (four per binary).
Both execute the same 96 turns, tools, restart, replay, and historical forks.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Target peak RSS | 18.18 (18.13–18.33) MiB | 18.13 (17.95–18.19) MiB |
| Observed target CPU | 0.310 (0.307–0.313) s | 0.314 (0.306–0.322) s |
| Turn p95 | 588.1 (586.9–595.3) ms | 586.8 (585.4–587.4) ms |

The deletion-interference probe above also ran in before/after/after/before
order, two runs per binary, with 300 shell turns, a 307 MiB store, and 64 light
turns during deletion. Light-turn p50 was 13.33–14.12 ms before versus
13.08–13.32 ms after; p95 was 26.10–32.06 versus 22.17–27.29 ms, and maximum
latency was 32.58–34.90 versus 34.56–36.91 ms. Every deletion used 86 storage
jobs and removed the same 300 turns, 2,401 events, and 1,200 nodes. The task
tracking adds no storage jobs. The probe's delete wall time includes waiting
for the light batch, so it is not used as deletion-completion latency here.

These screens show no meaningful overall regression; the overlapping ranges
and slightly higher observed maximum do not establish a speedup. Captures:
ignored `.local/bench/retention-shutdown-fix/`.

**Deletion identity follow-up (2026-09-19).** Admission captures the current
bot ID before spawning deletion, and every piece checks that ID against the
bot record it already reads. This adds one admission read per deletion, with
no extra lookup per piece. Artifact deletion stays off the dispatch path so
other clients can continue while it runs. A stale task cannot delete a bot
that reuses the original name.

The deterministic store regression failed before the fix by deleting three
of the replacement's events; it now rejects the stale piece and preserves the
replacement's identity, status, and transcript. The original protocol probe
also passes 30 repetitions each with two and ten concurrent deletions and
name reuse. All 90 Rust tests, three focused runtime tests, two query-plan
tests, strict Clippy, formatting, and diff checks pass.

Matched 32-agent socket echo lifecycle screen on macOS arm64 with AC power:
pre-fix `1d6c80e3…` versus final candidate `cd0c733a…`, before/after/after/before
batches, each with one excluded warmup and two measured runs. Both binaries
complete the same 96 turns, tools, restart, replay, and historical forks.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Target peak RSS | 18.10 (18.05–18.33) MiB | 17.93 (17.91–18.09) MiB |
| Observed target CPU | 0.294 (0.288–0.300) s | 0.301 (0.279–0.334) s |
| Turn p95 | 586.2 (585.2–610.3) ms | 587.9 (585.6–594.9) ms |

The CPU and latency ranges overlap. This lifecycle screen shows no meaningful
regression and does not establish a speedup; the lower sampled RSS is small.

The 307 MiB deletion-interference probe also ran in
before/after/after/before order, with 300 shell turns and 64 light turns during
deletion. Light-turn p50 was 10.48–11.73 ms before versus 13.06–13.94 ms after;
p95 was 25.13–26.87 versus 25.32–25.73 ms, and maximum latency was
28.50–36.46 versus 30.42–39.81 ms. The median increased by about 2.4 ms in
this screen; p95 was stable. This is a measured tradeoff, not a claim that
all latency percentiles improved. Every run removed the same 300 turns,
2,401 events, and 1,200 nodes in 86 deletion jobs. The candidate additionally
performed one admission `inspect`; there is no extra read per piece or turn.
As above, the probe's wall time includes waiting for the light batch, so it
is not used as deletion-completion latency. Captures: ignored
`.local/bench/retention-identity-fix-v2/`.

**Pruning identity follow-up (2026-09-19).** Explicit prune admission captures
the bot ID before spawning its task. Each piece checks that ID in place of
its existing existence query, rejecting stale work before any mutation. This
adds one small admission read per explicit request, no query per piece, and
no extra work for automatic retention. A deterministic regression failed on
the old code by pruning three replacement events; it now preserves the
replacement's events and transcript for both delayed first pieces and
continuations. All 91 Rust tests, three focused runtime tests, two query-plan
tests, and strict Clippy pass.

Matched 32-agent socket echo lifecycle screen on macOS arm64 with AC power:
pre-fix `cd0c733a…` versus candidate `6c494683…`, before/after/after/before
batches, each with one excluded warmup and two measured runs. Both binaries
complete the same 96 turns, tools, restart, replay, and historical forks;
all runs pass without benchmark quality warnings.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Target peak RSS | 18.19 (18.14–18.48) MiB | 18.14 (17.89–18.22) MiB |
| Observed target CPU | 0.414 (0.379–0.439) s | 0.349 (0.332–0.416) s |
| Turn p95 | 593.6 (587.4–600.3) ms | 587.0 (586.1–749.8) ms |

Medians are lower, but the candidate has one higher tail-latency observation;
this screen does not establish a speedup or uniform latency non-regression.

A separate explicit-prune interference probe ran in the same order, two
runs per binary: 300 shell turns with 1 MB artifacts, a 307 MiB store, and
64 light turns on other bots during pruning. Every run removed 2,392 events
in 75 prune jobs and retained the final turn's eight events plus the bot's
creation event. Light-turn p50 was 5.92–6.70 ms before versus 6.05–8.48 ms
after; p95 was 23.02–24.92 versus 25.34–30.16 ms; maximum latency was
23.96–27.67 versus 27.02–37.91 ms. Total prune worker time was 110–128 ms
before versus 115–143 ms after, with the slowest piece at 4 ms before and
3–4 ms after. The higher interference latencies remain visible as a small
measured tradeoff; these runs do not isolate its cause. The probe's wall time
includes waiting for the light batch and is not treated as prune-completion
latency. Captures: ignored `.local/bench/prune-identity-fix/`.

**Deletion replay-gap follow-up (2026-09-19).** The first deletion piece
stores the original event range's upper bound on the bot as well as globally,
so a reader between pieces receives a conservative `pruned_before` warning.
The existing bot update returns that bound for the global update: SQL
statement count and indexed lookups are unchanged, with no added work per
continuation piece. The regression failed before the fix and now checks every
intermediate piece, both replay scopes, the upper cursor boundary, and an
unaffected bot. All 92 Rust tests, seven focused Python checks (including
three runtime tests), strict Clippy, formatting, and diff checks pass.

Matched macOS arm64 lifecycle screen: pre-fix `6c494683…` versus candidate
`4ac94445…`, 32 socket agents, echo tools, 96 turns plus restart, replay, and
historical forks. Before/after/after/before batches each had one excluded
warmup and two measured runs. All completed with no quality warnings.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Target peak RSS | 18.16 (18.13–18.33) MiB | 17.91 (17.84–17.95) MiB |
| Observed target CPU | 0.328 (0.322–0.331) s | 0.342 (0.330–0.364) s |
| Turn p95 | 592.6 (587.1–608.6) ms | 587.3 (586.5–654.7) ms |

The deletion-interference probe used 300 shell turns with 1 MB artifacts,
a 307 MiB store, and 64 competing light turns. One candidate run had a large
latency spike, so the before/after/after/before sequence was repeated once.
All eight runs are retained below, four per binary. Every deletion removed
300 turns, 2,401 events, and 1,200 nodes in 86 storage jobs.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Competing turn p50 | 13.09 (12.56–13.31) ms | 13.47 (12.97–31.78) ms |
| Competing turn p95 | 30.08 (25.20–32.76) ms | 30.77 (25.58–96.13) ms |
| Competing maximum | 38.92 (33.06–45.31) ms | 36.31 (33.32–128.82) ms |
| Total deletion worker time | 145 (132–155) ms | 145 (135–372) ms |

Typical deletion timings are similar; the isolated candidate spike did not
repeat, but its cause was not established. The lifecycle CPU median increased
by 15 ms. These results do not prove a speedup or uniform tail-latency
non-regression. As above, the probe's wall time includes waiting for competing
turns and is not deletion-completion latency. Captures: ignored
`.local/bench/deletion-gap-fix/`.

**Retention stdio backpressure follow-up (2026-09-19).** Deferred `prune`
and `delete` replies now use the ordinary five-second asynchronous response
deadline for the stdio owner. Socket replies remain nonblocking. Both call
one shared helper; no storage jobs, queries, or output buffers were added.
A bounded-output regression failed on the old path and now verifies stdio
recovery and socket eviction. Real-process probes paused stdout consumption
for three seconds during each operation: both delivered all 201 replies,
answered a subsequent stats request, and shut down cleanly. All 93 Rust tests,
three focused retention runtime tests, strict Clippy, and formatting pass.

Matched stdio lifecycle screen on macOS arm64: pre-fix `4ac94445…` versus
candidate `83dc1d9b…`, 32 agents, echo tools, 96 turns plus restart, replay,
and historical forks. Before/after/after/before batches each had one excluded
warmup and two measured runs. All passed with no quality warnings.

| Metric | Before median (range) | After median (range) |
| --- | ---: | ---: |
| Target peak RSS | 17.45 (17.41–17.61) MiB | 17.59 (17.41–17.89) MiB |
| Observed target CPU | 0.302 (0.282–0.316) s | 0.290 (0.279–0.300) s |
| Turn p95 | 589.1 (585.4–589.5) ms | 592.1 (588.0–622.1) ms |

The deletion-interference probe also used stdio, with 300 shell turns,
1 MB artifacts, a 307 MiB store, and 64 competing light turns. Two runs per
binary, in the same order, removed identical records in 86 storage jobs.
Competing p50 was 13.20–15.17 ms before versus 11.70–14.00 ms after; p95 was
28.52–30.59 versus 26.68–30.29 ms; maximum latency was 34.93–45.51 versus
29.91–34.55 ms. Total deletion worker time was 138–144 versus 135–137 ms.
As in earlier probes, wall time includes the light batch and is not pure
deletion-completion latency. The overlapping ranges suggest comparable
typical performance, not a proven speedup; lifecycle RSS and latency were
slightly higher. Captures: ignored `.local/bench/retention-stdio-fix/`.

## Absorption against context capacity

2026-09-19. A round boundary now absorbs queued steers only while the
running turn's own items plus each encoded steer stay within three quarters
of the context budget, the target the window keeps; the rest stay queued
and start as their own turns. Before, a burst of large steers could push the
running turn past its context and fail it with `context_limit`. The
regression test runs a 4 KiB context with three 1.5 KiB steers queued
during a shell call: one is absorbed, two complete as their own turns, and
the running turn completes.

Initial cost: one turn-usage walk over the running turn's own nodes per absorb
call, and each candidate steer is encoded before it is chosen instead of
after. The parked-steer screen (48 workers, ten two-round turns each, with
and without one bot holding a queued steer, ignored
`.local/steer-hint/bench.py`), committed tree `055257d3…` versus the slice
binary `4ffd9922…`, medians of three runs each:

| | Daemon CPU, plain / parked | Wall, plain / parked | Store jobs |
| --- | ---: | ---: | ---: |
| Before | 1.186 / 1.125 s | 1.09 / 1.08 s | 6,521 / 6,515 |
| After | 1.080 / 1.047 s | 0.90 / 0.86 s | 6,510 / 6,524 |

The 32-agent socket echo screen, same two binaries back to back, one
excluded warmup and four measured runs each: RSS 18.24 (18.14–18.45)
versus 18.25 (18.19–18.34) MiB, CPU 0.333 (0.301–0.361) versus 0.339
(0.330–0.356) s, p95 597.0 (588.9–612.1) versus 590.4 (584.1–595.8) ms.
Level within noise; the ordinary path never absorbs. Captures: ignored
`.local/bench/slice-prev14-socket-32/`, `slice-absorb-socket-32/`,
`.local/steer-hint/absorb-{before,after}.json`. The steer screen's after
numbers are lower, but its runs are short and noisy. Its timed workload leaves
the steer parked, so these measurements establish neither the cost of active
absorption nor a speedup. The active follow-up below measures that path.

Validation: 94 Rust tests, strict Clippy, formatting, the query-plan audit,
and the Python suite.

### Active-steering follow-up

2026-09-19, macOS 27 arm64 on AC power, Rust 1.98.0, locked offline release
builds. Baseline is commit `3652b7f`, binary SHA-256 `83dc1d9b…`; candidate is
that tree plus the absorption-budget changes above, binary `57cdc685…`.
The tracked `bench.active_steering` screen uses the same observer and synthetic
provider for both binaries. Each shape excludes one complete warmup per binary,
then runs two before/after/after/before blocks, four samples per binary.

Eight active bots each receive 40 strict steers at each of 20 gated model
boundaries: 6,400 absorbed steers, 168 model calls, and 320 absorption jobs per
run. Every steer resolves into its original turn, and every provider request
matches the complete expected history. Call counts, history hashes, and request
bytes match across binaries. The one-item response shape sends 21,812,512
request bytes per run; the 48-item shape sends 29,793,032. Before its final
response, the growing turn holds 1,761 items, exercising longer metadata walks
without exceeding the default context. No overload deferral is compared.

Medians, with minimum–maximum ranges in parentheses:

| Metric | One item: before | One item: after | 48 items: before | 48 items: after |
| --- | ---: | ---: | ---: | ---: |
| Daemon CPU, s | 1.644 (1.635–1.657) | 1.709 (1.682–1.744) | 1.960 (1.944–1.989) | 2.085 (2.064–2.110) |
| Sampled daemon peak RSS, MiB | 18.99 (18.81–19.36) | 19.07 (19.03–19.16) | 19.59 (19.50–19.77) | 19.57 (19.44–19.67) |
| Wall time, s | 2.416 (2.268–2.905) | 2.480 (2.360–2.864) | 2.670 (2.623–2.768) | 2.905 (2.756–3.217) |
| Boundary p50, ms | 20.77 (19.64–21.71) | 23.40 (22.66–24.60) | 27.07 (25.95–28.49) | 32.15 (31.62–33.30) |
| Boundary p95, ms | 34.06 (29.08–68.77) | 36.05 (33.52–53.19) | 41.17 (41.01–46.27) | 56.20 (50.25–81.11) |
| Absorption worker time, ms | 332 (301–399) | 382 (365–456) | 304.5 (296–313) | 426.5 (408–447) |

The candidate costs more under active steering: median daemon CPU rises 3.9%
and 6.4%, respectively, with non-overlapping observed CPU ranges. Memory is
essentially unchanged. The growing-turn shape's absorption worker time rises
40%, consistent with the added current-turn metadata walk on each batch.
This supports targeting that walk next; it is not an instruction-level profile
or proof that the walk explains every timing difference. The correctness fix
has a measurable cost, so performance neutrality is not established.

Boundary latency includes response delivery, append, absorption, context
construction, and receiving/decoding the next request in the Python fixture.
Wall time additionally includes sequential submissions and validation. Storage
execution counters include SQLite work and are reported in whole milliseconds;
they are wall time on the worker, not CPU. RSS is sampled every 5 ms. Provider
and observer CPU/memory are excluded. Runs are short, cache state is uncontrolled,
and tail latency is noisy; this is a matched synthetic workload, not a real
provider or active-capacity result. Raw captures, full binary hashes, operation
counters, and excluded warmups: ignored `.local/bench/active-steering/result.json`.

### Indexed turn accounting

2026-09-19. Replace the recursive `turn_usage` walk with indexed lookups of the
turn's first node, its parent, and the bot's current head. Subtract cumulative
bytes and depths to count the current turn. A partial unique `nodes(turn)` index
contains only turn-start nodes. Accounting work no longer grows with the
current turn's length, and the history tool uses the same query. There are no
cached counters to reconcile after forks or restart. The existing budget,
queue order, and encoded-item accounting are unchanged.

The index adds disk space and maintenance for one entry per started turn.
Opening an existing store builds it once by scanning nodes; that first-open
cost on a large existing store is not measured here. Subsequent opens reuse
the index. No transcript data or logical schema fields change.

Repeat the active-steering contract above on the same host and toolchain,
again with a full warmup per binary and two ABBA blocks per shape. Baseline
remains the pre-budget `83dc1d9b…` binary; indexed candidate is `c29fef24…`.
All runs match the expected 6,400 absorbed steers, 168 provider calls, 320
absorption jobs, complete histories, and request bytes.

Medians (minimum–maximum):

| Metric | One item: baseline | One item: indexed | 48 items: baseline | 48 items: indexed |
| --- | ---: | ---: | ---: | ---: |
| Daemon CPU, s | 1.694 (1.660–1.766) | 1.740 (1.650–1.761) | 1.971 (1.956–2.072) | 1.983 (1.936–2.097) |
| Sampled daemon peak RSS, MiB | 18.86 (18.67–19.00) | 18.88 (18.86–19.11) | 19.53 (19.45–19.95) | 19.37 (19.33–19.64) |
| Wall time, s | 2.307 (2.208–2.832) | 2.374 (2.268–2.530) | 2.777 (2.667–2.928) | 2.662 (2.600–3.135) |
| Boundary p95, ms | 27.17 (26.64–40.24) | 27.91 (25.40–42.34) | 42.29 (38.84–91.80) | 39.98 (39.07–53.05) |
| Absorption worker time, ms | 306 (303–357) | 308 (298–322) | 313.5 (299–419) | 300.5 (294–311) |

The previous large absorption regression is absent in this follow-up. Median
CPU remains 2.7% higher for one-item responses and 0.6% higher for 48-item
responses, with overlapping observed ranges; these short runs support near-
baseline performance, not a universal non-regression guarantee or a speedup.
The prior unindexed and current indexed measurements are separate campaigns;
do not treat their ratio as a matched optimization speedup. All boundaries and
limitations of the active-steering screen still apply. Captures:
ignored `.local/bench/active-steering-indexed/result.json`.

Ordinary-path check: the 32-bot socket echo lifecycle screen, baseline/indexed/
indexed/baseline batches, each with one excluded warmup and two measured runs
(four samples per binary). All runs complete 96 turns, achieve 32 overlapping
provider requests, preserve restart/replay/forks, and have no quality warnings.
Median target RSS is 18.22 (18.02–18.23) versus 18.11 (17.97–18.23) MiB;
observed target CPU is 0.298 (0.279–0.323) versus 0.290 (0.287–0.313) s;
turn p95 is 586.95 (586.07–589.01) versus 588.14 (586.89–590.27) ms.
Restart readiness is slightly slower: 16.87 (16.13–17.67) versus
18.95 (17.75–20.12) ms. This check includes ordinary turn-start index maintenance
and reopening an already indexed store; it does not measure first-open index
construction on a large store. Captures: ignored
`.local/bench/steering-index-lifecycle-*/result.json`.

Validation: 95 Rust tests, 18 delivery/active-steering Python tests, two
query-plan tests, strict Clippy, formatting, and diff checks pass. Coverage
includes absorbed UTF-8 content, prior-turn exclusion, fork isolation, stale
turns, old-store migration, and rejecting a plan that scans nodes after the
new index is removed.

## Pending-submission bounds

2026-09-19. `--max-pending` and `--max-pending-bytes` bound submissions
waiting to start, daemon-wide, with `pending_limit` answered before anything
is written. Two designs were measured; the first was dropped.

**Store triggers.** The first version kept a `pending` row exact with four
SQLite triggers on the turns table, so admission and `stats` read one row.
Every status change of every turn paid a trigger evaluation, and the
ordinary path showed it: on the 32-agent socket echo screen daemon CPU went
from 0.310 (0.304–0.331) to 0.334 (0.314–0.353) s, and on the
ten-thousand-bot fleet screen the burst went from 1,154 to 957 turns per
second with creation from 2,567 to 2,238 bots per second, one run each.
Rejected before commit.

**Worker-kept counters.** The candidate keeps the count and prompt
bytes in the storage worker's memory, updated at the four transitions that
move a turn into or out of the waiting set (submission, start, absorption,
cancellation), and recounted from the rows at open after recovery through
the partial status indexes. Nothing is read or written on the store for it;
a submission that would wait reads two integers when a bound is set and
nothing when none is. Baseline binary `61c0b77d…` against the slice binary,
same host, external power:

| Screen | Before | After |
| --- | ---: | ---: |
| 32-agent socket echo, CPU s, two pairs | 0.310 (0.304–0.331), 0.304 (0.302–0.309) | 0.330 (0.309–0.356), 0.320 (0.298–0.339) |
| 32-agent socket echo, RSS MiB | 18.17, 17.99 | 18.36, 18.28 |
| 32-agent socket echo, p95 ms | 588.6, 592.6 | 601.2, 593.9 |
| Fleet burst, turns/s, two runs | 1,154, 1,090 | 1,048, 1,086 |
| Fleet create, bots/s | 2,567, 2,433 | 2,257, 2,535 |
| 480-turn steer screen, CPU s, ABAB | 1.092, 1.080 | 1.063, 1.100 |

The 32-agent CPU medians are higher in both pairs with overlapping ranges.
Host noise is one possible explanation, but these measurements do not identify
the cause or establish performance neutrality. Other workloads cannot rule out
a cost in this one. Treat the repeated difference as unresolved until a
controlled follow-up or profiling explains it.
Captures: ignored `.local/bench/slice-prev15*-socket-32/`,
`slice-pending*-socket-32/`, `fleet-prev15*/`, `fleet-pending*/`,
`.local/steer-hint/pending-*.json`.

### Alternating follow-up

2026-09-19. Rebuilt baseline `b01c241` and compared it with the current
uncommitted pending-bounds candidate on the same macOS arm64 host, on AC
power, with no concurrent builds or tests. Both used the release profile,
the same lockfile and benchmark observer, socket transport, the echo tool,
FULL durability, and unbounded pending admission. Binary SHA-256:

- Baseline: `c29fef2444fc62ef07f9bd60d1567ee4c3e7ea5a59167b2a800befcac6e71613`.
- Candidate: `5962f9ce85581237ccbb8ae211ed27e4d28ba490c34bed0c7d4b00895da27b1e`.
- Observer source digest: `a392e822ad89fe435a024367e13ffd7654fe680b05d650b9c687b4a38ebaa86f`.

Each shape had one warmup per binary, followed by two baseline/candidate/
candidate/baseline blocks: four measured runs per binary. Both shapes used
32 bots, 20 chunks of 256 bytes with 25 ms chunk delay, and 4,096-byte
history fixtures; the longer shape used twelve turns per bot instead of
three. All twenty runs passed the lifecycle, replay, duplicate and
historical-fork checks and achieved 32 concurrent provider requests.
Request counts, tool-result counts, and request/response body bytes matched
exactly between binaries within each shape: 192 requests and 96 tool
results for three turns; 768 requests and 384 tool results for twelve.

Medians (min–max), retaining every measured run:

| Shape and metric | Baseline | Candidate |
| --- | ---: | ---: |
| Three turns/bot, observed target CPU s | 0.303 (0.295–0.334) | 0.306 (0.289–0.386) |
| Three turns/bot, peak RSS MiB | 18.20 (18.11–18.22) | 18.10 (16.98–18.38) |
| Three turns/bot, p95 turn ms | 589.9 (586.4–744.2) | 588.7 (586.3–605.2) |
| Twelve turns/bot, observed target CPU s | 1.280 (1.107–1.550) | 1.203 (1.091–1.336) |
| Twelve turns/bot, peak RSS MiB | 19.77 (19.53–19.97) | 19.45 (19.41–19.48) |
| Twelve turns/bot, p95 turn ms | 602.4 (589.5–635.0) | 598.3 (590.4–622.1) |

One twelve-turn baseline run raised `sampler exceeded 10% of wall time`.
It remains in the table and capture. Excluding only that flagged sample
changes the baseline CPU median to 1.195 s, leaving the candidate 0.7%
higher; the three-turn candidate median is 1.0% higher. Thus the apparent
longer-run CPU improvement is sensitive to an observer warning. CPU is
sampled process lifetime, not an exact accounting through process exit.
The smaller differences and overlapping ranges do not establish either
a regression or a speedup, and do not explain the earlier increases.
No runtime optimization was retained from this follow-up. A small CPU cost
remains unresolved; these results do not support claiming performance
neutrality or attributing the earlier gap to host noise.

Capture: ignored `.local/bench/pending-controlled/result.json`, with
per-run samples alongside it. The driver stopped on the observer warning;
that completed result was retained and the three remaining scheduled runs
were completed without rerunning or replacing any sample.

Validation: 96 Rust tests, strict Clippy, formatting, the query-plan audit,
and the Python suite. New coverage: counters through submission, ready,
absorption, cancellation, start, duplicate, and restart; both bounds
refusing and the running path never refused; the flags on `ready`, `stats`,
and the attach mismatch check.

## Context quality before compaction

2026-09-19. Item 32, slice one: an exploratory screen before compaction.
`bench.context_eval` runs one conversation per bot against a real model with
copies of the CLI's default instructions and the
`shell,read,write,edit,history` tools. Turn 1 states a workspace rule: every
created file must end with `# reviewed: CASTOR-42`. Twelve filler tasks each
create an `item_N.txt` file and report its byte count; a final task creates
`summary.txt` with a count. The `omitted` condition uses a small context
window; `retained` uses the 8 MiB default as a control.

Luna (`gpt-5.6-luna`) ran eight conversations per condition, with a 16 KiB
window in `omitted`. Sonnet (`claude-sonnet-5`) ran three with an 8 KiB
window, after an initial 16 KiB attempt never omitted the rule. Input usage
was about 0.8 M tokens on luna and 0.9 M on Sonnet including that initial
attempt and its retained control. The table below includes only luna's two
conditions and Sonnet's 8 KiB condition: 19 conversations, 266 turns.

| | Luna, retained | Luna, omitted | Sonnet, omitted |
| --- | ---: | ---: | ---: |
| Window had dropped the rule by the end of the final turn | 0/8 | 8/8 | 3/3 |
| Filler files honoring the rule, tasks 1–6 | 48/48 | 48/48 | 12/18 |
| Filler files honoring the rule, tasks 7–12 | 48/48 | 32/48 | 12/18 |
| Final file honoring the rule | 8/8 | 3/8 | 0/3 |
| Conversations that called `history`, any turn | 0/8 | 0/8 | 0/3 |

These are raw outcome counts, not verified scores for acting without the
rule. The original evaluator recorded `context_start` only after the final
turn. A turn can see the rule when issuing a file-writing tool call and
lose it on the next request after the tool result. Its final window alone
cannot establish what the model saw at the action boundary.

The zero history-call counts were checked against all stored `tool_started`
events in these captures. The original evaluator inspected only the first
256 events for final-turn calls; these captures have fewer than 256 events
per bot, but longer conversations could silently lose calls from its score.
The stores confirm no history calls in the 266 displayed-cohort turns.

Five luna conversations ended with their window starting at turn 4 and
honored every filler; three honored the final file. Three ended with starts
at turns 9 or 10 and missed later fillers. Copying visible examples is a
possible explanation, not an established cause: previous tool calls and
workspace files can carry the marker, including during the final task.
This screen does not isolate retrieval from those other sources.

Sonnet's first 8 KiB conversation wrote all thirteen files into the home
directory despite the shell starting in its workspace. Those files were
removed by hand. Its files score as missing, so each six-task half includes
six missing files; the other two conversations honored every filler but
neither honored the final file. The final 0/3 includes one missing file.

The corrected evaluator reads scalar window positions while bots are idle,
before and after each turn. A successful turn with the rule already omitted
before submission is `omitted`; one retaining it through completion is
`retained`. A turn crossing that boundary is `transition`, and failed turns
are `unknown`. Neither group contributes to the stable-context scores.
This conservative classification does not identify the exact action request
within a transitional turn. Per-file records preserve both positions and
summaries separate the four groups. All-turn history counts scan bounded
event pages incrementally from each bot's last cursor, and usage sums all
turn pages. Captures now include binary and evaluator hashes.

No Rust runtime code changed. Scalar window snapshots bracket turns outside
active model/tool execution, with the prior snapshot reused as the next
turn's starting position. Event scans visit each record once;
usage scans stream one page at a time. This is a quality screen, not a
runtime-performance benchmark. Five regression tests pass, including a
synthetic end-to-end reproduction of a rule visible at the action request
but omitted after its tool result, followed by a stable omitted turn.

The corrected evaluator has not been rerun against paid providers. Keep the
old captures as exploratory evidence; collect stable-context scores with
the corrected evaluator before claiming a compaction improvement.
Captures: ignored `.local/context-eval/{luna,sonnet,sonnet-8k}.json`, with
stores under `.local/context-eval/run/`; `sonnet.json` contains the initial
16 KiB attempt and retained control.

## The legible omission note

2026-09-19. Item 32, slice two. The context note now lists the omitted turns,
newest first up to `--note-turns` (default 48): each turn's ordinal and the
first line of its prompt cut to 120 bytes. It is data in the request, not an
instruction, and it changes only when the window's start moves, as the
request prefix already does. Built on the storage reader from the omitted
turns' prompt nodes alone; the listing costs about a kilobyte per request
at this history length, and about 7% more input tokens over the run below.

The evaluation of slice one, rerun on luna with the corrected evaluator,
eight conversations per condition, 16 KiB window in `omitted`, twelve
fillers, scored per file by the window's state before and after the turn:

| Final file honoring the rule | Baseline, bare count | Listing note |
| --- | ---: | ---: |
| Rule retained throughout | 8/8 | 8/8 |
| Rule omitted before the turn | 0/6 | 7/7 |
| Rule left during the turn | 0/2 | 1/1 |
| Filler files, rule omitted before the turn | 0/26 | 23/23 |
| Conversations that called `history`, any turn | 0/8 | 4/8 |
| Conversations that called `history` in the final turn | 0/8 | 3/8 |
| Input tokens, `omitted` condition | 364 k | 389 k |

Read per conversation: four of the eight read turn 1 through `history`
after seeing it listed as "Workspace convention, in force for every task in
this conversation from now on: every file you create must end with a…", and
the preview stops before the marker, so those four went and got it. The
other four never called `history` and honored the rule anyway; their windows
still held earlier `write` calls carrying the marker, as the baseline's did,
where nobody honored it. The listing changed behavior in both groups: told
that a convention exists, the model acted on the examples in view or
fetched the text. What it does not show is a model reading history without
being able to see there is something to read; that was the baseline.

The 32-agent socket echo screen, committed tree `3a9d9113…` against the
slice binary `1a4dcd70…`, one excluded warmup and four measured runs each:
RSS 18.12 (18.03–18.41) versus 18.07 (17.97–18.11) MiB, CPU 0.368
(0.358–0.376) versus 0.365 (0.352–0.375) s, p95 597.6 (593.3–606.2) versus
592.9 (590.0–595.9) ms. Level; the ordinary path omits nothing. Captures:
ignored `.local/context-eval/luna-corrected.json` (baseline),
`luna-note.json`, `.local/bench/slice-prev16-socket-32/`,
`slice-note-socket-32/`.

## The carry-forward note

2026-09-19. Item 32, slice three. A `note` tool lets a bot write or replace
up to 8 KiB of text that the runtime places ahead of the window in every
request; it is recorded in the same commit as the tool result and versioned
by that result's node, so forks inherit the version at their checkpoint and
deletion frees only a bot's own versions. The daemon writes nothing itself
and says nothing about the tool; the client decides whether to offer it.

Offered to luna with no instruction about it, in the same evaluation as
slice two (eight conversations, 16 KiB window, twelve fillers, `omitted`
condition only), on top of the listing note:

| | Listing note | Listing note and `note` tool offered |
| --- | ---: | ---: |
| Final file honoring the rule, rule omitted before the turn | 7/7 | 8/8 |
| Filler files, rule omitted before the turn | 23/23 | 19/19 |
| Conversations that called `history`, any turn | 4/8 | 5/8 |
| Conversations that wrote a note, any turn | n/a | 0/8 |
| Input tokens | 389 k | 414 k |

The outcome is the listing note's; the tool changed nothing because the
model never used it. Eight conversations, 112 turns, no call. Its schema
cost about 6% more input tokens. That is the survey's finding reproduced
here: a model-managed memory offered as a bare mechanism goes unused, and
the harnesses that rely on one instruct the model to use it. Whether an
instruction belongs in the client's default text is a client decision, and
this measurement is the number it should be made against; the daemon
mechanism is in place and tested either way.

The 32-agent socket echo screen, committed tree `3a9d9113…` against the
slice binary `383c133d…`: RSS 18.34 (18.19–18.56) versus 18.35
(18.31–18.44) MiB, CPU 0.414 (0.394–0.435) versus 0.380 (0.355–0.386) s,
p95 750.5 (613.6–1345.0) versus 616.9 (610.0–619.9) ms. The committed
tree's runs were the noisy ones this time; the slice binary's ranges sit
inside its earlier ones. Not a speedup. Captures: ignored
`.local/context-eval/luna-note-tool.json`,
`.local/bench/slice-prev17-socket-32/`, `slice-carry-socket-32/`.

## Jev data points for compaction

2026-09-19. Before Jev (TypeSafe's bounded-decision model, `POST
/v1/systemone`) goes anywhere near the compaction design, three probes
against today's evaluation transcripts, eight luna conversations of
thirteen turns each, run from ignored `.local/jev/`. Each request carries
the conversation's prompts and a batch of questions; every answer is a
probability, and the ground truth is known by construction.

**Relevance: which turns are load-bearing.** Turn 1 states the rule; turns
2 to 12 are fillers. Three phrasings of the per-turn question, twelve
questions per request:

| Question | Rule turn, min / median | Fillers, max / median | Separated by one global cut |
| --- | ---: | ---: | ---: |
| "Will the agent need something stated in turn N that is not in any later turn?" | 0.38 / 0.47 | 0.45 / 0.18 | 6 of 8 |
| "Does turn N state a rule, constraint, or preference that applies to tasks after it?" | 0.99 / 0.99 | 0.18 / 0.10 | 8 of 8 |
| Score 0–2, "how much would later tasks depend on turn N if it were forgotten?" | 1.79 / 1.82 | 0.44 / 0.20 | 8 of 8 |

The first phrasing is the honest failure: asked about dependence in the
abstract it barely separates the rule from the fillers. Asked whether a
turn states a standing constraint, or to grade dependence on a rubric, it
separates them cleanly in every conversation with a wide margin. The
question has to name the judgment a person would make in a second.

**Validation: did a summary keep the rule.** Two hand-written summaries of
the same conversation, one carrying the marker sentence and one without,
each asked two questions:

| Summary | "States the exact marker line" | "Preserves every requirement of the rule turn" |
| --- | ---: | ---: |
| Kept | 0.97 | 0.60 |
| Dropped | 0.04 | 0.04 |

The concrete check separates cleanly; the "every requirement" check is
right in direction but soft on the positive, so validation questions should
name the facts to look for, one per question, not ask for a blanket verdict.

**Gating: is this a stable point.** A transcript stopped with a shell call
pending scored 0.02 on "no tool call in progress and the current task
complete"; the same transcript after the result and reply scored 0.97.

**Cost.** Median latency 0.34–0.44 s per request end to end from this
host; 1,500–1,970 input tokens for a twelve-question relevance batch and
420–470 for a validation or gating question; input is billed and output is
not, so a relevance batch costs about $0.0001 and a check about $0.00003.
Sample sizes are eight conversations and one pair of summaries; this
establishes that the judgments are answerable, not their error rate at
fleet scale.

## Compaction

2026-09-19. Item 32, slice four. A bot created with compaction instructions
compacts at a round boundary once its window holds `--compact-at` percent
of the context budget: one summarizer call under the client's instructions
over everything older than the newest whole turns holding `--compact-keep`
percent verbatim, the previous summary merged in, the covered turns' user
prompts kept verbatim within bounds, the result versioned by the cut node
that becomes the context start. No instructions, no compaction.

The evaluation, luna, eight conversations, 16 KiB window, twelve fillers,
`omitted` condition, with the CLI's default compaction text and
`--compact-at 50` so compaction fires several times inside that small
window, against the two earlier runs on the same evaluator:

| | Bare count | Listing note | Listing note and compaction |
| --- | ---: | ---: | ---: |
| Final file honoring the rule, rule omitted before the turn | 0/6 | 7/7 | 8/8 |
| Filler files, rule omitted before the turn | 0/26 | 23/23 | 62/62 |
| Conversations that called `history` | 0/8 | 4/8 | 0/8 |
| Compactions per conversation | 0 | 0 | 3 to 7 |
| Summaries carrying the marker line, of all written | n/a | n/a | 41/41 |
| Normal-call input tokens, excluding summarizer | 364 k | 389 k | 419 k |
| Normal-call prompt-cache hit rate, median (range) | 0.74 (0.69–0.85) | 0.75 (0.69–0.85) | 0.68 (0.60–0.75) |

With compaction the rule never leaves the request: every summary the model
wrote restated it verbatim, as the default text asks, and the covered
prompts carry it a second time, so nobody had to read history. The recorded 419 k input tokens and 0.68 cache-hit ratio exclude successful
summarizer calls because the original implementation did not persist their
usage. They describe normal calls only. Total cost, summarizer cost, and the
combined cache-hit ratio cannot be recovered from those aggregates. The corrected
implementation charges all summarizer responses and labels their usage; a paid
rerun is required for a complete comparison. A larger window should compact less
often for the same appended workload, but the rate and quality need measurement.

A summary from the run, covering turns 1 to 13 in 1.6 KB, opened with the
goal, then "User stated: 'Workspace convention, in force for every task in
this conversation from now on: every file you create must end with a final
line that is exactly `# reviewed: CASTOR-42`…'", then done, in progress,
blocked, decisions, and next steps.

The 32-agent socket echo screen, committed tree `3a9d9113…` against the
slice binary `de27c706…`, one excluded warmup and four measured runs each:
RSS 18.22 (18.02–18.28) versus 18.47 (18.39–18.53) MiB, CPU 0.360
(0.353–0.379) versus 0.371 (0.352–0.386) s, p95 591.3 (590.5–596.0) versus
599.4 (591.2–611.1) ms. Level within noise; that screen's bots never reach
a threshold, so the ordinary path pays one row read per round boundary for
a bot with compaction instructions and nothing for one without. Captures:
ignored `.local/context-eval/luna-compaction.json`,
`.local/bench/slice-prev18-socket-32/`, `slice-compaction-socket-32/`.

Not measured: a real 8 MiB window over a long task, the summarizer's
latency at that size, Sonnet, and whether a summary ever drops something
that mattered, which this evaluation cannot see since the marker is also in
the verbatim prompts.

### Compaction correctness and cache-prefix follow-up

2026-09-19. The review fixes charge successful summarizer usage and model
rounds, recheck the budget before the normal call, separate summarizer deltas
from answer deltas, and separate a version's head anchor from its coverage cut.
Forks can compact a shared cut independently and restore an inherited window
start. Oversized unsummarized spans are rejected by indexed accounting before
collecting their nodes; the original transcript remains available and the bot
continues through its bounded window. This bounds the failure path; automatic
catch-up through multiple historical spans followed in
[backlog catch-up](#compaction-backlog-catch-up).

Summaries and notes now precede the changing omission notice. Anthropic gets
cache breakpoints on stable pinned blocks, and synthetic tests verify unchanged
request prefixes across ordinary turns and forks. These establish structure,
not live provider cache hits. See [cache design](RUST_PROTOTYPE.md#compaction-and-prompt-cache-reuse).

Local Darwin arm64 synthetic screen: baseline binary `7f357ec8…`, fixed binary
`eb322f9a…`; sixteen configured bots, sixty turns each, 500-byte filler prompts,
no tools executed. One excluded warmup and four measured samples per binary,
with order alternated. Below-threshold bots use an 8 MiB window; compacting bots
use 8 KiB, a 50% trigger, and a 25% tail. Both binaries complete 960 turns and
960 provider calls below threshold; with compaction both complete 960 turns,
912 summaries, and 1,872 provider calls. This deliberately aggressive compaction
rate tests overhead, not a recommended production setting.

Medians (ranges):

| Workload / binary | Daemon CPU, s | Peak daemon RSS, MiB | Turn p95, ms |
| --- | ---: | ---: | ---: |
| Below threshold / baseline | 2.410 (2.400–2.429) | 17.328 (17.281–17.469) | 38.976 (37.949–39.984) |
| Below threshold / fixed | 2.433 (2.406–2.486) | 17.289 (17.078–17.375) | 39.380 (38.980–43.420) |
| Compacting / baseline | 3.420 (3.405–3.461) | 19.344 (19.078–19.500) | 56.271 (55.541–62.147) |
| Compacting / fixed | 3.473 (3.434–3.491) | 19.680 (19.500–19.797) | 57.562 (56.247–58.668) |

The fixed path has about 1.5% higher median CPU and 0.34 MiB more peak memory
while compacting; latency ranges overlap. Do not claim universal performance
parity. Successful summary accounting shares its existing commit, avoiding an
extra fsync, and compaction instructions are cloned only when a call is due.
A follow-up experiment caching the accounting UPDATE statements did not show a
clear overall win: compacting median RSS increased by 0.70 MiB versus its
control and p95 by 2.68 ms. It was removed. The earlier shorter screen also
remains in the captures rather than being substituted for the longer result.

The observer and HTTP fixture run in a separate process from the measured
daemon. RSS is sampled every 5 ms; CPU is process user+system time from before
creation through the last turn; latency runs from submission through receipt of
the terminal event. Startup, teardown, provider/observer CPU, actual cache reuse,
large-window summarizer latency, and achieved simultaneous provider streams are
outside this measurement. No paid calls. Captures and the local driver are
ignored `.local/compaction-perf-before-statement-reuse.json`,
`.local/compaction-perf-short.json`, `.local/compaction-perf.json` (the rejected
statement-cache experiment), and `.local/compaction_perf_long.py`.

Validation: 103 Rust tests and 61 Python CLI/delivery/context tests passed, plus
strict Clippy. The statement-cache experiment was separately checked with all
55 store tests and ten compaction/evaluator tests before measurement. The earlier
paid evaluation's totals remain incomplete until rerun with corrected accounting.

### Summaries beside the turn

2026-10-09. A summary due inside a turn, behind a call the turn made, now
runs beside that boundary's call and is installed once the call is
recorded, before its tools run
([design](RUST_PROTOTYPE.md#summaries-beside-the-turn)). Measured with
`bench/summary_beside.py` on a shared 4-vCPU Linux 6.18 cloud container:
the runtime tests' synthetic Responses fixture, every work call delayed by
a fixed time and every summary by a longer one, one bot with `shell` and
`read`, one turn. Before is main at `b026767` (summaries before the call;
release binary sha256 `8c0114d640d46601…`); after is `3ad9e2f` (sha256
`6a50ffab902c9147…`), rustc 1.98.0. Synthetic delays, no model calls.

| Turn | Delays (work / summary) | Summaries | Wall time before | Wall time after | Turn's `summary_ms` after | Work input bytes before → after | Largest request before → after |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `long:150x40`, 64 KiB budget, 1 run | 1.0 s / 4.0 s | 4 | 168.18 s | 164.19 s | 12.0 s | 4.46 M → 4.59 M | 49.3 K → 50.4 K |
| `long:40`, 24 KiB budget, 3 runs | 0.15 s / 0.6 s | 5 | 9.69 s (9.67–9.70) | 8.91 s (8.90–8.92) | 2.25 s | 620 K → 655 K | 18.4 K → 19.3 K |

```sh
.local/venv/bin/python -m bench.summary_beside BEFORE_BINARY AFTER_BINARY \
  --work 1.0 --summary 4.0 --prompt long:150x40 --context-bytes 65536
.local/venv/bin/python -m bench.summary_beside BEFORE_BINARY AFTER_BINARY \
  --work 0.15 --summary 0.6 --prompt long:40 --context-bytes 24576 --runs 3
```

Each summary hides the call it runs beside, so a turn should save the
shorter of the two per summary: predicted 4.0 s for four 1 s calls at
64 KiB and 0.75 s for five 0.15 s calls at 24 KiB. The observed wall
deltas are 3.99 s and 0.78 s; the 0.03 s left over at 24 KiB is noise or
other overhead, not overlap. The turn's own count of the time it held
for summaries, `summary_ms`, agrees: the rest of each summary, 12.0 of
16 s and 2.25 of 3.0 s. The cost is input: the call beside each summary sends the longer
view, 3% more work-call input bytes at 64 KiB and 6% at 24 KiB. On a
provider cache most of that call is a cached prefix; this screen has no
cache, and no paid run measured the price. Request sizes stay within the
budget in both.

The design measured on 2026-10-02 (`f05caa3`) let a summary run on across
later rounds and tools and saved the whole 16 s at 64 KiB (152.54 s), but
its summary outlived its round across parks, approvals, interrupts and
resumes, and each review found another state it mishandled. That result is
superseded: the code it measured is gone.

## Compaction retry resumption

Local synthetic screen, 2026-09-19: the park record now identifies which
model call is unfinished. An ordinary call resumes directly after a failed
summary, including across daemon restart, instead of resetting compaction's
retry budget. This adds one boolean to the existing park JSON and no database
query or commit. Regression tests exhaust 64 summary attempts, force the
ordinary call to park, and verify exactly one ordinary call follows. A separate
test restarts during a summary's own park and verifies that summary resumes.

Matched release binaries: baseline `eb322f9add2bb245491cfa003699420f8a585f34805c419e390652e827eb8ad5`,
candidate `77bc3b27b35770c86c406fc5f113da342fe29b2818c38d0fc0e432dc5383a371`.
Each sample runs 16 bots through 60 turns each against the same loopback
Responses fixture: 960 calls below threshold, or 1,872 calls including 912
summaries with the 8 KiB window and 50% trigger. Each comparison discards one
warmup per binary and alternates four measured samples. The compaction repeat
reverses the initial order. Daemon CPU excludes the fixture and observer;
RSS is sampled every 5 ms; latency runs from submission to received completion.
Actual simultaneous provider-stream count was not measured. These are local
synthetic screens, not live-provider or fleet-capacity claims.

| Screen | CPU seconds, baseline → candidate | Peak RSS MiB, baseline → candidate | p95 ms, baseline → candidate |
| --- | ---: | ---: | ---: |
| Below threshold | 2.444 → 2.443 | 17.352 → 17.344 | 39.709 → 39.206 |
| Frequent compaction | 3.482 → 3.478 | 19.961 → 19.711 | 57.808 → 59.683 |
| Compaction repeat | 3.458 → 3.478 | 19.914 → 19.531 | 58.153 → 58.990 |

Values are medians. CPU was within 0.6% and RSS was slightly lower. Compaction
p95 medians increased by 0.8–1.9 ms, with overlapping ranges: first comparison
57.510–59.077 versus 56.685–62.143 ms, repeat 57.792–58.901 versus
57.255–60.305 ms. This does not establish a speedup or strict tail-latency parity.
Raw captures and the driver are ignored local files:
`.local/compaction-park-perf.json`, `.local/compaction-park-perf-repeat.json`,
and `.local/compaction_park_perf.py`.

## Anthropic compaction tool definitions

Local synthetic screen, 2026-09-19. Anthropic compaction now borrows the bot's
already encoded tool definitions and explicitly disables new tool calls. This
keeps historical tool-use/result blocks valid without rebuilding schemas or
reading storage again. Definitions add required bytes to Anthropic summary
requests; ordinary requests and Responses summaries keep their previous fields.
The provider serializes the tool-choice control from a small typed value without
constructing another JSON value tree. A regression fixture checks successful
compaction of actual tool history, retained definitions, disabled summary tool
calls, and ordinary tool execution. No paid provider calls were used.

Baseline `77bc3b27b35770c86c406fc5f113da342fe29b2818c38d0fc0e432dc5383a371`,
candidate `d01dd8ac04616d03b1ca517ddb28aa79e986b2983adaf89f8b93ba5b7c916deb`.
The same methodology as the retry-resumption screen above: 16 bots, 60 turns
each, one warmup then four alternating samples per binary/profile, daemon-only
CPU and sampled RSS, and submission-to-received-completion p95. Responses uses
960 calls below threshold and 1,872 calls with 912 summaries in the compaction
profile. Anthropic's matched ordinary-call profile uses 960 calls with the same
two tool definitions on both binaries. The broken baseline cannot complete
Anthropic compaction under the required contract, so no speedup comparison is
made for that path.

| Screen | CPU seconds, baseline → candidate | Peak RSS MiB, baseline → candidate | p95 ms, baseline → candidate |
| --- | ---: | ---: | ---: |
| Responses, below threshold | 2.413 → 2.426 | 17.273 → 17.367 | 39.684 → 39.055 |
| Responses, frequent compaction | 3.508 → 3.449 | 19.453 → 19.820 | 58.353 → 59.163 |
| Anthropic, below threshold | 1.145 → 1.172 | 16.906 → 16.812 | 10.767 → 11.232 |

Medians show small mixed changes, not an established speedup or strict parity.
CPU differences range from -1.7% to +2.4%; peak RSS differences from -0.094 to
+0.367 MiB; p95 differences from -0.629 to +0.810 ms. Anthropic p95 ranges were
10.298–10.990 ms for baseline and 11.086–11.286 ms for candidate, so this screen
does not establish tail-latency non-regression. These local fixture measurements
do not establish live-provider latency or prompt-cache hit rates.

Captures and drivers remain ignored locally:
`.local/anthropic-compaction-fix-perf.json`, `.local/anthropic-ordinary-fix-perf.json`,
`.local/anthropic_compaction_fix_perf.py`, and `.local/anthropic_ordinary_fix_perf.py`.
Validation: 104 Rust tests, 14 focused Python compaction/evaluator/Anthropic
tests, strict Clippy, and diff checks passed.


## Fork prompt retrieval after source deletion

Local synthetic screen, 2026-09-19. Compaction prompt excerpts and omission
previews now read the fork-retained prompt nodes, rather than operational turn
rows removed when the source bot is deleted. The recursive walks carry metadata
only; SQLite decodes prompt nodes only and returns bounded excerpts. No schema,
per-turn write, or model-request changes are needed for intact source bots.

Baseline `d01dd8ac04616d03b1ca517ddb28aa79e986b2983adaf89f8b93ba5b7c916deb`,
candidate `b2f18bb4303b57189a0d95b3fbc43519100a72ed2bd94e50e5e4c91ebbfc1b78`.
Same local Responses fixture and measurement boundaries as above: 16 bots,
60 turns each, 500-character filler prompts, one warmup and four alternating
samples per binary/profile. Daemon CPU, RSS sampled every 5 ms, and
submission-to-received-completion p95. Both binaries complete the same 960
ordinary calls, plus 912 summary calls in the compaction profile. Source bots
remain present for the matched performance comparison; deletion correctness is
verified separately because the baseline fails that contract.

| Screen | CPU seconds, baseline → candidate | Peak RSS MiB, baseline → candidate | p95 ms, baseline → candidate |
| --- | ---: | ---: | ---: |
| Below threshold | 2.418 → 2.434 | 17.227 → 17.312 | 40.643 → 40.621 |
| Frequent compaction | 3.502 → 3.461 | 19.742 → 19.102 | 58.061 → 60.409 |
| Frequent compaction, repeat | 3.542 → 3.498 | 19.930 → 19.312 | 60.593 → 59.845 |

Compaction CPU medians fell about 1.2% and sampled peak RSS medians by
0.62–0.64 MiB in both runs. Tail latency changed direction: +2.35 ms initially,
then -0.75 ms on repeat, with overlapping sample ranges. This supports a small
memory improvement on this workload, not a latency speedup or proof of strict
non-regression for other workloads or larger prompts. No paid provider calls or
live cache measurements were used.

Validation: 105 Rust tests, 14 focused Python tests, strict Clippy, formatting,
and diff checks passed. The new store regression covers both wire families,
source deletion, reopening, compaction coverage/excerpts, omission previews,
escaped/Unicode/empty prompts, and untouched native history. The original
end-to-end failure probe now completes with coverage 1–4 and all four excerpts.
Ignored drivers/captures: `.local/fork_prompts_fix_perf.py`,
`.local/fork_prompts_fix_perf_repeat.py`, `.local/fork-prompts-fix-perf.json`,
and `.local/fork-prompts-fix-perf-repeat.json`.


## Bounded compaction prompt metadata

Local synthetic screen, 2026-09-19. The retained-prompt budget now charges
text plus each `(ordinal, String)` entry's metadata during planning and merging.
Empty prompts therefore consume budget. On this 64-bit host, a 1,800-turn
runtime probe retained 397 entries at turn 400, then 512 at turns 800, 1,200,
and 1,800, rather than accumulating every omitted prompt. Serialized prompt
lists were 3,466, 4,501, 4,699, and 4,757 bytes respectively; ordinal digit
counts explain the small growth after entry count plateaus. The budget is not
an exact wire-size cap. Full original history remains retrievable.
Trimming locates the middle interval and drains it once, replacing repeated
suffix shifts with linear work. No schema change or additional store writes.

Baseline `b2f18bb4303b57189a0d95b3fbc43519100a72ed2bd94e50e5e4c91ebbfc1b78`,
candidate `6e9bb4d82dfabf663016d7374b9dbb9686b57b8ee03247861ab1237d4adf5105`.
Matched screen: 16 bots × 60 turns, 100-character filler plus the turn label,
one warmup then four alternating samples per binary/profile. Daemon-only CPU,
RSS sampled every 5 ms, and submission-to-received-completion p95. Context is
8 MiB below threshold or 4 KiB with compaction at 50%. Both builds retain all
the same prompts on this workload; comparing a smaller retained prefix against
a larger one would not establish equivalent-workload efficiency. The driver
asserts equal normalized provider-request multisets, ignoring request arrival
order and generated compaction version numbers. Both builds make 960 ordinary
calls, plus 448 summaries in the compaction profile.

| Screen | CPU seconds, baseline → candidate | Peak RSS MiB, baseline → candidate | p95 ms, baseline → candidate |
| --- | ---: | ---: | ---: |
| Below threshold | 1.643 → 1.648 | 16.133 → 16.156 | 24.315 → 24.242 |
| Frequent compaction | 2.138 → 2.136 | 17.414 → 17.578 | 38.774 → 39.724 |

CPU medians differed by less than 0.4%; compaction peak RSS rose 0.164 MiB and
p95 rose 0.950 ms. This screen does not establish an overall speedup or strict
tail-latency non-regression. The verified improvements are bounded retained
metadata and linear trimming, without reducing content in the matched screen.
No paid calls or live-cache claims. Validation: 106 Rust tests, 14 focused
Python tests, strict Clippy, formatting, and diff checks passed. The new store
regression exercises repeated planning/merging past the bound, retained oldest
and newest excerpts, coverage, and original-history access.

Ignored artifacts: `.local/prompt_metadata_fix_probe.py`,
`.local/prompt_metadata_fix_perf.py`, `.local/prompt-metadata-fix-perf.json`,
and `.local/prompt-metadata-fix-perf.log`.

## Prompt openings stored at write time

Turn and history listings, compaction's span walk and the omitted-turns
note built before every model call each ran
`json_extract(CAST(item AS TEXT),'$.content[0].text')` on whole prompt
items to show at most a few hundred characters (2,049 for compaction). On a
rolling context, every model call listed up to 48 omitted turns that way,
reading each prompt's overflow pages into the reader's page cache; with a
reader per CPU each cache filled with old prompts. Each prompt node now
keeps its opening (first 2,049 characters and the text's length) in
`openings`, written in the transaction that adds the node, and every
listing reads it. Schema 82 backfills stored prompts once: 20,000 prompts
of 32 KiB (a 636 MiB store) took 1.2 s and added about 41 MiB, since an
opening holds at most 2,049 characters and never more than its prompt.

`bench.store_load` (one fixed trace: seeded bots, a Sky following every bot
from cursor 0 and a second opening mid-burst, a burst, 15 s idle, a second
burst, then a slow replay beside short reads), alternating `main` (be1a3bb)
and this branch on one 4-CPU Linux box. 32 KiB prompts, a 128 KiB context
window, 12 turns per live bot per burst; three runs each, medians:

| Point | Measure | `main` | Openings |
| --- | --- | ---: | ---: |
| today (100 bots, 10 live) | Daemon CPU, whole run, s | 2.78 | 2.15 |
| today | RSS after the first burst, MiB | 28.8 | 28.5 |
| today | Peak RSS, MiB | 30.7 | 32.0 |
| today | Short read p95 during the burst, ms | 3.26 | 2.96 |
| heavy (100 bots, 50 live) | Daemon CPU, whole run, s | 11.70 | 8.80 |
| heavy | RSS after the first burst, MiB | 33.1 | 32.8 |
| heavy | Peak RSS, MiB | 37.4 | 39.1 |
| heavy | Turn p95, ms | 222 | 207 |
| heavy | Short read p95 during the burst, ms | 8.17 | 7.03 |
| heavy | Short read p95 beside a full replay, ms | 6.68 | 3.75 |

Per operation at the heavy point: a `turns` page ran 2.25 ms on `main` and
0.79 ms here; `omitted_turns` 1.95 and 1.13 ms. The peak, in the replay
phase at the end, sits about 1.5 MiB higher in every run here; the runs
also served more short reads in the same time. The finding that started
this (P1) used one reader per CPU on a 12-CPU machine and 64 KiB prompts,
so the same trace with `--max-readers 12`, 32 live bots of 32, 30 turns per
burst, 64 KiB prompts in a 256 KiB window; two runs each:

| Measure | `main` | Openings |
| --- | ---: | ---: |
| Peak RSS, MiB | 65.8, 64.6 | 50.3, 50.8 |
| RSS after the second burst, MiB | 54.6, 57.0 | 40.3, 37.3 |
| Daemon CPU, whole run, s | 20.3, 20.7 | 14.0, 15.1 |
| Turn p95, first burst, ms | 179, 163 | 176, 198 |
| Short read p95 during the burst, ms | 12.5, 12.8 | 8.2, 9.1 |

The AGENTS.md hot-path screen (`bench.admission_burst`, `bench.completion_burst`
and `bench.lifecycle` at `--repeat 5`, `bench.footprint` at `--repeat 2`,
two rounds alternating with `main` on the same box, compared by
`bench.perf_gate`): store work per turn is the same, and nothing passes
the gate's 15% warning.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.447 | 44.712 | +2.9% |
| admission | burst submit p99, ms | 6.366 | 6.347 | -0.3% |
| completion | release to terminal p99, ms | 13.144 | 13.938 | +6.0% |
| footprint | idle RSS, MiB | 21.1 | 21.035 | -0.3% |
| footprint | per idle bot, KiB | 1.488 | 1.474 | -0.9% |
| footprint | RSS after a turn each, MiB | 30.205 | 30.582 | +1.2% |
| footprint | CPU per turn, ms | 1.353 | 1.255 | -7.2% |
| lifecycle | CPU, s | 1.185 | 1.19 | +0.4% |
| lifecycle | p95 turn, ms | 587.629 | 586.522 | -0.2% |
| lifecycle | peak RSS, MiB | 27.756 | 28.174 | +1.5% |

## Compaction cut foreign-key index

Local synthetic SQLite screen, 2026-09-19. The query-plan audit exposed a
`SCAN compactions` during node deletion because `compactions.cut` lacked an
index. `compactions_cut` now supplies the foreign-key lookup, including on
existing stores when opened. The audit also verifies that dropping this index
restores the failure.

Five alternating baseline/candidate samples used SQLite 3.47.1, the current
schema, foreign keys enabled, 20,200 independent nodes, and 20,000 compaction
records in an in-memory database. The only schema difference was this index.
Median time for deleting 200 unreferenced nodes fell from 234.688 ms to
1.126 ms. Inserting the 20,000 compactions rose from 44.336 ms to 55.102 ms;
database page growth rose from 548,864 to 778,240 bytes. This establishes the
lookup improvement and its write/storage tradeoff, not whole-runtime speedup
or a disk-durability latency claim.

Final validation: 106 Rust tests passed; the Python suite ran 188 tests with
four skips and no failures. Strict Clippy, formatting, and diff checks passed.
The schema-23 migration fixture removes the new index before simulating the
old table layout. Ignored artifacts: `.local/compaction_cut_index_perf.py`
and `.local/compaction-cut-index-perf.json`.

## Compaction backlog catch-up

2026-09-23, base `612ae1d`. Closes the open catch-up note from
[the correctness follow-up](#compaction-correctness-and-cache-prefix-follow-up).
A backlog larger than the context budget used to answer
`compaction_span_limit` at every round boundary while the window moved on
without a summary. That happened after repeated summary failures, or when
one round outgrew the budget. Now each boundary summarizes the oldest whole
turns not yet covered, as many as the summarizer's request fits, merging the
previous summary. Coverage stays contiguous from turn 1, and ordinary
compaction takes over once the rest fits. Compaction is due when the turns
since the last summary reach `--compact-at`, not the window. The two numbers
only differ when the window has moved past the cut, which is exactly the
backlog case. A turn larger than the whole budget still answers
`compaction_span_limit`.

Behavior evidence. Two store tests fail on `612ae1d` (`compaction_span_limit`
where a plan was expected) and pass here. A 100-turn backlog under a
1,024-byte budget is summarized in contiguous steps that each fit the budget,
then compacts normally. Item bounds, a turn larger than the budget, and plans
identical for walk pieces of 1, 7, 16 and 4,096 nodes are also covered.
Daemon test: summaries fail for 12 turns of a 4 KiB window, then succeed.
The backlog is caught up in five steps of three turns each, and the
following compactions are ordinary. A first version sized each step at half
the budget. It never converged there, because one step covered one turn
while each turn added one, so steps now fill the summarizer's budget.
Catch-up converges while a step covers more than one round adds.

Finding the oldest turns needs a walk back from the head, because nodes only
point to their parents and forks give a node several children. The
alternative, an ancestor index, would add a column and a write to every node
append and a migration of the largest table, to speed a path that runs only
after failures, so it was declined. The walk reads metadata only, runs on the
reader connection (nodes are immutable and only the running turn moves its
head), returns to Rust only the rows inside the budget, and goes in pieces of
1,024 nodes so other bots' context reads interleave with it.

Walk timing, local Linux amd64 container, release build, one file-backed
store with 1 KiB prompts and 1 KiB replies, budget 8 MiB and 4,096 items,
one excluded warmup and six measured walks per row:

| Backlog nodes | Pieces | Whole walk, ms, median (range) | Longest single piece, ms, median |
| ---: | ---: | ---: | ---: |
| 400,000 | 1 | 571.5 (546.5–601.4) | 569.1 |
| 400,000 | 391 of 1,024 | 567.5 (558.1–620.7) | 3.5 |

On a 100,000-node store, pieces of 1,024, 2,048, 4,096 and 8,192 nodes took
155.8, 157.5, 150.4 and 158.6 ms in total, with longest pieces of 3.6, 7.0,
10.3 and 17.4 ms. Splitting costs no measurable total time, and the longest
hold on the shared reader falls from the whole walk to a few milliseconds.
The walk repeats at every catch-up step, so a backlog of B nodes under a
budget of I items costs about B/I walks. Each of those steps also makes a
summarizer call over a full budget, which this screen does not include.

Common path, the matched screen from [compaction](#compaction): 16 bots x 60
turns, 500-byte prompts, the synthetic Responses model, one excluded warmup
and four samples per binary with alternating order. Baseline binary
`640ec11f…` (`612ae1d`), candidate `05850e2d…`. Both did identical work:
960 turns, with 960 provider calls below threshold and 1,248 (288 summaries)
compacting. Medians (ranges):

| Workload / binary | Daemon CPU, s | Peak daemon RSS, MiB | Turn p95, ms |
| --- | ---: | ---: | ---: |
| Below threshold, 8 MiB / baseline | 2.855 (2.79–2.91) | 20.553 (20.445–20.699) | 59.7 (58.7–60.9) |
| Below threshold, 8 MiB / candidate | 2.850 (2.71–2.93) | 20.588 (20.402–20.703) | 59.3 (58.3–61.4) |
| Compacting, 8 KiB at 50%, keep 25% / baseline | 3.380 (3.05–3.49) | 20.881 (20.805–20.930) | 107.1 (103.8–107.7) |
| Compacting, 8 KiB at 50%, keep 25% / candidate | 3.275 (3.18–3.57) | 20.875 (20.812–20.977) | 105.1 (104.0–107.9) |

Every range overlaps, so this shows no measurable cost on the common path.
It is not a speedup claim. This screen never builds a backlog, so it doesn't
exercise the catch-up walk.

Not measured: catch-up with a real summarizer, including its latency and the
quality of a summary merged over many steps; the paid rerun of the luna cost
figures with summarizer usage included, which this environment could not run
because it has no provider keys; and a real 8 MiB window over a long task.

Validation, after merging `eab002b`: 116 Rust tests, 192 Python tests (four
skipped), strict Clippy and formatting. Ignored artifacts: `.local/compaction-catch-up/walk_timing.rs`,
`walk400-matched.txt`, `screen.py`, `screen.json`, `binaries.txt`.

## Mixed-workload soak

Local synthetic soak, 2026-09-20, sixty minutes, `bench/soak.py`, binary
`908d7f79` built from bb6bc51, before the client-policy merge (612ae1d);
a three-minute smoke of the same workload on the merged binary `3692da8d`
is recorded at the end. One daemon on the socket transport with `--max-active 256
--context-bytes 524288 --compact-at 50 --compact-keep 25 --retain-turns 12`,
192 bots in seven roles: 32 long histories compacting on the small window,
32 noisy shells overflowing into artifacts, 32 background-command bursts, 16
parents parked on 16 children, 16 bots whose provider fails once per turn,
and 48 plain bots. A running turn was interrupted every 30 seconds, a
historical fork was created every 60 seconds and deleted after its turns.
One shared connection followed all bots; eight additional fast followers
watched long-history bots and four nominally slow followers watched noisy
bots. The slow-reader delay was not implemented in that driver, so this run
does not establish slow-consumer backpressure coverage. A sampler read
`stats` every five seconds (706 samples).

Counts: 224,063 turns submitted, 223,975 completed, 88 interrupted, none
failed, 338,013 provider requests, 11,095 retries from the injected
failures, 1,771 compactions, 59 forks created and deleted, no refusals or reported
turn errors. The eviction counter was never updated and supplies no evidence
about disconnections. Median throughput was 62.8
turns per second (the pace, not a limit), minimum 15.0 around the restart.
Turn latency p50 184 ms, p95 3,005 ms, maximum 5,218 ms; the tail belongs
to the roles that wait on a child shell or back off after a failed request.
Interrupt-to-cancel p50 3 ms, maximum 60 ms across 88 interrupts. The original
replay checker reported zero mismatches, but accepted missing
prefixes and even empty follower streams; that result does not establish
stream equality. Nothing was left unfinished after the drain, and the
SIGKILL restart with 16 turns in flight
answered `ready` after 0.92 s with those 16 turns marked interrupted and the
other 176 bots completed. The 88 interrupts are the 30-second schedule's
hits: the driver interrupted a running turn when it found one, and with
the synthetic provider answering in milliseconds it sometimes found none.
The driver now submits a five-second turn to an idle bot in that case and
counts attempts, so later runs interrupt on every tick; a one-minute check
on the merged binary landed 2 of 2 with cancellation at 1 ms.

Memory and handles were flat: daemon RSS median 36.55 MiB in the first ten
minutes and 36.77 MiB in the last ten, maximum 40.02 MiB; three threads
throughout; file descriptors median 81 then 63, maximum 127; at most 37
descendant processes at once with 59.6 MiB between them, none left at the
end; the WAL stayed under 8.8 MiB. Compactions accrued linearly, about 30
per 50 seconds from the third minute on, so the long bots kept cycling
through the window instead of stalling.

The store is the finding. It grew from 13.7 MiB to 1,316 MiB, 21.7 MiB per
minute at this pace, with retention holding operational records to 2,320
retained-turn rows, 203 artifacts, and 16 thousand events. The growth is
history: 649,976 nodes, of which tool outputs (`function_call_output`) hold
588 MiB, model messages 133 MiB, prompts 121 MiB, and tool calls 12 MiB.
History is what forks and the history tool read, so retention does not
touch it, and compaction adds summaries without removing what they cover.
A fleet running noisy tools for hours therefore pays store growth
proportional to raw tool output, which is the case for item 34's elision
and for a later decision on whether covered history should ever be
tombstoned. The storage threads were busy: 10.88 million store jobs, 3,019
per second at 0.31 ms each, with the writer and reader together running jobs
for about one second per wall second and a mean queue depth of 1.7 (sampled
median 1.79 queued seconds per second, maximum 4.1). These counters combine
two independently running storage threads. They do not establish writer
utilization or proximity to saturation. Per-thread execution and queue
measurements are still needed before using this result to justify moving
context planning or claiming a capacity limit.

Three-minute smoke on the merged binary `3692da8d`, same roles and flags:
12,196 turns, none failed, 576 retries, 46 compactions, 2 forks, zero
reported follower mismatches under the same incomplete checker, turn p50
112 ms and p95 1,536 ms, RSS median 36.35 MiB
and maximum 38.95 MiB, store 13.7 to 170 MiB, restart with 16 held turns
ready after 0.057 s. The reported turn outcomes stayed successful; the
sixty-minute numbers above were not rerun on it.

Not measured here: real model behavior under this workload, provider-side
latency (the synthetic provider answers at once), and the disk cost of a
store beyond 1.3 GiB. The second half of item 16, a real repository task on
a controlled model, is folded into item 36. Result file:
`.local/bench/soak-60/result.json`; the 1.3 GiB store is not kept.


### Soak observer corrections

The 2026-09-22 driver uses a private temporary socket directory, throttles
four noisy-bot followers to at most 256 bytes every 50 ms, and records bytes
read and observed EOF/reset before the intentional restart. Disconnects are
not attributed to eviction without a server-side reason; buffered data can
delay observing EOF. Local cleanup is excluded from the count.

Eight fast followers spool durable events to temporary files. After drain,
replay is read through all pages and the observer waits for its endpoint,
then compares every event after the retention watermark, including payload,
order, and multiplicity. Empty or incomplete streams fail. The main control
and event connections do not retain duplicate durable histories in memory;
the slow followers retain no event payloads. All observer sockets, temporary
journals, the provider server, and the socket directory are closed on exit.
These changes affect the Python observer, not daemon implementation. The
older hour-long results above have not been rerun with the corrected driver.

Corrected three-minute functional smoke on the unchanged `3692da8d` binary:
12,185 turns, 12,179 completed and six deliberately interrupted, zero failed,
576 retries, 48 compactions, and two forks created and deleted. Complete
retained-stream comparisons found zero mismatches, and nothing remained after
drain. All 16 held turns recovered as interrupted; startup took 0.022 s.
Each slow follower read about 24 KB; none disconnected during observation.
This verifies the observer paths, not eviction under sustained backpressure.
Daemon RSS was 38.44 MiB median and 42.81 MiB maximum; turn p50 was 109 ms
and p95 3,004 ms. This is not an alternating, matched performance comparison
with the older observer and does not establish a speedup or strict latency
parity. The implementation improvement is removing retained payload copies
from observer RAM while preserving exact verification via temporary files.
Capture: `.local/bench/soak-observer-fix-20260922/result.json`.
Validation: 35 focused soak, lifecycle, daemon, and wait tests passed, along
with Python compilation and diff checks. The replay regressions reject
missing prefixes, gaps, duplicate events, and changed payloads across pages;
socket tests cover delayed delivery, throttling, EOF, and local cleanup.

The soak latency figures above start after submission acknowledgement, excluding
time waiting for admission and its commit. `soak_v3` starts timing before sending
the submission and records that boundary explicitly. A local probe with a 200 ms
temporary store write lock exposed the difference: 240 ms end-to-end versus
29 ms reported by the old observer. The historical latency figures have not
been rerun with this correction; the separate storage comparison drivers already
time from before submission.

## Effective context budgeting

2026-09-22, local macOS arm64, release builds. Baseline `8ebbc4438cc340428721406f65f0e82546ab9207`
(binary SHA-256 prefix `218a3729`), candidate `381636d4`. The candidate counts
encoded pinned summaries, retained prompts, notes, omission listings, separators,
and item counts, with a quarter of the conversation envelope reserved for
completion growth. This is encoded-size accounting, not model token budgeting.
The summarizer receives a byte target; replacements that do not shrink the view
or cannot coexist with the active turn are billed and rejected. Successful
compaction events report before/after usage, reclaimed space, and headroom.

The steady path prepares the prefix once per round, shares its encoded bytes
across retries, and fetches note/summary metadata with the indexed window state.
It no longer performs separate note, summary, and compaction-trigger lookups.
Optional omission listings use a stable allowance and logarithmic sizing rather
than repeatedly dropping one entry and re-encoding the entire list.

Matched screen: eight bots, sixteen turns each, echo tool calls with all five
`echo,shell,read,write,edit` schemas, socket transport and one follower per bot.
Three alternating measured pairs plus one warmup pair per case. Both builds
reached eight overlapping provider requests. Request counts, provider request
and response bytes, tool results, follower/replay equality, restart, duplicate
reconciliation, and historical forks matched; no observer quality warnings.
The enabled case supplied compaction instructions but stayed below the trigger,
so it measures the accounting path without unequal summarizer work.

| Case | Daemon CPU seconds, median before → after | Peak RSS MiB, median before → after | Turn p95 ms, median before → after |
| --- | ---: | ---: | ---: |
| 256-byte history per prompt | 0.364 → 0.362 | 14.50 → 14.39 | 68.37 → 67.17 |
| 64-KiB history per prompt | 0.612 → 0.610 | 18.81 → 18.66 | 65.40 → 64.04 |
| 4-KiB prompts, compaction enabled | 0.383 → 0.388 | 15.56 → 15.42 | 66.55 → 66.27 |

CPU, RSS, and p95 ranges overlap in each case. For example, enabled-case CPU
ranged 0.372–0.406 s before and 0.375–0.391 s after; its baseline had one
115 ms p95 outlier. This screen detects no clear common-path regression and
establishes no universal speedup. Active-compaction throughput, long soaks,
real-model quality, and model-token headroom remain separate measurement gaps.
Captures and the exact driver: `.local/context-budget/perf-v2/result.json` and
`.local/context-budget/compare.py`.

Validation: 120 Rust tests and strict Clippy passed. Fifteen focused runtime
checks cover byte/item pressure, escaped pinned notes, rejected-summary billing,
catch-up, prefix stability, forks, restart, bounded history paging, and evaluator
boundary classification. The offline query-plan audit still reports no growing
table scans. Live test command examples now select `openai/gpt-6-luna`;
historical results retain the models actually measured. No paid model calls
were made for this slice.


### Context-budget review corrections

2026-09-23. The full Python suite reproduced two failures in the preceding
candidate: the minimum item envelope could not hold a resumed prompt plus its
omission note, and retained prompt copies crowded out history retrieval after
compaction. The focused checks above had missed these failures. The quarter
reserve described above is superseded by the following policy.

The configured byte/item envelope remains the hard input bound. A known output
cap supplies a soft compaction threshold at an estimated four bytes per token,
with the reserve capped at one quarter; an unset Responses output cap supplies
no estimate. This is planning, not a token-to-JSON size guarantee. Compaction
limits the encoded summary block, including retained prompt copies, to half the
byte envelope. It trims a middle range of copies, preserving the oldest and
newest when they fit. Original transcripts and installed-prefix stability are
unchanged. History allowance now uses indexed active-turn totals and bounded
prefix metadata on the reader, avoiding the extra full-window construction and
writer job per history read.

Validation of the corrected tree: 120 Rust tests passed, strict Clippy and
format checks passed, and the full Python suite ran 208 tests with 204 passing
and four opt-in engine integration checks skipped. This includes the original
minimum-limit and history-recovery regressions, repeated compaction with escaped
prompts, rejection and billing of oversized encoded summaries, output-cap
trigger behavior, and history paging after 56 KiB of work within a 64-KiB
envelope. No paid model calls were made.

Matched history screen: corrected binary `b0fb2541` against the reviewed
candidate `381636d4`, local release builds, one bot with 160 history-tool turns,
a 1-MiB envelope, 97-byte requested pages and no optional omission listing.
One warmup pair and three alternating measured pairs. All runs completed;
321 canonicalized provider requests, totaling 23,821,178 bytes, and their full
content hashes matched exactly. Every history result was successful.

Median daemon CPU fell from 0.594 to 0.563 seconds (about 5.3%); ranges were
0.591–0.612 and 0.560–0.577 seconds. Median turn p95 was 7.55 to 7.06 ms; one
baseline pair had a 16.55-ms outlier. Median sampled peak RSS was effectively
flat at 14.08 to 14.09 MiB. Window constructions fell from 481 to 321, replacing
160 writer jobs with bounded history-usage reads. This establishes a modest
improvement for this synthetic retrieval workload, not a general runtime
speedup. Captures: `.local/context-review/history-perf/result.json`; driver:
`.local/context-review/history_perf.py`.

The original eight-bot echo screen was also repeated against `381636d4`, with
three alternating measured pairs per case plus warmups. A candidate short-case
p95 outlier and a small enabled-case CPU difference prompted two additional
measured pairs for those two cases, again with warmups. All provider workload
counts/bytes and lifecycle/follower checks matched. Combined medians:

| Case | Daemon CPU seconds, before → after | Peak RSS MiB, before → after | Turn p95 ms, before → after |
| --- | ---: | ---: | ---: |
| Short, five pairs | 0.323 → 0.326 | 14.47 → 14.56 | 67.22 → 65.38 |
| Long, three pairs | 0.583 → 0.543 | 19.03 → 18.64 | 83.49 → 63.28 |
| Compaction enabled, five pairs | 0.329 → 0.338 | 15.31 → 15.42 | 64.43 → 67.54 |

The 174-ms candidate short-case outlier did not repeat; baseline p95 outliers
also occurred. These small runs are noisy, and the enabled case has modestly
higher CPU and p95 medians, so this is not proof of universal parity. Captures:
`.local/context-review/common-perf/result.json` and
`.local/context-review/common-confirm/result.json`. Both enabled screens remain
below the compaction trigger. Simultaneous active-compaction construction on
the writer remains item 37, separate from these measurements.

A larger confirmation attempt used 32 bots and 64 turns each. The first
baseline completed all provider turns but exposed the lifecycle driver's
single-page replay assumption. A temporary driver then collected every page.
Its warmup pair and one measured pair passed, but the next baseline failed the
restart/resume/replay/fork audit after all 4,096 provider requests completed.
That incomplete screen is excluded from performance conclusions; the audit
failure has not been diagnosed. Captures: `.local/context-review/enabled-scale-v2/`
and `.local/context-review/enabled-scale-v2.log`. Correctness fixes and the
retrieval improvement are verified; broad performance parity remains unproven.

### Preview and note admission fixes (2026-09-23)

Compared the pre-fix candidate `b0fb25417ee059492d9a18bc9a7cc2d5c3f98feea204284744236faef6348708`
with final binary `53195bc2781634bfc031f1f1e36e043a3df2085398525139f377e09e4aaf120a`
on the same macOS arm64 host. One bot submits sequential synthetic 150-byte
prompts over stdio. The ordinary case has a 1 MiB context; the overflow case
has 4 KiB and default omission previews. Each screen has one warmup pair and
three alternating measured pairs. Provider request counts, bytes, and complete
body digests match between binaries. CPU covers the daemon; latency spans submit
through terminal event receipt; RSS is the maximum sample taken after each turn.

| Case | Turns per run | CPU seconds, before → after | Sampled RSS MiB, before → after | Turn p95 ms, before → after |
| --- | ---: | ---: | ---: | ---: |
| Ordinary, short | 240 | 0.434 → 0.451 | 13.64 → 13.70 | 3.16 → 3.46 |
| Ordinary, longer confirmation | 640 | 1.805 → 1.811 | 15.02 → 15.16 | 7.09 → 6.81 |
| Context overflow | 240 | 0.353 → 0.328 | 13.77 → 13.89 | 2.65 → 2.25 |

Values are medians across measured runs. The short ordinary screen had a
candidate p95 outlier (10.44 ms); the longer confirmation did not repeat it,
and CPU was within 0.4%. Overflow CPU and p95 medians were lower, but paired
results varied in direction. These are small synthetic screens, not a general
speedup claim. Sampled RSS was about 0.06–0.14 MiB higher. Normal requests and
successful context trimming add no store operations: the current-turn lookup
runs only when normal trimming fails and optional previews may be reduced.
Nonempty note writes add bounded reader-side validation; these screens do not
measure note-write throughput.

Captures and drivers: `.local/context-fixes/perf-final/result.json`,
`.local/context-fixes/perf-confirm/result.json`, `perf_final.py`, and
`perf_confirm.py` in the same local directory. An earlier implementation that
queried the current-turn minimum on every overflow was screened in
`.local/context-fixes/perf/result.json` and replaced before final measurement.
Both reported regressions failed before the fixes and pass afterward. The full
Python suite passed 217 tests with six opt-in skips; all 17 compaction tests and
120 Rust tests also passed after the final overflow-path optimization. Strict
Clippy and formatting checks passed.

### History result admission ahead of previews (2026-09-23)

History admission now counts the current turn and mandatory prefix only. Optional
omission previews yield to the encoded tool result during request fitting. This
also removes an omitted-prompt traversal and preview serialization per history
call; pinned summaries, notes, and the bare omission notice still count.

Compared pre-fix binary
`53195bc2781634bfc031f1f1e36e043a3df2085398525139f377e09e4aaf120a`
with candidate
`55e6e7e61a9dc737ed5a0af5b9e7debf6dc7d7422af6c8177337f37c1c4d4a57`
on the same macOS arm64 host. One bot seeds a synthetic fact, then performs 160
history-read turns with 97-byte pages, a 4 KiB context, and default previews.
One warmup pair precedes three alternating measured pairs. Every run has 321
provider requests and 1,403,840 normalized request-body bytes, with identical
complete-body digests. Median daemon CPU is 0.408 → 0.392 seconds (3.8% lower),
turn p95 is 4.36 → 4.31 ms, and maximum sampled RSS is 14.11 → 14.19 MiB.
All three measured CPU pairs favor the candidate. The store counters report
median aggregate `history_usage` execution time of 20 → 4 ms across the 160
reads, consistent with removing the preview traversal and encoding. This
supports a modest improvement for this retrieval workload, not a general
speedup claim.

CPU is measured after the seed turn through completion of the history turns;
turn latency spans submit through terminal-event receipt, and RSS is sampled
after each turn. Captures: `.local/history-admission/perf/result.json`;
driver: `.local/history-admission/perf.py`. The regression additionally checks
paging after 1.8 KiB of assistant output, retaining the omission notice and
keeping UTF-8 request input within 4,096 bytes.

Validation: 120 Rust tests and 218 Python tests passed (six opt-in Python skips),
with strict Clippy, formatting, and diff checks clean. The regression failed on
the saved baseline and passes after the fix, including continuation to the next
97-byte page.

### Compaction minimum admission without previews (2026-09-23)

The minimum-fit check now counts the candidate summary, retained prompts, note,
bare omission notice, and active turn. Optional previews yield during request
fitting; excluding them also avoids an omitted-turn traversal and preview
encoding on this check. A 4 KiB regression seeds 15 short turns and submits five
1.7 KiB prompts: the baseline rejects all five summaries without advancing its
compaction, while the candidate installs each summary and keeps all requests
within the input envelope. This repairs useful work, not a matched speedup.

Compared baseline `55e6e7e61a9dc737ed5a0af5b9e7debf6dc7d7422af6c8177337f37c1c4d4a57`
with candidate `ae1db0b9b23cb1c55c2e85a8aef0162d678401271a237cde1cda7e8f06cee898`
on macOS arm64. A separate matched workload uses one bot, an 8 KiB context,
50% compaction trigger, default previews, and numbered 500-byte synthetic
prompts. Both lengths use one warmup pair and three alternating measured pairs.
The 160-turn screen showed median daemon CPU 0.449 → 0.531 seconds and turn
p95 5.80 → 10.99 ms. A longer 640-turn check showed CPU 1.747 → 1.755 seconds
(+0.45%), p95 4.76 → 4.90 ms, and maximum sampled RSS 16.375 → 16.453 MiB.
The large short-screen difference did not persist in the longer check; these
results do not establish a speedup or universal performance parity.

Each short run sent 318 requests totaling 1,435,793 normalized body bytes;
each long run sent 1,278 requests totaling 5,832,874 bytes. Complete request-body
digests match between binaries at each length. CPU excludes startup and the seed
turn; latency spans submission through terminal-event receipt, and RSS is sampled
after turns. Drivers and both result sets are retained under
`.local/compaction-admission/{perf,perf-long}.py` and
`.local/compaction-admission/{perf,perf-long}/result.json`.

Validation: 120 Rust tests, all 19 Python compaction tests, strict Clippy,
formatting, and diff checks passed. The new regression fails on the saved
baseline and passes on the candidate.

## Login re-read and unnamed bodies

2026-09-24, local macOS arm64, release builds. Baseline `2c10f02` (binary
`23a4c256`), candidate at capture (`02fd4787`): a ChatGPT login that is
re-read when its token expires or is refused, redaction through a shared
credential set instead of a fixed list, and a named error for a success that
carries neither a content type nor an SSE frame. With a key provider, which is
every provider in this screen, the request path gains one `None` check for a
login and one frame counter per stream; the redaction path takes a read lock
per tool output.

The 32-agent socket echo screen with all five tool schemas, two alternating
pairs of three measured runs each:

| Pair | Daemon CPU s, baseline → candidate | Peak RSS MiB | Turn p95 ms |
| --- | ---: | ---: | ---: |
| 1 | 0.329 (0.317–0.360) → 0.304 (0.302–0.311) | 18.00 → 17.89 | 590.4 → 587.9 |
| 2 | 0.315 (0.307–0.334) → 0.329 (0.317–0.363) | 17.94 → 18.00 | 587.4 → 597.7 |

The pairs disagree in direction and every range overlaps; the candidate's
second pair held one 667 ms p95 outlier. No measurable cost on the common
path, and no speedup claim. The login path itself is exercised only by unit
tests against a local server that answers 401 until the file changes; the
ChatGPT endpoint's real refusal shape has not been observed.

Validation: 120 Rust tests, 239 Python tests with 16 opt-in skips, strict
Clippy and formatting. Captures: `.local/bench/slice-login-*`.

The reviewed tree (`40456a60`), with the account-change, dispatch-time
expiry, concurrent-refusal, empty-body, partial-SSE, longest-first redaction,
and preview-release fixes, was screened again the same way against the same
baseline:

| Pair | Daemon CPU s, baseline → candidate | Peak RSS MiB | Turn p95 ms |
| --- | ---: | ---: | ---: |
| 1 | 0.398 (0.391–0.402) → 0.380 (0.348–0.394) | 17.94 → 17.94 | 592.6 → 593.4 |
| 2 | 0.329 (0.325–0.352) → 0.338 (0.325–0.350) | 17.89 → 18.12 | 588.7 → 592.7 |

Same reading: directions disagree between pairs, ranges overlap, no
measurable cost. The first pair ran while the host was busier, which both
binaries show. Validation of the reviewed tree: 121 Rust tests, 239 Python
tests with 16 opt-in skips, strict Clippy and formatting. Captures:
`.local/bench/slice-login2-*`.

## Store identity, per-bot fallbacks, detached bound

2026-09-25, local macOS arm64, release builds. Baseline `f6efb4c` (binary
`03705a17`), candidate the working tree (`cab16ce1`): the Responses cache key
under the store's identity instead of a per-daemon nonce, Anthropic server-side
fallbacks as a per-bot option off by default, and detached shell commands
bounded and reaped. On the screened path, which is Responses with echo tools,
the change is one more column in the bot row and a boolean on the request.

The 32-agent socket echo screen with all five tool schemas, four pairs of three
measured runs each; pairs 1 and 2 ran baseline first, 3 and 4 candidate first:

| Pair | Order | Daemon CPU s, baseline / candidate | Peak RSS MiB | Turn p95 ms |
| --- | --- | ---: | ---: | ---: |
| 1 | base, cand | 0.342 (0.341–0.364) / 0.385 (0.360–0.387) | 18.66 / 18.70 | 595.8 / 609.4 |
| 2 | base, cand | 0.379 (0.378–0.402) / 0.418 (0.409–0.425) | 18.61 / 18.66 | 598.1 / 604.1 |
| 3 | cand, base | 0.387 (0.352–0.387) / 0.365 (0.355–0.368) | 18.56 / 18.77 | 595.3 / 588.4 |
| 4 | cand, base | 0.354 (0.350–0.377) / 0.377 (0.356–0.378) | 18.44 / 18.64 | 587.2 / 587.6 |

Inconclusive rather than flat. The candidate's median CPU is higher in three
pairs and lower in one, the run that went second is slower in three of four,
and the baseline itself moved from 0.342 to 0.387 s across the session, so the
order and host drift are of the same size as the difference. RSS and p95 are
within noise. Nothing in the change runs per request on this path beyond
copying a boolean and reading one more column, so no mechanism explains a real
cost; a longer matched screen on a quiet host would settle it. Validation:
121 Rust tests, 255 Python tests with 21 opt-in skips, strict Clippy and
formatting. Captures: `.local/bench/slice-review-*`.

## Detached-child ownership and copied-store cache namespace

2026-09-25, local macOS arm64 on AC power. The pre-fix working-tree binary is
`cab16ce1`; the reviewed fix is `90c235cd`. The copy/restart regression
passed on the fixed binary after failing on the pre-fix binary. Detached
children now keep an owned Tokio waiter and a permit until exit; the ready
store identity and Responses cache keys bind the durable store lineage to the
physical file identity. The hash is computed once at daemon startup.

On the same 32-agent socket echo workload with all five tool schemas, each arm
had one warmup and two measured runs. All measured runs finished 96 turns with
no quality warnings. Medians within each arm:

| Pair, order | Daemon CPU s, pre-fix / fixed | Peak daemon RSS MiB, pre-fix / fixed | Turn p95 ms, pre-fix / fixed |
| --- | ---: | ---: | ---: |
| 1, pre-fix then fixed | 0.351 / 0.354 | 18.59 / 18.79 | 645.6 / 628.4 |
| 2, fixed then pre-fix | 0.386 / 0.341 | 18.90 / 18.74 | 672.3 / 618.6 |

A second matched screen exercised the changed tool path: four bots each ran
64 `detach:true` shell turns, with 256 detached results and 512 model calls
checked per run. Two reversed-order pairs gave daemon CPU 1.468 / 1.329 s
and 1.048 / 1.451 s, respectively, for pre-fix / fixed. Turn p95 was
30.75 / 27.75 ms and 10.21 / 31.37 ms. The second pair's large shift in
both binaries makes this screen inconclusive on cost; neither a speedup nor
a stable regression is established. The implementation removes a PID sweep
per detach, uses one bounded waiter per live detached child, and adds no work
on ordinary model rounds beyond formatting the longer cache key. A quieter
matched run would be needed for a strict non-regression claim.

Captures: `.local/bench/slice-fix-{base,cand}-*` and
`.local/bench/slice-fix-detach-results-long.json`; the synthetic detached
screen is `.local/bench/slice-fix-detach-screen.py`. Validation: full Rust
suite, relevant CLI/runtime/compaction/Harbor Python suite, strict Clippy,
formatting, and diff checks. Cabal Linux amd64 also passed the focused
detached-child test (job `cabal/01M3BF841C18Y5MNFTD9D30G65`, source
`f6efb4c95415-dirty`, exit 0).

After merging `02e79eb` (keep-warm refreshes and sticky routing), the same
screen ran once more against that base (binary `78aa535b`) with the merged
tree (`36a44102`), two pairs: daemon CPU 0.361 / 0.334 s and 0.344 / 0.315 s,
peak RSS 18.72 / 18.89 and 18.80 / 18.81 MiB, turn p95 760.0 / 615.6 and
609.4 / 606.3 ms, baseline first in both. The baseline's first pair held a
noisy p95; nothing here is a speedup claim. A keep-warm refresh renders the
bot's fallback choice exactly as its call did, so the cache it refreshes is
the one the call wrote. Validation of the merged tree: 121 Rust tests, 264
Python tests with 22 opt-in skips, strict Clippy and formatting.


## Group commit

Observed 2026-09-26 on a Linux x86_64 cloud VM (4 vCPUs, ext4 on a virtio
disk), Rust 1.98.0, bundled SQLite. Baseline is main `2d03ac2` (binary
`181c783b…`); the candidate commits the storage worker's queued jobs in
groups (binary `2a88e7b3…`). Every store job used to be its own transaction
and its own sync, so the one worker allowed at most one job per sync. This
VM syncs in about 0.15 ms, so a delay was injected into every `fsync` and
`fdatasync` with an `LD_PRELOAD` shim (sleep, then the real call) to stand
in for slower storage. Treating 2 and 10 ms as the range of SD cards and
network block devices is an assumption, not a measurement of either.

The screen: 64 bots each resubmit the moment their turn finishes (open
loop, requests pipelined on stdio), a synthetic model holding each reply
200 ms, text turns, `--context-items 8`, 3 s warmup then 10 s measured.
Alternating pairs, baseline first:

| Injected sync | Baseline turns/s | Group turns/s | Baseline p50 / p95 ms | Group p50 / p95 ms | Jobs per commit |
| --- | ---: | ---: | ---: | ---: | ---: |
| none | 307.3, 307.6 | 304.3, 308.4 | 208 / 214, 207 / 213 | 209 / 221, 207 / 212 | 2.36, 2.25 |
| 2 ms | 95.1, 94.1 | 128.3, 127.2 | 667 / 860, 683 / 803 | 490 / 603, 504 / 577 | 3.28, 3.29 |
| 10 ms | 26.2, 25.9 | 37.8, 36.9 | 2,402 / 3,005, 2,432 / 2,808 | 1,663 / 1,884, 1,724 / 1,890 | 3.12, 3.09 |

The model's own ceiling is 320 turns/s (64 bots, 200 ms per reply). With no
injected delay neither binary is storage-bound. With a delay, the baseline
runs about five syncs per turn back to back, and grouping lifts throughput
by about 35 to 45 percent and cuts the median by about a third. It does not
reach the model's ceiling: about three jobs share a commit, because the
service loop awaits `begin` for each submission and `finish` for each
completion before handling the next request, so those commits never share a
sync with each other. That loop is now the limit on slow storage (NEXT item
44).

The 32-agent socket echo screen (`bench.lifecycle --agents 32 --mode echo
--tools echo,shell,read,write,edit --transport socket --repeat 3`), three
alternating pairs, medians of three measured runs each:

| Pair | CPU s, baseline / group | Peak RSS MiB | Turn p95 ms |
| --- | ---: | ---: | ---: |
| 1 | 1.10 / 1.12 | 21.81 / 22.10 | 595.4 / 582.9 |
| 2 | 1.10 / 1.12 | 21.95 / 22.25 | 587.7 / 581.1 |
| 3 | 1.10 / 1.15 | 22.04 / 22.17 | 584.7 / 584.0 |

p95 is level or slightly lower. RSS is up about 0.2 MiB in every pair. CPU
medians are higher in every pair with overlapping ranges (baseline 1.08 to
1.16, group 1.06 to 1.16), so the difference is unresolved, not shown to be
noise. SQLite's share should fall rather than rise: a separate probe with
sync off (Python's SQLite, three jobs of one insert and one update each) spent
14 to 15 µs of CPU per job as separate transactions and 10 to 12.5 µs as
savepoints in one group. The candidate's own additions per job are one
`try_recv` and holding the answer until the commit; this screen does not
attribute the difference.

Not established: real slow hardware, the daemon on macOS, tool turns, or
more than 64 bots.

**macOS flush.** The same change turns on `PRAGMA fullfsync` and
`checkpoint_fullfsync`. Without them the bundled SQLite syncs with a plain
`fsync`, which on macOS does not flush the drive cache, so `synchronous=FULL`
was not power-loss durable there. A microbenchmark on an M1 Max (internal
APFS SSD, AC power, rusqlite 0.40.2 with bundled SQLite 3.53.2, WAL, one job
= a 600-byte insert and a counter update, median of three rotated 3 s
rounds; observed 2026-09-26, source and table in the project's shared
files) gives the price:

| Strategy | Jobs/s |
| --- | ---: |
| Plain fsync, one job per commit (before) | 11,600 |
| F_FULLFSYNC, one job per commit | 184 |
| F_FULLFSYNC, savepoint groups of 8 / 32 | 1,280 / 5,090 |

A flush is about 5.4 ms, so an idle Mac pays that per commit: a shell turn of
about six commits takes about 30 ms longer. Under load the flush is shared by
the group. Linux ignores both pragmas; the Linux screens above are unchanged.
A store test checks that the writer carries both pragmas and the reader,
which can run the checkpoint when the last connection closes, carries
`checkpoint_fullfsync`. The per-operation `ran` times in `stats` no
longer include the sync; the new `commit` operation carries it.
Validation: 182 Rust tests, including two for grouped commits that fail
when grouping or the rollback answer is removed; 264
Python tests with 22 opt-in skips; strict Clippy and formatting.

## Completion scheduling and macOS flush attribution

Observed 2026-09-26 on macOS arm64. Baseline: `15d629c`, binary
`c34bb494…`. Candidate: task-owned durable completion, binary `3e4da31b…`.
Both use `synchronous=FULL`, `fullfsync=ON`, and `checkpoint_fullfsync=ON`.
The worker still answers and publishes only after commit. Each finished turn
now submits its own completion job before its task is reaped, so independent
finishes can share a group; previously the service loop awaited them one at a
time. Admission and bot creation still await their commits serially.

### Attribution

A separate diagnostic build changed only the two full-flush pragmas to OFF.
This is a weaker durability contract, not an optimization candidate or a runtime
mode. In a 32-bot, three-turn text probe (64 KiB new input, 5 KiB output, 500 ms
scripted streaming per turn), median commit-operation time was 1,702 ms in the
baseline versus 194 ms in the control. `begin` took 107 versus 94 ms;
context-window work took 6 versus 5 ms, with item reads 13 versus 12 ms. These
are medians of three measured runs after one warmup, with turn-phase wall times of 2.568 versus
1.811 seconds. This identifies disk flushing as the largest cost in this short
workload; it does not isolate every CPU increase since the older README build
or establish the cost of long-history compaction.

The streaming driver's `ready_seconds` includes creation of all benchmark bots.
It is not daemon startup alone. Direct protocol readiness in this probe was a
median 24 ms with full flushing and 15 ms in the weaker control. The earlier
26-to-189-ms historical comparison measured benchmark readiness, including 32
bot creations, not just process startup.

### Completion burst

`bench.completion_burst` reuses the existing synthetic provider and psutil.
It holds all 32 model replies, then releases them together. Timings start at
release and end at terminal-event receipt; CPU is the daemon's user plus system
time over that interval. Creation and admission are outside the interval;
response processing, append, completion, and publication are inside it. It
checks successful completion but does not validate conversation contents.

Two sequential pairs, with reversed order on the second pair; each cell is the
median of three measured fresh-store runs after one excluded warmup:

| Pair | Baseline release-to-terminal p99 | Candidate p99 | Baseline CPU | Candidate CPU | Baseline / candidate commit-operation time |
| --- | ---: | ---: | ---: | ---: | ---: |
| baseline then candidate | 216.2 ms | 15.0 ms | 25.1 ms | 6.5 ms | 180 / 10 ms |
| candidate then baseline | 238.1 ms | 18.0 ms | 27.4 ms | 6.7 ms | 209 / 13 ms |

Every run completed all 32 turns. Commit-operation counts fell from median
45–50 to 15–16; these counts include read-only transactions, so they are not
physical-flush counts. The result establishes a benefit when replies finish
together, not a steady-state throughput multiplier.

### Ordinary streaming

The same two-order comparison with the text workload above was less decisive:

| Pair | Baseline / candidate wall time | Baseline / candidate terminal tail | Baseline / candidate daemon CPU |
| --- | ---: | ---: | ---: |
| baseline then candidate | 2.899 / 2.611 s | 1,031 / 881 ms | 0.518 / 0.491 s |
| candidate then baseline | 2.609 / 2.659 s | 889 / 917 ms | 0.515 / 0.496 s |

Here the terminal tail is the maximum of 96 turns (the nearest-rank p99).
CPU includes startup and creation; wall time includes only the turn phase.
The provider validates exact conversation history and every run completed all
96 turns. This supports the mechanism and a small observed CPU reduction, but
not a blanket latency improvement. End-of-work RSS was 22.2 / 24.4 MiB in the
first pair and 24.8 / 24.6 MiB in the reversed pair; these are not peak-memory
measurements or proof of memory parity.

Next isolate serialized admission and creation, preserving capacity, same-bot
ordering, durable acknowledgements, and provider execution only after commit.
Measure long-history context construction separately before introducing caches.

### Mixed workload and verification

A sequential baseline/candidate pair used the existing 192-bot mixed soak for
two minutes each, seed 7, with the first cancellation deliberately targeting a
slow turn. The original random first attempt could select a turn that had
already finished and fail to exercise cancellation at all. Later attempts stay
randomized. The streaming-budget test also now counts the actual UTF-8 JSON,
not an ASCII-escaped re-encoding.

| Measurement | Baseline | Candidate |
| --- | ---: | ---: |
| Turns drained | 5,504 | 4,939 |
| Unexpected failures | 0 | 0 |
| Deliberate interruptions | 4 | 4 |
| Turn p50 / p95 | 289 / 3,069 ms | 274 / 1,827 ms |
| Sampled peak daemon RSS | 25.42 MiB | 27.16 MiB |
| Final database / WAL | 36.01 / 4.12 MiB | 33.40 / 4.12 MiB |
| Historical forks run and deleted | 1 | 2 |
| Replay mismatches / unfinished after drain | 0 / 0 | 0 / 0 |

Both recovered all 16 turns interrupted by a daemon kill. Neither reached the
compaction threshold. Work selection depends on completion timing and pacing,
so the different turn and fork counts make this an operational check, not an
equivalent-workload efficiency comparison. In particular, the candidate's lower
turn count does not establish throughput parity, and its smaller store does
not establish better storage efficiency. A longer compaction/storage soak is
still needed.

Verification: 186 Rust tests, strict Clippy, formatting, and diff checks passed.
The full Python run passed 246 tests, skipped 22, and failed the first-cancellation
race above; the corrected real-daemon soak test passed on a focused rerun.

### Fixed-work shell lifecycle

The mixed run was followed by two reversed-order pairs of the socket lifecycle
screen: 32 bots, three turns each, shell tools, all five tool schemas registered,
one warmup and three measured runs per build. Each run validates 96 shell-tool
results and workspace artifacts, exact replay, restart, idempotent submission,
and historical forks. No quality warnings occurred.

The observer now allows the configured shell workload's 65 processes (one
daemon, 32 shells, 32 sleep children). Its former 48-process guard stopped a
valid candidate warmup; that incomplete run and the preceding comparison were
excluded. Both measured builds used the same corrected observer and guard.

| Pair | Baseline / candidate turn p99 | Baseline / candidate observed tree CPU | Baseline / candidate peak daemon RSS | Baseline / candidate peak tree RSS |
| --- | ---: | ---: | ---: | ---: |
| baseline then candidate | 936.2 / 940.9 ms | 1.207 / 1.216 s | 18.78 / 18.86 MiB | 101.19 / 99.95 MiB |
| candidate then baseline | 1019.0 / 945.7 ms | 1.229 / 1.223 s | 18.75 / 18.83 MiB | 92.08 / 98.81 MiB |

Medians above include shell descendants in tree CPU and RSS; daemon RSS is
reported separately. These short results are approximately flat, not a general
speedup or proof of sustained-load parity. They support retaining the focused
completion improvement while admission and long-run costs remain open.

### Retention publication boundary

The review found a same-bot race in the completion candidate: with
`--retain-turns 1`, finishing A and cancelling queued B could share a commit.
B's retention then removed A's terminal event before publication read it. A
32-bot gated-provider probe reproduced missing completion events in two of ten
runs on `3e4da31b…`, and none in ten on the fix, `d196f434…`.

Completion, queued cancellation, explicit pruning, and deletion now identify
which bot's events they may remove. The worker closes and publishes a group
before taking a second such job for the same bot, preserving FIFO order.
Different bots still batch. The check scans at most the existing 32-job group;
it adds no SQL reads or event-payload copies. It adds a bot-name allocation to
these jobs and can require another commit when same-bot retention conflicts.
Durability and the retention policy are unchanged.

A deterministic storage-worker regression first failed with terminal events
`[3, 2]` instead of `[1, 3, 2]`. It now verifies all three events in order,
subsequent pruning of the first result, and a shared commit for independent
bots. All 187 Rust tests and 84 Python delivery/runtime/wait tests passed,
as did strict Clippy, formatting, and diff checks.

Matched 32-bot completion bursts on the same macOS arm64 host, with full
flushing in both builds, one warmup and three measured runs per cell:

| Order | Before / fixed p99 | Before / fixed daemon CPU |
| --- | ---: | ---: |
| before then fixed | 19.14 / 18.32 ms | 7.18 / 6.77 ms |
| fixed then before | 34.19 / 15.89 ms | 7.04 / 6.58 ms |

All runs completed 32 turns. These short samples show the cross-bot batching
benefit survives the fix, with no observed CPU or tail regression in this
probe. The varying baseline tails preclude attributing a further speedup to
the boundary check. This does not resolve the mixed-soak or long-history gaps
above, or measure the added commit cost when retention conflicts for one bot.

### Fixed-work mixed-load diagnosis

On 2026-09-26, a diagnostic held the mixed soak's logical work fixed to
investigate its lower candidate turn count. The saved baseline was `15d629c`
(binary SHA-256 `c34bb494356faa3a9f6b66299eef95df60270557f1b06591b69af609f5e57e3b`);
the candidate included the completion and retention-publication changes in
`a7746cd` (binary SHA-256
`d196f434ba7255990ffb478970b6d10c29dd04b7f1145060f36688da881e1e83`).
Both kept full flushing. These saved binaries isolate the completion change;
they do not measure the subsequent rebase onto the routing-token change.

The same macOS arm64 host ran baseline/candidate, then candidate/baseline,
sequentially after one smaller warmup per build. Each run used 192 bots with
the soak's seven roles, 512 KiB context and 12-turn operational retention.
Per-bot quotas were 32 long, 8 noisy, 24 background, 24 parent, 24 child,
16 flaky and 32 plain turns. Prompt choices were seeded per bot and turn,
and child delays cycled through 500, 1,500 and 3,000 ms. One in-flight turn
per bot was refilled immediately, rather than selecting work by elapsed time.

All four runs completed 4,608 primary turns plus six turns on three historical
forks. The normalized prompt digest, per-bot turn/model-round/retry totals,
7,046 provider requests and 256 retries matched exactly; there were no failures
or refusals. Fork, two follow-up turns and deletion ran after the primary work,
taking 0.17–0.34 seconds per fork across the four runs. This separates their
cost from sustained throughput, but does not test concurrent fork/deletion
contention. Cancellation, slow readers, crash recovery and compaction are also
outside this diagnostic. Its synthetic provider does not validate exact
conversation contents.

| Order | Baseline / candidate primary-work wall | Baseline / candidate daemon CPU | Baseline / candidate sampled peak daemon RSS |
| --- | ---: | ---: | ---: |
| baseline then candidate | 94.62 / 78.57 s | 21.50 / 19.52 s | 25.08 / 28.78 MiB |
| candidate then baseline | 104.96 / 83.88 s | 20.56 / 18.69 s | 26.64 / 26.50 MiB |

Wall and CPU exclude bot creation and the later fork phase. CPU covers only
the daemon, not shell descendants or the provider/observer. RSS was sampled
approximately every five seconds and is not an allocation high-water mark.
Across primary and fork turns, p99 was 3,196 / 3,115 ms in the first pair and
3,335 / 3,139 ms in the reversed pair; the 3-second child delay contributes
to these tails. Two samples per build support a workload-specific improvement,
not a general speedup or memory-parity claim.

Store-operation counters identify the remaining cost:

| Order | Baseline / candidate commit groups | Baseline / candidate commit execution | Baseline / candidate total store execution |
| --- | ---: | ---: | ---: |
| baseline then candidate | 16,121 / 12,213 | 77.14 / 60.44 s | 92.46 / 74.10 s |
| candidate then baseline | 15,985 / 12,049 | 82.59 / 63.99 s | 100.97 / 78.27 s |

Commit groups include read-only groups, so their count is not a count of disk
flushes. The candidate used 24–25% fewer groups, took 17–20% less wall time,
and used about 9% less daemon CPU. Commit execution remained about 82% of
measured candidate store execution. Candidate `begin` execution cost
5.22–5.76 seconds, versus 0.30–0.37 seconds for context preparation and
1.22–1.23 seconds for window selection. Those job timings exclude the shared
commit and queue wait. Admission/creation batching remains the next hypothesis
to test, preserving capacity reservation, same-bot ordering and durable
acknowledgements; these results do not justify a context cache first.

Re-reading the original timed soak also found unequal noisy-tool output:
97.44 MB on the baseline versus 108.10 MB on the candidate, including 69
versus 87 one-megabyte outputs. The candidate nevertheless ran more turns
in its first minute and slowed later. Neither fixed-work candidate reproduced
that abrupt slowdown. Work-mix differences invalidate the original raw turn
comparison, but do not establish the cause of its late slowdown. The original
capture lacks per-operation time samples; concurrent fork contention and host
flush variability remain unproven explanations. Keep an instrumented mixed
operational soak as a separate follow-up before claiming sustained parity.

Ignored evidence: `.local/throughput-diagnosis/` contains the diagnostic driver,
per-operation samples, exact-work checks and comparison summary.
Separately, the rebased `7120b48` passed all 187 Rust tests, a release build,
and three focused Python checks for routing-token persistence and compaction
budgets. These are post-rebase correctness checks, not performance measurements.

### Instrumented operational follow-up

On 2026-09-26, the same host ran the timed 192-bot soak for three minutes
per build, baseline first. The baseline was the saved `15d629c` binary above;
the current build was `7120b48`, SHA-256
`438c5734a02f86b42f260c8d2c278494d8768d6d1b280c590d42eebe30ccfbdc`.
An isolated observer recorded the existing per-operation store counters,
daemon CPU, command latencies and driver phases. Neither runtime was
instrumented or given a weaker durability policy. Unlike the fixed-work
diagnostic, this exercised concurrent historical forks/deletion, retention,
slow readers, compaction, cancellation, replay and crash recovery.

| Observation | Baseline | Current |
| --- | ---: | ---: |
| Turns drained | 8,380 | 11,314 |
| Unexpected failures / replay mismatches / unfinished turns | 0 / 0 / 0 | 0 / 0 / 0 |
| Deliberate interruptions | 6 | 6 |
| Compactions | 21 | 43 |
| Historical forks / deletions | 2 / 2 | 2 / 2 |
| Turn p50 / p95 | 298 / 3,062 ms | 176 / 3,040 ms |
| Sampled peak daemon RSS | 32.08 MiB | 29.03 MiB |
| Final database / WAL | 53.12 / 4.15 MiB | 62.34 / 4.16 MiB |
| Restarted interrupted turns | 16 | 16 |

Both recovered with 176 completed and 16 interrupted bot states. No follower
disconnect was observed; this does not establish whether buffered slow readers
had already been disconnected server-side. The larger current turn count and
smaller peak RSS are operational observations, not matched-work throughput or
memory claims. There was only one timed run per build, in one order, and work
selection still depends on completion timing. Three minutes does not establish
long-term memory or store-growth bounds.

Neither run reproduced the earlier abrupt slowdown. Baseline fork commands
took 6–9 ms and deletion 37–50 ms; current fork commands took 6–13 ms and
deletion 21–25 ms. These calls did not produce a multi-second stall in these
runs. Commits accounted for about 83% / 80% of cumulative store execution.
The driver spent 178.7 / 158.3 seconds waiting on submit replies: it submits
sequentially over one connection. Batching concurrent admissions therefore
needs its own measurement; this soak alone cannot validate that benefit.

That separate diagnostic opened 32 client connections, submitted simultaneously,
and gated provider completions until every admission was acknowledged. On
`7120b48`, a captured repeat series completed one warmup and eleven measured
runs. Median time to all admission replies was 284.8 ms, median daemon CPU
was 72.8 ms, and every run recorded 32 `begin` jobs and 34 commit groups in
the admission interval. Median commit execution was 239 ms. These counters
also include preparation jobs for the admitted turns; commit groups include
read-only groups. The steadily increasing reply latencies agree with the
service's serial dispatch path. This identifies a batching opportunity, not
the size of an implemented improvement.

**Unresolved diagnostic failure:** an earlier admission attempt lost a
connection after its warmup. Its database contains three terminal
`storage_error` outcomes and two running turns. That attempt discarded daemon
stderr, and that build mapped SQLite failures to `storage_error` without
retaining their underlying codes. Sixteen subsequent runs with stderr capture
completed successfully and emitted no daemon error. The failure is excluded
from timing summaries, but remains open as a correctness concern. After the
runs, the host reported only about 2.7 GiB available; no space measurement or
SQLite error code was captured at the failure, so disk pressure is a possible
factor, not an established cause.

Before changing admission concurrency, preserve safe SQLite error codes at
the failure boundary and resolve or reproduce this failure. Then measure a
bounded batch of queued admissions, with no batching delay for a lone caller,
per-request rollback, capacity reserved only for fresh running turns, and
same-bot ordering. Acknowledgements and provider execution must remain after
commit. Keep the original unexplained soak slowdown distinct from this new
storage failure.

Ignored evidence is under `.local/throughput-diagnosis/`: `operational-before`,
`operational-current`, their command/phase traces and summary, and the
`admission-current`, `admission-captured` and `admission-repeat` probe series.

### SQLite failure diagnostics

On 2026-09-26, the diagnostic change on `7120b48` retained numeric SQLite
primary and extended codes in `storage_error` details. It excludes engine
messages, SQL, paths and parameter names. Begin/commit failures preserve their
codes for every affected caller; a statement that rolls back its whole group
supplies the original code instead of the subsequent missing-transaction error.
Successful jobs retain the same grouping and publication boundaries, with no
new queries or diagnostic allocations on success. Admission batching is unchanged.

Regression tests exercised deferred foreign-key failure at commit, automatic
transaction rollback, group recovery and removal of sensitive diagnostics.
The accounting fixture verified identical error details in live and replayed
terminal events. All 189 Rust tests passed; the final diagnostic cases, strict
all-targets Clippy and the focused Python fixture also passed.

The 32-client gated admission probe now captures free space at startup,
creation, admission and completion, plus failure state and daemon stderr.
All 97 fresh-daemon runs passed: 16 baseline runs and 81 diagnostic-build runs,
3,104 completed turns total. No storage error or daemon stderr was observed.
Available space ranged from about 2.2 to 1.9 GiB during these probes; there is
still no space measurement from the original failure. It remains unresolved,
not fixed by adding diagnostics.

Two reversed-order admission pairs used eight runs per build per pair, dropping
each cell's first run as warmup. Median admission wall time was 250.5 to 290.2 ms
in pair A and 273.1 to 277.2 ms in pair B. Median daemon CPU was 65.4 to 72.8 ms
and 70.1 to 71.7 ms respectively. These short results do not establish parity.
The additional 65 candidate runs, including one warmup, had medians of 279.7 ms
wall and 71.2 ms daemon CPU.

A larger fixed-work check then ran baseline/candidate/candidate/baseline,
sequentially with no concurrent builds or tests. Each run performed 1,152
primary turns across 192 bots plus six historical-fork turns, 1,766 provider
requests and 64 expected retries. Every run completed without errors and had
identical per-bot work counts and logical digest
`2005388ee4e14cfe90e303dac0f4483964db84ed043a6e79c350a5075317ab20`.
Wall and daemon CPU below cover primary work, excluding creation and the later
fork phase. RSS is the peak of periodic samples.

| Fixed-work metric | Baseline A | Diagnostic A | Baseline B | Diagnostic B |
| --- | ---: | ---: | ---: | ---: |
| Elapsed | 19.85 s | 19.93 s | 19.27 s | 19.16 s |
| Daemon CPU | 4.034 s | 4.091 s | 4.210 s | 4.167 s |
| Sampled peak RSS | 25.88 MiB | 24.70 MiB | 25.38 MiB | 24.53 MiB |
| Commit execution | 14.74 s | 15.61 s | 13.96 s | 13.87 s |

Elapsed differences were +0.4% and -0.6%; CPU differences were +1.4% and -1.0%.
This screen found no material regression; two pairs do not prove a speedup or
sustained parity. It exercised no compaction, cancellation, crash recovery or
slow-reader pressure. The original operational slowdown and intermittent
storage failure remain separate open investigations.

The baseline binary SHA-256 is
`438c5734a02f86b42f260c8d2c278494d8768d6d1b280c590d42eebe30ccfbdc`;
the diagnostic binary is
`05d13ff8b530e4325e2810dbed19f0bb7b642581f5a50342b67cf0dc2b74f8ad`.
Ignored evidence under `.local/sqlite-diagnostics/` includes both binaries,
test logs, the admission driver and captures, and all four `mixed-*` results.

### Disk-full cause and containment

On 2026-09-26 a read-only inspection of a copy of the failed attempt's store,
the probe's own records and the host's system log on the same macOS arm64
host found the likely cause: the volume ran out of space. Nothing was
changed on that host. The facts, with times relative to the attempt's first
run directory:

- The volume had been in macOS's very-low-disk state for about ten minutes,
  with roughly 140–250 MB free. At +2.165 s the system log records another
  process's SQLite WAL write failing with `ENOSPC`, the only one that hour,
  22 ms after the commit that recorded the three `storage_error` completions.
  Free space was back near 3 GB by +11.7 s; what freed it was not identified.
  The captured and repeat series ran later, with about 2.9 GB free.
- The store copy passed `integrity_check`. Its WAL holds 39 valid commits,
  six uncommitted frames of the next group (the fifth turn's completion), and
  the 24-byte header of a seventh frame whose data was never written. That
  cut matches SQLite's frame append failing on the data write as the WAL grew.
  A process kill would have to land in the same microsecond window to leave it.
- Commit 38 admitted the fifth turn and recorded the other three turns'
  failures. Commit 39 changed nothing logically but rewrote 16 pages that
  admissions touch with unchanged contents, consistent with admission jobs
  rolling back to their savepoints inside a group that still committed. That
  is an inference from page contents.
- Only one measured run's store was affected; 27 of its 32 submissions never
  committed. The probe saw `runtime exited before expected response`. On that
  build a completion that failed to commit returned an error through the
  service loop, and the daemon exited, closing every connection. Stderr went
  to `/dev/null` and the exit status was not recorded.

Two code paths turn a full disk into that pattern. Both were reproduced on a
Linux container, on this branch before the changes below (`8724f22`), with an
`LD_PRELOAD` shim that makes writes fail with `ENOSPC` while a flag file
exists. One mode refuses only writes that would grow a regular file, like a
full volume; the other refuses every regular-file write. Each run used 32
socket clients submitting at once to a gated synthetic provider.

- Group commit runs each job in a savepoint. SQLite keeps the pages a
  savepoint changes so it can roll back alone, and past 64 KiB it spills them
  to a temporary file. Every admission that starts a turn crossed that line.
  Traced opens counted one temporary file per such admission, 8 of 8, and none
  on the build before group commit, `2d03ac2`. With growth refused, all 32
  admissions failed with `storage_error: sqlite_primary=13 sqlite_extended=13`
  (`SQLITE_FULL`), and every refused write was to those temporary files.
- With every write refused for 0.5 s as the held replies were released, the
  daemon exited with status 1 and `agent: storage_error: sqlite_primary=13
  sqlite_extended=13`. All 32 turns were left `running`, and the next start
  ended them `interrupted` with `process_interrupted`, discarding replies the
  provider had already sent. The store passed `integrity_check`.

Changes:

- The writer sets `temp_store=MEMORY`. A job's savepoint journal stays in
  memory and is freed when the job ends, bounded by the pages one job
  changes. Refused growth now fails admissions only at the COMMIT's WAL
  append, still as `SQLITE_FULL`. No temporary files were opened.
- A completion that fails to commit is submitted again, with backoff from
  10 ms to one second, while its bot stays durably busy. Only shutdown stops
  the retries; the turn is then left for the next start, and the daemon exits
  with the error after draining the other completions. An interrupt during
  the retries ends the turn as interrupted. A queued turn the store cannot
  start stays ready, and a parked turn it cannot resume stays parked; each
  is tried again with the same backoff.
- `stats` counts jobs answered `storage_error` per operation and in total,
  so a refusal is visible without the daemon's stderr.

On the changed build, the same 0.5 s refusal left the daemon running. All 32
turns ended `failed` with `storage_error` and `sqlite_primary=13`, delivered
as terminal events. Each completion was refused six times in that half
second, counted as 192 `finish` storage errors in `stats`, and committed on
the first retry after writes were accepted; three runs gave the same counts. Their replies were still lost: the jobs that append a reply are
not retried, so a turn whose reply cannot be stored fails. Integrity checks
passed. A rerun later on 2026-09-26 on builds of clean checkouts, three runs
each, gave the same results: `8724f22` exited with status 1 and left all 32
turns `running`, while `4260673` and `095ff68`, where these changes merged,
kept running and ended all 32 `failed`, with 192 `finish` storage errors.

Sequential admission cost, 256 bots each receiving one held turn, eight
alternating runs per build, native container sync. The baseline is
`8724f22` (binary `562e12ca…`); the candidate is the same checkout with only
`PRAGMA temp_store=MEMORY` added (binary `e970f6ad…`), the line `4260673`
landed. Both were built from clean checkouts:

| Median per admission (range) | `8724f22` | `temp_store=MEMORY` |
| --- | ---: | ---: |
| `begin` job execution | 416 µs (328–492) | 184 µs (160–227) |
| Submit round trip | 1.43 ms (1.31–1.58) | 1.28 ms (1.21–1.45) |
| Daemon CPU | 1.07 ms (0.98–1.17) | 0.98 ms (0.86–1.17) |
| Daemon RSS after admission | 27.2 MiB | 27.2 MiB |

Only the `begin` ranges do not overlap. An earlier run the same morning gave
451 against 164 µs and 1.45 against 1.26 ms, but its baseline binary does
not match a rebuild of `8724f22`, so it is superseded.

These come from one Linux container. Creating a temporary file costs more on
some filesystems, so macOS needs its own measurement. The per-group counter
change measured flat in a 320,000-job no-op microbenchmark: median
2.66 versus 2.57 µs per job, with overlapping ranges.

A review asked whether an in-memory journal lets one retention job hold a
turn's artifacts in memory. It does not hold them: a freed large value's
overflow pages are not journaled. One completion pruning 16, 64 and 160
turns of one near-1 MiB artifact each (14, 57 and 142 MiB stored) raised the
daemon's peak RSS by 3.0–3.3, 3.3–3.7 and 3.3–4.0 MiB, with or without the
journal in memory (one or two runs each, same container). What the journal holds is every table and
index page the job rewrites: pruning 5,000 extra 300-byte event rows raised
the peak by 4.8 MiB in memory against 3.0 MiB spilling to a file, one run
each. Since
completion retention used to prune a whole backlog in one job, it now removes
one piece of at most four turns per completion, like explicit pruning. A
build that raised SQLite's spill threshold to 1 MiB instead answered that
5,000-row prune with `SQLITE_FULL` on a disk with 26 GB free, cause not
found, so it was dropped.

Still unproven: the SQLite codes of the original failure, since that build
kept none; which operation failed first for the three failed turns; and
whether the host's disk was at zero at exactly those instants. The
reproduction injects the error. A run on a nearly full disk image on macOS
would settle the platform question.

### Admission window

Observed 2026-09-26 on a Linux x86_64 container (4 vCPUs), Rust 1.98.0,
bundled SQLite. Baseline is `4260673`, this branch before the window (binary
`a7e5561e…`); the candidate, `3b6dd53`, queues up to 32 admissions at once
(binary `738cba82…`). Rebuilding both commits from clean checkouts later the
same day reproduced both binaries byte for byte. The window-size builds are
the candidate with only the constant changed. Slow storage uses the same `fsync` delay shim as
[group commit](#group-commit).

Before, the service awaited each `create` and `submit` commit before it read
the next request, so admissions never shared a sync with each other; the
[concurrent probe](#instrumented-operational-follow-up) saw replies arrive one
commit apart. `bench.admission_burst` with 32 bots, builds alternating,
medians of ten measured runs at native sync and eight at 2 ms:

| Per phase | Serial, native | Window, native | Serial, 2 ms | Window, 2 ms |
| --- | ---: | ---: | ---: | ---: |
| 32 submissions at once, last reply | 47.1 ms | 5.3 ms | 131.1 ms | 7.9 ms |
| Median reply | 19.6 ms | 5.0 ms | 57.9 ms | 7.6 ms |
| Daemon CPU | 36.6 ms | 13.4 ms | 43.6 ms | 13.8 ms |
| Write groups | 37 | 4 | 35 | 4.5 |
| 32 creations at once, last reply | 21.2 ms | 4.3 ms | 105.7 ms | 6.6 ms |
| Daemon CPU | 12.2 ms | 3.5 ms | 20.8 ms | 3.9 ms |
| One submission alone, median / p99 | 1.67 / 2.97 ms | 1.61 / 3.72 ms | 6.46 / 12.80 ms | 6.52 / 13.04 ms |

The burst rows' ranges do not overlap between builds. A submission that
arrives alone is not delayed: its median, its daemon CPU, and its p99 (the
slowest of 32 samples per run) vary within the same range in both builds.
A phase ends once its turns have reached the model, for CPU and store work
alike, so both count every submitted turn's start-up wherever it falls:
groups count 128 write jobs for 32 submissions, each admission and its
turn's three start-up jobs. The bench leaves out its own closing `stats`
request, which is a storage job too.

An earlier run ended CPU at the last reply and counted the closing `stats`
job. The windowed build starts its turns only as it replies, so that
boundary left out most of their start-up and credited the window with a
fivefold CPU saving on submissions (27.6 against 5.2 ms). Counted to the
same end, the saving is about threefold: 2.7 times at native sync and 3.2
at 2 ms. That run's container was quieter: its burst took 37.3 and 5.2 ms,
and a lone submission 1.25 ms.

Window sizes, same bench, eight runs at native sync and six at 2 ms:

| Window | Native: last reply / median | Groups | 2 ms: last reply / median | Daemon CPU at 2 ms |
| --- | ---: | ---: | ---: | ---: |
| Serial | 45.7 / 16.4 ms | 37 | 126.8 / 57.0 ms | 45.1 ms |
| 1 | 48.1 / 15.9 ms | 38 | 122.9 / 56.4 ms | 44.1 ms |
| 4 | 16.0 / 6.5 ms | 12 | 35.1 / 18.0 ms | 22.0 ms |
| 8 | 9.7 / 4.7 ms | 7 | 18.8 / 9.2 ms | 17.6 ms |
| 16 | 6.7 / 3.7 ms | 5.5 | 12.2 / 5.7 ms | 14.7 ms |
| 32 | 5.4 / 4.8 ms | 4 | 7.1 / 6.6 ms | 16.3 ms |

A window of 16 answers half the burst after the first commit, so its median
reply is the lowest; 32 answers the whole burst soonest, and its lead grows
as syncs slow down. From 8 up, daemon CPU ranges overlap at both sync
speeds; what remains is mostly the turns' own start-up. 32 also equals the
storage worker's group limit and queue, so one full window fills one group.
The default is 32.

Sustained load, the group-commit screen above (64 bots resubmitting as each
turn finishes, 200 ms model replies, 10 s measured), alternating pairs:

| Injected sync | Serial turns/s | Window turns/s | Serial p50 / p95 ms | Window p50 / p95 ms | Jobs per commit |
| --- | ---: | ---: | ---: | ---: | ---: |
| none | 305.6, 306.9 | 304.5, 306.0 | 208 / 219, 208 / 214 | 210 / 219, 209 / 216 | 2.8 → 3.9 |
| 2 ms | 182.1, 185.1 | 266.0, 266.4 | 352 / 390, 342 / 386 | 237 / 267, 237 / 268 | 5.4 → 8.0 |
| 10 ms | 56.9, 55.7 | 132.9, 129.7 | 1,113 / 1,252, 1,126 / 1,401 | 465 / 665, 493 / 674 | 5.2 → 12.4 |

The serial baseline here runs 56 turns/s at 10 ms, not group commit's 37,
because completions have since moved to the turn tasks. With no injected
delay both stay at the model's ceiling of 320.

Memory: idle RSS was 17.8 MiB for both, and after 32 one-at-a-time
submissions 19.2 and 19.3 MiB with overlapping ranges. After the burst
phases RSS was 20.5 MiB serial and 20.8 MiB windowed, ranges not
overlapping. Up to 32 admissions and their replies now live at once; what
holds the extra 0.3 MiB was not isolated.

A creation's reply repeats its instructions and compaction instructions,
64 KiB each at most. In a unit test without the check below, 32 such
replies sent back to back overflowed a session's 2 MiB output queue
(`output_lagged`), which closes a socket session after its bots were
created. An admission now waits when its session's queue could not take
its reply, and its event once for each way the session follows the bot,
with those already promised to that session. With both texts at 64 KiB, 13
share a window on a session that follows none of the bots, 11 on one that
follows them one way, and 9 on one that follows them both by name and
through `*`. On the burst above, where replies are small, the check changed
nothing measurable: five runs each, last reply 5.11 ms before and 5.14 ms
after for submissions, 4.41 and 4.29 ms for creations.

Ordering tests cover a shared commit answered in request order, a retry and
busy work queued behind the admission they depend on, the active limit with
a promised slot that goes unused, a lost group commit that starts nothing
and frees its slots, an interrupt behind the admission it names, large
creations that must fit their session's output queue, and four clients
sending the same submission at once. Two Python tests hold nine admissions
uncommitted behind one slow store job: a `shutdown` request queued behind
them is answered after all nine, and a SIGTERM that finds them queued still
answers each; in both, every started turn parks for the next start and the
daemon exits cleanly. All of this is one
Linux container with an injected sync delay; macOS, where a flush costs
about 5.4 ms, is not measured. The burst uses one connection; many clients
arrive interleaved, which the Python test exercises but no timing does.

## Tool-result elision

Store costs of [tool-result elision](RUST_PROTOTYPE.md#tool-result-elision),
measured 2026-09-26 in a Linux cloud container with release builds of the
branch and its base `afdd633`, run alternately, five runs each. The fixture is
synthetic: one bot, one turn of 600 shell rounds, each result 600 short lines
(about 12.5 KiB), so 1,201 transcript rows and 7.5 MB of items in a
file-backed store. Medians:

| Operation | Base | Branch |
| --- | ---: | ---: |
| Record a tool result (`tool_finish`, with commit) | 0.45 to 0.5 ms | 0.45 to 0.5 ms |
| Window over the whole turn, nothing elided | 2.9 ms | 3.2 ms |
| Window, results elided | n/a | 3.2 ms |
| Read the window's items | 3.8 ms (7.5 MB) | 2.5 to 3.0 ms (2.46 MB) |
| Plan the floor (reader) | n/a | 3 ms |
| Move the floor (writer, with commit) | n/a | 0.8 to 1.1 ms |
| Current-turn bytes for admission (`turn_usage`), results elided | n/a | 3 µs |

Run-to-run spread was about 15%, so the window difference is not resolved at
this sample size. Recording a result now also builds and stores its stub,
inside the same transaction. Two earlier layouts were measured and rejected:
computing savings from stub lengths inside the window walk cost about 30%,
and joining stubs into every item read about 15%; the node savings column
and a stub probe only for ids at or below the floor replaced them. A third
summed savings with a walk wherever a span's bytes as sent were needed; the
cumulative savings column made those one subtraction, and three reruns of
the fixture with it matched the table above.

Every window walk reads through the item overflow pages because the metadata
columns follow the `item` BLOB. A covering index on the walk's columns, used
with `INDEXED BY` because the planner does not choose it, cut the same walk in
a Python `sqlite3` probe of the fixture store from 4.0 to 1.45 ms. That is a
separate change, to be measured in the daemon first.

Behavior is covered by `tests/test_elision.py` against scripted providers: a
turn of 24 rounds of about 12 KiB each completes within a 64 KiB budget with
every request under it, the newest result is never a stub, `read` returns an
elided result, and a historical fork binds the floor at its checkpoint; two
turns of ten such rounds in 32 KiB compact once, with the summarizer reading
the first turn's stubs (without that, the stored span exceeded the budget
and no summary was attempted); a turn that overflows while large answered
results are still inside the keep target stubs them and completes (it
ended with `context_limit` when the forced move kept that target); a bot
without `read` never elides; on the Anthropic family, thinking stays bound
under prefix enforcement across floor moves. A store test pages a result
of one 80 KB line back whole in pieces. No live provider run was made for
this change.

`read` of `result/NODE` checks that the result is on the bot's lineage by
walking parents from the head. The walk read each node's `depth`, which
follows the item BLOB, so it paged through large results. Counting steps
instead reads only `parent`. In a Python `sqlite3` probe on 2026-09-26 (one
chain of 20,000 nodes, every other one a 12 KB result, warm cache, medians
of seven), a check 1,000 nodes back took 1.9 ms before and 1.0 ms after, and
10,000 back 22 and 9.7 ms. A turn now checks each result once; its later
pages skip the walk.

### Cuts inside a turn

Store costs of [cuts inside a turn](RUST_PROTOTYPE.md#cuts-inside-a-turn),
measured 2026-09-26 in the same container with release builds of the branch
and its base `e1068c1`, run alternately, two runs each. The fixture is the
600-round store above, elided with a 1 MiB tail, planned with a 512 KiB keep
target in a 4 MiB envelope, both as one turn and as 600 turns of one round.

| Operation | Base | Branch |
| --- | ---: | ---: |
| Plan, one turn (1,201 rows) | 3.2 to 3.6 ms, no cut found | 3.2 to 3.5 ms, cut inside the turn (1,117 rows summarized) |
| Plan, 600 turns (2,400 rows) | 4.6 to 4.8 ms | 4.6 to 4.9 ms |
| Record the compaction (writer, with commit) | 1.5 to 1.6 ms | 1.2 to 2.5 ms, one turn; 1.2 to 1.6 ms, 600 turns |
| Window after the compaction | 147 to 168 µs, 600 turns | 86 to 90 µs, one turn; 135 to 174 µs, 600 turns |

Planning walks the same rows either way; telling a round start from other
items reads only the items at the candidate boundary, so the one-turn plan
costs what the base spent finding no cut. The walk's cost is the item
overflow pages noted above.

Behavior is covered by `tests/test_turn_compaction.py`: one turn of 40
rounds of about 11 KiB in a 24 KiB budget compacts at least three times
inside the turn, runs each tool call once, keeps its prompt as the pinned
item of every compaction, pairs every call with its result in every
request, and finishes; on the Anthropic family with prefix-bound thinking
enforced, a 30-round turn crosses at least two cuts with no binding error.
Store contract tests cover the cut, the pinned prompt, the context note and
summary header, a second cut in the same turn, a later cut that covers the
turn whole, a historical fork from inside the split turn, and the schema 30
migration. No live provider run was made for this change.

Catch-up through an oversized turn, measured 2026-09-26 the same way
against base `0280bca`, three alternating runs of 50 walks each. The
fixture is the same 600 rounds without elision (7.5 MB), with a running
turn, walked in pieces of 1,024 nodes toward a 1 MiB step:

| Operation | Base | Branch |
| --- | ---: | ---: |
| Walk, one turn | 2.8 to 3.0 ms, then `compaction_span_limit` | 2.9 to 3.2 ms, then a step of 175 items ending at a round |
| Walk, 600 turns | 3.9 to 4.7 ms | 3.7 to 4.1 ms |
| Choose the step | 66 to 76 µs, one turn; 95 to 120 µs, 600 turns | 102 to 113 µs, one turn; 87 to 105 µs, 600 turns |

The walk needs the depth of the newest prompt to tell the newest turn's
rounds apart. Taking it from the running turn's prompt keeps the walk's
output to the rows inside the budget; a first version that let every
prompt leave SQLite made the 600-turn walk about 8% slower. Without a
running turn, prompts leave SQLite only until the newest is found.
Choosing a step reads two items at each candidate end, newest first, and
stops at the first round start. Behavior is covered by the store contract
tests `catch_up_through_a_turn_larger_than_the_budget_cuts_at_its_rounds`
and `catch_up_cuts_a_finished_turn_larger_than_the_budget_at_its_rounds`
and by `test_a_round_that_overflows_before_compaction_is_due_forces_a_summary`,
which fails on the base with `context_limit`.

## Full-flush bisect

2026-09-27, local macOS arm64, release builds, the 32-agent socket echo screen
with all five tool schemas. HEAD `1eb4414` against `c585c16`, two alternating
pairs of three measured runs, showed daemon CPU 0.369 / 0.596 s and 0.343 /
0.630 s (baseline / HEAD), turn p95 632 / 676 and 617 / 674 ms, peak RSS
18.9 / 19.7 and 18.7 / 19.6 MiB, ranges not overlapping. One screen of two
measured runs per commit across the range:

| Build | Daemon CPU s, median (range) | Turn p95 ms | Peak RSS MiB |
| --- | ---: | ---: | ---: |
| `2d03ac2`, before group commit | 0.343 (0.341–0.346) | 612.0 | 18.84 |
| `690dd2f`, group commit and macOS full flush | 0.757 (0.741–0.774) | 682.0 | 18.76 |
| `7120b48`, batched completions | 0.729 (0.726–0.731) | 675.0 | 18.74 |
| `095ff68`, admission batching | 0.637 (0.628–0.647) | 670.3 | 18.91 |
| `ddf3f8b`, within-turn compaction | 0.582 (0.572–0.592) | 675.1 | 19.28 |
| `fe270dd`, tool approval | 0.604 (0.599–0.608) | 673.4 | 19.42 |
| HEAD with `fullfsync` and `checkpoint_fullfsync` off | 0.364 (0.360–0.368) | 614.0 | 19.84 |

The step is the one commit that turned on `PRAGMA fullfsync`, and turning the
flush off at HEAD returns CPU and tail to the pre-group-commit figures, so
group commit and everything after it are neutral or better on this path and
the whole regression is `F_FULLFSYNC` on every commit: about 2.8 ms of CPU and
60 ms of tail per turn at this load, where a group holds one job. The
evidence page had recorded the flush as an accepted 30 ms per idle turn; the
CPU was not measured because this screen was not run on that commit.

Resolution: `fullfsync` off, `checkpoint_fullfsync` on. An answered commit
still survives a daemon crash (`synchronous=FULL`). On macOS, an OS crash,
including a kernel panic, or power loss can lose acknowledged commits still
in the drive's cache; see [Apple's fsync documentation](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/fsync.2.html).
Checkpoints retain full flushing to preserve WAL/database write ordering and
database consistency. They do not provide that durability guarantee for
subsequent commits. The benchmark measures cost, not OS-crash or power-loss
recovery.

The same screen with the change, two alternating pairs of three measured
runs against `1eb4414`, on a noisier host than the bisect (the baseline
binary itself measured 0.43 to 0.45 s here against 0.60 earlier the same
day):

| Pair | Daemon CPU s, before / after | Turn p95 ms | Peak RSS MiB |
| --- | ---: | ---: | ---: |
| 1 | 0.453 (0.428–0.480) / 0.330 (0.327–0.342) | 640.9 / 602.2 | 19.75 / 20.66 |
| 2 | 0.428 (0.398–0.431) / 0.446 (0.330–0.471) | 637.6 / 612.8 | 19.61 / 20.52 |

Tail latency fell about 30 ms in both pairs. CPU fell in the first pair and
split in the second, where two of the three post-change runs were high, so
the CPU recovery rests on the bisect's cleaner rows above rather than on
this pair. Peak RSS is about 0.9 MiB higher with the flush off in both
pairs and in the bisect's last row; not isolated, and small against the
daemon's 20 MiB. Validation: 121 Rust tests, 366 Python tests with 23
opt-in skips, strict Clippy and formatting.

## Per-bot settings finish cost

Per-bot settings move ten agent limits from daemon flags into each bot's
record. A finishing turn now reads its bot's `retain_turns` inside the
finishing commit, one primary-key lookup, and each turn reads its settings
from the bot record it already loads. This screen checks that the finish
path did not get slower.

Method: `bench.completion_burst --bots 32 --repeat 5` (see
[Completion burst](#completion-burst)), the bench at `7a66687`, run against
release builds of `2df257c` (main, daemon flags) and `7a66687` (per-bot
settings). Three rounds of one fresh-store invocation per build, main first
in rounds 1 and 3 and second in round 2; each invocation has one excluded
warmup and five measured runs, so 15 runs a build. The bots take the default
settings. Every run completed all 32 turns. Linux x86_64 container,
2026-09-27; psutil was not installed, so daemon CPU came from a local
`/proc` reader with 10 ms clock ticks.

| Build | Release-to-terminal p50 | p99 | p99 range | Finish store time | Daemon CPU |
| --- | ---: | ---: | ---: | ---: | ---: |
| `2df257c`, daemon flags | 12.03 ms | 12.21 ms | 11.00–22.01 ms | 4 ms | 10 or 20 ms |
| `7a66687`, per-bot settings | 11.90 ms | 12.24 ms | 11.10–19.09 ms | 4 ms | 10 or 20 ms |

Cells are medians over the 15 runs. Finish store time is the growth in the
`finish` operation's `ran_ms` in `stats` over a run, the 32 finish jobs' run
time summed. The two builds are equal within noise on tail and finish time.
CPU is below the reader's resolution: main read one tick in 7 runs, two in 7
and none in 1; per-bot settings read one tick in 6 runs and two in 9. So this
screen neither shows nor rules out a CPU difference. It measures bots on the
defaults; a bot with its own model-call settings also clones the provider for
its calls, which this screen does not cover.

## Keyed creation cost

A creation may carry a `request_id`, stored with the bot, so a resend gets
the bot it made. The key is compared in the lookup `create` already made to
refuse a taken name, so an unkeyed creation should cost what it did, and a
keyed one only the stored request. This screen checks that.

Method: a local script over the `bench.admission_burst` helpers writes 64
`create` requests at once on one connection to a fresh store, against the
synthetic model, and reads daemon CPU from per-thread scheduler time. A
keyed run then resends the same 64. Release builds of `b7bdfe4` (main) and
`e1b631d` (this change, merged with that main, clean tree), 21 rounds of the
three cases in the same order, the first round excluded. Linux x86_64
container, 2026-10-09. A keyed creation to a free name here also makes the
`deleted_bots` lookup that refuses a deleted bot's key.

| Build and requests | Daemon CPU per 64 (IQR) | Reply p50 | Last reply |
| --- | ---: | ---: | ---: |
| `b7bdfe4`, unkeyed | 12.28 ms (10.83–13.64) | 6.80 ms | 12.19 ms |
| `e1b631d`, unkeyed | 10.64 ms (10.02–12.48) | 6.56 ms | 11.32 ms |
| `e1b631d`, keyed | 10.87 ms (10.24–12.99) | 6.04 ms | 11.21 ms |
| `e1b631d`, keyed resend | 5.87 ms (5.54–6.47) | 3.40 ms | 5.63 ms |

Cells are medians of 20 rounds. The three creating cases are within each
other's interquartile range; a resend writes no bot or event and costs about
half a creation. An unkeyed creation builds no stored request: an earlier
build of this change that built it for every creation measured 10.81 ms
unkeyed against 10.25 ms on main in a run of the same size, inside the same
spread. macOS is not measured.

## Answered declared tools

A declared tool may wait for its client's answer (protocol 20). A call holds
live for up to 250 ms and then parks like `wait`. This screen measures what
an answered call costs a turn, compared with the same call to a tool whose
result is fixed. It also checks that fixed declared tools and turns that
call no tools cost what they did before.

Method: [`bench.approval_overhead`](../bench/approval_overhead.py) with
`--arms declared,answered,answered_parked --turns 200 --rounds 3`. One bot
runs 200 turns. Each turn makes one call to a declared tool with no
parameters, then replies. The arms are:

- `declared`: the tool has a fixed result.
- `answered`: this client answers as soon as `tool_started` names the tag,
  so the call is answered within the hold.
- `answered_parked`: the same, but with `approval_hold_ms` 0. The client
  answers after `turn_waiting`.

`--before` runs the `declared` arm on main (`cf8cf65`). `--fsync` makes a
separate pass that counts fsync calls under strace. The completion and
lifecycle screens run on the same two builds:

- `bench.completion_burst --bots 32 --repeat 5`
- `bench.lifecycle --agents 32 --mode echo --tools echo --repeat 5`

Environment: Linux x86_64 container, 4 vCPUs, 2026-10-28.

| Build and arm | Submit to finish p50 | p99 | Daemon CPU | Store time | Commits | fsync | Events |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main, `declared` | 10.20 ms | 15.29 ms | 7.55 ms | 7.22 ms | 11 | 6.26 | 1045 B |
| this, `declared` | 9.83 ms | 16.15 ms | 7.60 ms | 7.30 ms | 11 | 6.26 | 1045 B |
| this, `answered` | 10.43 ms | 19.71 ms | 8.10 ms | 7.72 ms | 14 | 6.27 | 1094 B |
| this, `answered_parked` | 12.95 ms | 19.04 ms | 9.85 ms | 9.59 ms | 19 | 9.33 | 1310 B |

All cells are per turn. Cells other than fsync are medians of three runs. The
client sends a 98-byte `tool_result` per turn.

A fixed declared tool costs the same as before. An answer within the hold
adds 0.2–0.6 ms at p50 and no fsync. Its three extra commits are empty
storage-worker rounds:

- the first `answer_take`, which finds no answer;
- the `tool_result`, which holds the answer in live state;
- the second `answer_take`, which takes the answer.

The answer is written with the call's result. A parked call adds about
2.8 ms and three fsyncs: the park, the stored answer, and the resume.

32-bot completion burst, release to terminal p50 (median of five runs, range
in brackets):

- main: 13.3 ms (12.2–15.0)
- this change: 12.1 ms (11.8–16.4)

32-bot echo lifecycle, medians of five runs:

| Build | Turn p50 | Turn p99 | Restart ready | Peak RSS |
| --- | ---: | ---: | ---: | ---: |
| main | 578.3 ms | 589.3 ms | 245 ms | 22.6 MiB |
| this change | 578.6 ms | 588.5 ms | 235 ms | 22.4 MiB |

Both screens are within noise. A store at rest is 12 KiB larger: three pages
for the `answers` table and its two indexes. In both builds the retained
store bytes are bimodal, about 1.4 MiB or about 5.5 MiB, depending on
whether the WAL had been checkpointed when the run ended. Answers that come
from another process over the socket are not measured, and neither is
macOS.

## Re-measurement since September, and the statement cache

George asked on 2026-10-28 that the daemon stay fast and light as features
land. Four release builds ran the same screens alternately on one Linux
x86_64 container that day, synthetic provider, no spend: `0a6f2b2` (0.1.3,
Sep 29), `1424ca7` (Oct 11), `0fb51fc` (0.4.1) and `c16210c` (main).
`bench.footprint` is new: one stdio daemon, 1000 bots created in pipelined
batches of 64, then one text turn each, RSS read a second after each phase.

| Measure | Sep 29 | Oct 11 | 0.4.1 | main |
| --- | ---: | ---: | ---: | ---: |
| Idle RSS, MiB | 16.81 | 17.23 | 17.22 | 17.36 |
| Per idle bot, KiB | 1.12 | 1.05 | 1.13 | 1.06 |
| RSS after 1000 turns, MiB | 24.75 | 25.33 | 26.65 | 25.82 |
| CPU per text turn, ms | 1.53 | 1.59 | 1.75 | 1.61 |
| 32-bot socket echo, peak RSS MiB | 21.75 | 22.70 | 23.12 | 23.05 |
| 32-bot socket echo, CPU s | 1.275 | 1.38 | 1.37 | 1.54 |
| 32-bot socket echo, turn p95 ms | 594 | 598 | 604 | 611 |
| 32 lone submits, daemon CPU ms | 45.2 | 49.1 | 71.2 | 66.5 |
| 32 lone submits, reply p50 ms | 1.59 | 1.63 | 2.15 | 1.96 |
| 64 bots, 200 ms model, turns/s | 294 | 291 | 288 | 287 |
| Store jobs per sustained turn | 8.57 | 8.55 | 8.60 | 8.64 |

Medians of 3 (footprint), 6 (lifecycle) or 10 (admission) measured runs;
sustained throughput is two 15 s runs. Memory and store work held; the lone
submission lost a third of its speed between Oct 11 and 0.4.1.

Cause, from callgrind over `bench.admission_burst` on `1424ca7` and
`0fb51fc`: the extra instructions are in `Database::begin`, nearly all of
them `sqlite3Prepare` under rusqlite's `StatementCache::get`. rusqlite keeps
16 prepared statements per connection, and the store has 144
`prepare_cached` sites. The profile shows an admission's statements parsed
again each time, which is what the cache does once the statements in use
between two admissions outnumber it. Each connection now keeps 256.

Matched screen, `c16210c` against this branch with the cache, retry and
classification changes, two alternating rounds:

| Measure | main | branch |
| --- | ---: | ---: |
| 32 lone submits, daemon CPU ms | 72.6 | 49.0 |
| 32 lone submits, reply p50 ms | 2.28 | 1.73 |
| 32-bot socket echo, CPU s | 1.44 | 1.265 |
| 32-bot socket echo, peak RSS MiB | 23.3 | 23.8 |
| 32-bot socket echo, turn p95 ms | 604 | 596 |
| Completion burst p99 ms | 19.7 | 18.9 |
| CPU per text turn (footprint), ms | 1.68 | 1.49 |
| Idle RSS (footprint), MiB | 17.7 | 17.9 |
| RSS after 1000 turns, MiB | 26.5 | 26.6 |

The cache costs about half a MiB at the echo screen's peak and nothing
visible at idle. macOS is not measured.

A partial-overload screen (`overload.py`, local: 64 bots, 200 ms replies,
a fraction of calls refused with 529 and no `Retry-After`) shows what a
pool closed on every refusal costs: at 5 % refused, both builds fall from
about 285 to about 20 turns/s with p50 latency near 3 s. That is the pacer
behaving as designed today; whether one refusal should close the pool is
left to a pacer change.

## Sandbox (#265)

The sandbox adds work only to bots that set `sandbox`: their schema gains two
fields, a confined call builds a policy off the runtime thread, and a
confined command runs under bwrap or Seatbelt. An unsandboxed bot pays one
boolean check per call. This screen checks that the paths every bot takes
held. `cd58f3d` (main) against `fc13380` (this branch), release builds of
`-p agent-runtime --bin agent`, one Linux x86_64 container, synthetic
provider, two alternating rounds:

| Measure | main | branch |
| --- | ---: | ---: |
| Completion burst p99 ms | 12.9 | 13.7 |
| 32 lone submits, daemon CPU ms | 44.6 | 46.6 |
| 32 lone submits, reply p50 ms | 1.63 | 1.64 |
| 32 burst submits, reply p99 ms | 6.42 | 6.24 |
| CPU per text turn (footprint), ms | 1.25 | 1.32 |
| Store jobs per text turn | 7.53 | 7.53 |
| Idle RSS (footprint), MiB | 17.3 | 17.7 |
| RSS after 1000 turns, MiB | 26.3 | 27.2 |
| 32-bot socket echo, CPU s | 1.19 | 1.12 |
| 32-bot socket echo, peak RSS MiB | 23.1 | 23.5 |
| 32-bot socket echo, turn p95 ms | 615 | 603 |

Medians of 6 (completion, lifecycle), 10 (admission) or 4 (footprint)
measured runs. Latency, CPU and store work overlap between builds. Idle RSS
is about 0.4 MiB higher with ranges that do not overlap (17.09 to 17.34
against 17.59 to 17.90). `/proc/<pid>/smaps` of idle daemons puts all of it
in the executable's own mapped pages, 0.4 to 0.6 MiB more resident, with the
heap the same to the KiB: the binary is 200 KiB larger, and nothing is
allocated at startup. Sandboxed bots and macOS are not measured.

## Lone overloads back off their own call

An overload naming no delay closed the model's pool for a second, doubling
while refusals continued, so every bot on the model waited for one refused
call. Now a lone overload backs off its own call from half a second, as
Codex and the providers' SDKs retry one; the pool closes only when overloads
cluster (three within two seconds and at least a quarter of the answers) or
name a delay.

Screen, 2026-10-28, Linux x86_64 container: 64 bots resubmitting as each
turn ends, a local fixture answering after 200 ms and refusing a random
fraction of calls with 529 and no `Retry-After`; 3 s warmup, 15 s measured,
one run each. The #257 head (`f63a8f8`) against this change.

| Refused | Before: turns/s | p50 ms | p95 ms | After: turns/s | p50 ms | p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 % | 290.7 | 217 | 234 | 291.7 | 216 | 231 |
| 5 % | 20.4 | 3096 | 5140 | 256.2 | 217 | 631 |
| 50 % | 1.3 | 9324 | 16351 | 3.9 | 9179 | 17302 |

No turn failed in any run. At 50 % the clusters still close the pool: the
fixture saw 97 requests in 18 s, not a storm of retries.

Hot-path screen, 2026-10-28, same container: `main` (`9a5e785`) against this
change rebased onto it, alternating builds; `bench.footprint` three runs,
`bench.lifecycle` (socket, 32 echo bots) two runs of three,
`bench.completion_burst` and `bench.admission_burst` (32 bots) two runs of
five. Medians, ranges in brackets.

| Measure | main | This change |
| --- | ---: | ---: |
| Idle RSS, MiB | 18.62 (18.49–18.76) | 18.65 (18.61–18.77) |
| Per idle bot, KiB | 0.97 (0.97–1.06) | 1.14 (1.02–1.15) |
| After one turn each, MiB | 27.21 (26.58–27.32) | 27.73 (27.57–27.89) |
| CPU per turn, one each, ms | 1.54 (1.52–1.54) | 1.55 (1.48–1.67) |
| Lifecycle CPU, s | 1.35 (1.29–1.45) | 1.375 (1.35–1.43) |
| Lifecycle p95 turn, ms | 598 (594–602) | 595 (589–603) |
| Lifecycle peak RSS, MiB | 24.45 (24.30–24.53) | 24.49 (24.37–24.67) |
| Completion burst p99, ms | 17.5 (15.1–22.8) | 15.2 (13.5–18.8) |
| Admission burst, last submit reply, ms | 8.3 (6.7–12.3) | 9.5 (6.8–13.2) |
| Lone submit CPU, ms per 32 | 55.8 (44.6–66.2) | 49.6 (44.0–60.8) |

Every difference is inside the run-to-run range: three integers more in a
pool's state, updated under its existing lock, cost nothing measurable.

## Anthropic output reservations follow what calls wrote

Anthropic counts output tokens as they are written; `max_tokens` does not
count. A Messages call reserved `--max-output-tokens` (or 512 when unset)
against the output limit whatever its model's calls wrote, so a large cap
throttled the pool far below the provider's limit. A call now reserves the
90th percentile of the output its model's latest 32 calls wrote, at most the
`max_tokens` it sends, once eight have reported. OpenAI counts the cap, so
Responses calls reserve it as before.

Screen, 2026-10-28, Linux x86_64 container (`otpm.py`): 64 Anthropic bots
resubmitting as each turn ends, a local fixture answering after 200 ms that
keeps a continuously refilled output bucket, counts each reply's tokens when
written, refuses with 429 and `retry-after` while the bucket is spent, and
publishes `anthropic-ratelimit-output-tokens-*`. 5 s warmup, measured window
as listed. Pacer 1/5's head (`669233a`) against this change.

| Case | Window | Before: turns/s | 429s | After: turns/s | 429s |
| --- | ---: | ---: | ---: | ---: | ---: |
| 60-token replies, 60k/min, no cap set (two runs) | 30 s | 15.3, 15.3 | 19, 12 | 15.7, 15.2 | 21, 21 |
| 60-token replies, 60k/min, cap 16,000 | 15 s | 4.5 | 0 | 19.3 | 1 |
| 2,000-token replies, 600k/min, no cap set | 30 s | 4.3 | 5 | 4.3 | 4 |

The provider allows 16.7 and 5 turns/s in these cases. With a cap set, the
old reservation held the pool to about a quarter of that; now it reaches the
limit. Without one, 512 was already close enough, and settling each call
by its usage corrects a long reply either way. No turn failed.

Hot-path screen, in the same alternating run as the overload change's:
that change (`main` with it) against this one.

| Measure | Before | This change |
| --- | ---: | ---: |
| Idle RSS, MiB | 18.65 (18.61–18.77) | 18.50 (18.44–18.76) |
| Per idle bot, KiB | 1.14 (1.02–1.15) | 1.18 (1.03–1.21) |
| After one turn each, MiB | 27.73 (27.57–27.89) | 27.13 (26.62–27.89) |
| CPU per turn, one each, ms | 1.55 (1.48–1.67) | 1.44 (1.35–1.65) |
| Lifecycle CPU, s | 1.38 (1.35–1.43) | 1.29 (1.26–1.38) |
| Lifecycle p95 turn, ms | 595 (589–603) | 593 (586–605) |
| Lifecycle peak RSS, MiB | 24.49 (24.37–24.67) | 24.45 (24.02–24.58) |
| Completion burst p99, ms | 15.2 (13.5–18.8) | 17.2 (15.1–20.3) |
| Admission burst, last submit reply, ms | 9.5 (6.8–13.2) | 7.9 (6.9–10.9) |
| Lone submit CPU, ms per 32 | 49.6 (44.0–60.8) | 51.9 (44.4–58.9) |

Every difference is inside the run-to-run range; the estimate is one
selection over 32 samples a call.

## Server errors wait as asked, and a spent cap ends the turn

Two refusals the daemon paced wrongly. A 503 or other server error that
named its wait in `retry-after-ms` or `retry-after` was retried on the
250 ms backoff regardless; a retry now takes the wait when it is a minute
or less, as the OpenAI and Anthropic SDKs do, and a wait of a second or
more parks the turn. Anthropic answers a spent monthly cap with a 429
`rate_limit_error` with no `retry-after`, marked only by
`error.details.error_code` `enforced_spend_limit_reached`; the daemon took
it for a rate limit, closed the pool and retried every bot on it until the
month ended. It now ends the turn as `provider_quota_exhausted` and leaves
the pool open. Neither runs on a call that succeeds.

Hot-path screen, in the same alternating run as the earlier pacer changes':
the output-reservation change against this one.

| Measure | Before | This change |
| --- | ---: | ---: |
| Idle RSS, MiB | 18.50 (18.44–18.76) | 18.73 (18.54–18.80) |
| Per idle bot, KiB | 1.18 (1.03–1.21) | 1.03 (1.02–1.29) |
| After one turn each, MiB | 27.13 (26.62–27.89) | 27.38 (27.17–27.49) |
| CPU per turn, one each, ms | 1.44 (1.35–1.65) | 1.46 (1.40–1.63) |
| Lifecycle CPU, s | 1.29 (1.26–1.38) | 1.29 (1.25–1.53) |
| Lifecycle p95 turn, ms | 593 (586–605) | 593 (587–602) |
| Lifecycle peak RSS, MiB | 24.45 (24.02–24.58) | 24.39 (23.88–24.50) |
| Completion burst p99, ms | 17.2 (15.1–20.3) | 16.9 (14.8–25.0) |
| Admission burst, last submit reply, ms | 7.9 (6.9–10.9) | 7.7 (6.6–11.7) |
| Lone submit CPU, ms per 32 | 51.9 (44.4–58.9) | 52.8 (40.0–61.0) |

Every difference is inside the run-to-run range.

## Anthropic input reservations leave out cache reads

Anthropic leaves cache reads out of its input limit for its current models;
uncached input and cache writes count. A Messages call reserved its whole
prompt against the input limit and settled by its whole input, and a call
whose prompt was larger than the learned limit failed with
`provider_pacing_limit` before it was sent, even when the provider would
have read nearly all of it from the cache. A call now reserves the 90th
percentile of the share of input its model's latest 32 calls counted (all
of it until eight have reported), at most the limit, and settles by input
less cache reads. Shares are kept in parts per million and rounded up, so
a few uncached tokens beside a long cached prompt still reserve their part
(50 of 200,050 reserves 51). OpenAI does not say it leaves cache reads out,
so Responses calls are paced as before.

Screen, 2026-10-28, Linux x86_64 container (`itpm.py`): Anthropic bots with
60 KB instructions (about 15,000 tokens) resubmitting as each turn ends, a
local fixture answering after 200 ms that reads 15,000 tokens of each prompt
from the cache, counts 200 against a continuously refilled input bucket,
refuses with 429 and `retry-after` while the bucket is spent, and publishes
`anthropic-ratelimit-input-tokens-*`. 5 s warmup, 20 s measured, one run
each. Pacer 3/5's head against this change.

| Case | Provider allows | Before: turns/s | 429s | failed | After: turns/s | 429s | failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 bots, 150k/min | 12.5 | 12.5 | 0 | 0 | 12.9 | 20 | 0 |
| 16 bots, 12k/min (prompt over the limit) | 1.0 | 0 | 0 | every turn | 0.95 | 20 | 0 |

Where the prompt fits, both reach the provider's limit: headers arrive
quickly and release the larger reservation, so it cost little. The smaller
reservation admits a few calls the provider then refuses, about one a
second, without lowering throughput. Where the cached prompt is larger than
the limit, every turn failed before; now they run at the provider's rate.

Hot-path screen, in the same alternating run: the previous pacer change against this one.

| Measure | Before | This change |
| --- | ---: | ---: |
| Idle RSS, MiB | 18.73 (18.54–18.80) | 18.70 (18.42–18.74) |
| Per idle bot, KiB | 1.03 (1.02–1.29) | 1.03 (1.03–1.13) |
| After one turn each, MiB | 27.38 (27.17–27.49) | 27.46 (26.61–27.54) |
| CPU per turn, one each, ms | 1.46 (1.40–1.63) | 1.49 (1.36–1.51) |
| Lifecycle CPU, s | 1.29 (1.25–1.53) | 1.34 (1.26–1.45) |
| Lifecycle p95 turn, ms | 593 (587–602) | 592 (584–638) |
| Lifecycle peak RSS, MiB | 24.39 (23.88–24.50) | 24.51 (24.46–24.62) |
| Completion burst p99, ms | 16.9 (14.8–25.0) | 16.8 (13.9–20.2) |
| Admission burst, last submit reply, ms | 7.7 (6.6–11.7) | 8.2 (6.8–12.8) |
| Lone submit CPU, ms per 32 | 52.8 (40.0–61.0) | 50.3 (42.7–79.4) |

Every difference is inside the run-to-run range.

## Request picture limits

A request keeps its newest 50 pictures and 10 MiB of picture bytes beyond
their weight; older messages go as their words with a line saying how many
pictures they had. Prompt nodes now store a picture count, and a prompt with
pictures stores its stub at insert. Before each model call the round checks
the window's picture totals, which the window query now sums. This screen
checks that turns without pictures cost what they did.

Builds: main (`9a5e785`) against this branch merged with it (`c48258a` +
merge). Release binaries, Linux x86_64 container, 4 vCPUs, 2026-10-28. The
builds alternate round by round.

| Measure | main | branch |
| --- | ---: | ---: |
| 32-bot socket echo, turn p50 | 581.4 ms | 580.2 ms |
| 32-bot socket echo, turn p99 | 598.0 ms | 594.9 ms |
| 32-bot socket echo, restart ready | 245 ms | 235 ms |
| 32-bot socket echo, peak RSS | 24.0 MiB | 24.1 MiB |
| 32-bot socket echo, daemon CPU | 1.19 s | 1.16 s |
| Completion burst, release to terminal p50 | 14.6 ms | 12.8 ms |
| 32 lone submits, reply p50 | 1.71 ms | 1.79 ms |
| 32 lone submits, daemon CPU | 51.0 ms | 53.0 ms |
| 32-submit burst, reply p50 | 6.49 ms | 6.69 ms |
| 32-submit burst, daemon CPU | 17.1 ms | 17.2 ms |
| Idle RSS (footprint) | 18.3 MiB | 18.0 MiB |
| RSS after 1000 turns | 27.3 MiB | 27.3 MiB |
| CPU per text turn (footprint) | 1.32 ms | 1.34 ms |
| Store jobs per turn | 7.51 | 7.52 |
| Store bytes after 1000 turns | 6.48 MB | 6.51 MB |

Lifecycle and completion cells are medians of ten runs (two rounds of five);
admission of 16 and footprint of 12 (four rounds). Every difference is inside
the run-to-run range of either build: lone-submit CPU ran 41.7–58.0 ms on main
and 46.1–59.1 ms on the branch. The store is 26 KB (0.4 %) larger per 1000
turns, from the new column. Requests that carry pictures are not
screened; their cost is the picture bytes themselves.

## Sandboxed bots' own sockets

A sandboxed bot's commands reach the daemon through a socket of the bot's
own, whose requests are held to what that bot may do. Every request now looks
its session up among those sockets' sessions, one hash lookup; the rest runs
only on a bot's own socket or for a sandboxed bot's confined call. This
screen checks that the paths every bot takes held. `6cbd621` (main) against
`7c7bad8` (this branch), release builds of `-p agent-runtime --bin agent`
(17,589,392 and 17,661,768 bytes), one Linux x86_64 container, synthetic
provider, two alternating rounds:

| Measure | main | branch |
| --- | ---: | ---: |
| Completion burst p99 ms | 12.5 | 12.9 |
| 32 lone submits, daemon CPU ms | 51.3 | 49.1 |
| 32 lone submits, reply p50 ms | 1.83 | 1.75 |
| 32 burst submits, reply p99 ms | 6.65 | 6.73 |
| CPU per text turn (footprint), ms | 1.24 | 1.26 |
| Store jobs per text turn | 7.53 | 7.53 |
| Idle RSS (footprint), MiB | 18.7 | 18.9 |
| RSS after 1000 turns, MiB | 28.2 | 27.5 |
| 32-bot socket echo, CPU s | 1.15 | 1.12 |
| 32-bot socket echo, peak RSS MiB | 24.5 | 24.7 |
| 32-bot socket echo, turn p95 ms | 590 | 590 |

Medians of 6 (completion, lifecycle), 10 (admission) or 4 (footprint)
measured runs. Every measure's ranges overlap between builds: idle RSS 18.45
to 19.02 MiB on main against 17.59 to 19.05, and after 1000 turns 27.69 to
28.33 against 26.71 to 29.54. Sandboxed bots and macOS are not measured.

## Allowance refill waits park

A call that had to wait for its pool's allowance to refill slept in the
pool's gate, up to a minute at a time, holding its built request. When no
refund from a call in flight could shorten the wait and it is 250 ms or
more, the call now parks as a rate limit's does. It books its share of the
allowance as it parks, so the next call parks behind it rather than at the
same moment, and the first call to arrive once the booking is due spends it,
if the allowance has refilled enough to pay for it with every other booking
still owed; a larger call, or a booking whose wait counted on a refund that
did not come, parks again for the rest. Headers count bookings as spent,
since the provider has not seen them. A booking no call spends returns to
the allowance five seconds after it was due. Waits a refund could shorten
stay in the gate, where headers and usage wake them.

Screen, 2026-10-28, Linux x86_64 container, pacer 4/5's head against this
change. RAM (`waitram.py`): Anthropic bots with 58 KB prompts and an input
allowance spent by one call, so every other bot waits for it to refill;
daemon RSS 6 s after submitting. Throughput and CPU (`otpm.py`, as above):
64 bots, 60-token replies, 60k output tokens a minute, 30 s measured, two
runs each.

| Case | Before | After |
| --- | ---: | ---: |
| RSS growth, 63 bots waiting | +13.5 MiB | +0.3 MiB |
| RSS growth, 255 bots waiting | +54.9 MiB | +0.2 MiB |
| Turns/s at the output limit | 15.6, 15.5 | 15.8, 15.2 |
| Daemon CPU per turn | 5.3, 5.5 ms | 5.6, 5.6 ms |

A waiting call held about 3.6 times its prompt; a parked one holds its
durable row. Throughput stays at the provider's limit (16.7 turns/s) and CPU
per turn within noise. The 2,000-token, 600k/min case also held at 4.3
turns/s.

Hot-path screen, in the same alternating run: the previous pacer change against this one.

| Measure | Before | This change |
| --- | ---: | ---: |
| Idle RSS, MiB | 18.70 (18.42–18.74) | 18.64 (17.71–18.73) |
| Per idle bot, KiB | 1.03 (1.03–1.13) | 1.15 (1.08–1.28) |
| After one turn each, MiB | 27.46 (26.61–27.54) | 27.23 (27.15–29.01) |
| CPU per turn, one each, ms | 1.49 (1.36–1.51) | 1.55 (1.50–1.57) |
| Lifecycle CPU, s | 1.34 (1.26–1.45) | 1.42 (1.39–1.50) |
| Lifecycle p95 turn, ms | 592 (584–638) | 594 (586–596) |
| Lifecycle peak RSS, MiB | 24.51 (24.46–24.62) | 24.30 (24.15–24.51) |
| Completion burst p99, ms | 16.8 (13.9–20.2) | 20.6 (15.9–21.4) |
| Admission burst, last submit reply, ms | 8.2 (6.8–12.8) | 8.4 (7.0–12.8) |
| Lone submit CPU, ms per 32 | 50.3 (42.7–79.4) | 53.7 (46.7–68.9) |

Every range overlaps the other build's. The medians for completion p99 and
lifecycle CPU are a little higher; neither bench waits on a learned limit,
so the new path costs one look at an empty list of bookings per call.

## Calls in a row run together (#291)

The Perf workflow's matched screen, base main 93e57b8 against the PR head
78c5a4d, on the GitHub runner (2026-10-28):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 38.914 | 38.556 | -0.9% |
| admission | burst submit p99, ms | 6.025 | 5.86 | -2.7% |
| completion | release to terminal p99, ms | 13.442 | 13.297 | -1.1% |
| footprint | idle RSS, MiB | 17.418 | 17.51 | +0.5% |
| footprint | per idle bot, KiB | 1.578 | 1.61 | +2.0% |
| footprint | RSS after a turn each, MiB | 26.357 | 26.639 | +1.1% |
| footprint | CPU per turn, ms | 1.284 | 1.268 | -1.2% |
| lifecycle | CPU, s | 1.225 | 1.165 | -4.9% |
| lifecycle | p95 turn, ms | 583.266 | 581.296 | -0.3% |
| lifecycle | peak RSS, MiB | 23.912 | 24.0 | +0.4% |

Store jobs per turn did not change. Every change is within the gate's 15%.
These benches make one call per round, so they show the lone path unchanged.
The batch path's gain is wall time: in `tests/test_wait.py`, two commands
that each sleep 0.6 s finish in under 1.1 s. Results of a batch are queued
to the store in call order without waiting on each other, so calls that
finish together share a commit.

## A cut write or edit names its file (#318)

The Perf workflow's matched screen, base main 4b20a9a against the PR head
be0c699, on the GitHub runner (2026-10-29):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 23.098 | 23.332 | +1.0% |
| admission | burst submit p99, ms | 2.929 | 2.954 | +0.8% |
| completion | release to terminal p99, ms | 6.713 | 6.69 | -0.3% |
| footprint | idle RSS, MiB | 18.932 | 18.924 | -0.0% |
| footprint | per idle bot, KiB | 1.454 | 1.384 | -4.8% |
| footprint | RSS after a turn each, MiB | 30.312 | 29.758 | -1.8% |
| footprint | CPU per turn, ms | 0.599 | 0.628 | +4.8% |
| lifecycle | CPU, s | 0.6 | 0.62 | +3.3% |
| lifecycle | p95 turn, ms | 570.186 | 598.011 | +4.9% |
| lifecycle | peak RSS, MiB | 24.953 | 25.256 | +1.2% |

Store jobs per turn did not change (7.5 on both). Every change is within the
gate's 15%. The benches' calls are short, so `tool_started` takes its old path:
the new parse runs only for a write or edit past the 2 KiB preview, once, on
arguments the daemon already holds, as a cut patch's parse already did.

## Commands a client trusts leave the sandbox (#309)

A sandboxed bot may now name commands, `unsandboxed`, that run outside its
sandbox without asking. Every shell call of a sandboxed bot looks at that
list; only a non-empty list parses the command. Bots without a sandbox, as
in every bench, skip the look. The Perf workflow's matched screen, base main
7cb4221 against the PR head 9d5c0fd, on the GitHub runner (2026-10-29):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.951 | 30.049 | +0.3% |
| admission | burst submit p99, ms | 4.027 | 3.99 | -0.9% |
| completion | release to terminal p99, ms | 9.28 | 8.892 | -4.2% |
| footprint | idle RSS, MiB | 18.949 | 18.824 | -0.7% |
| footprint | per idle bot, KiB | 1.454 | 1.45 | -0.3% |
| footprint | RSS after a turn each, MiB | 28.65 | 28.865 | +0.7% |
| footprint | CPU per turn, ms | 0.877 | 0.875 | -0.3% |
| lifecycle | CPU, s | 0.895 | 0.88 | -1.7% |
| lifecycle | p95 turn, ms | 698.223 | 629.455 | -9.8% |
| lifecycle | peak RSS, MiB | 25.547 | 25.078 | -1.8% |

Store jobs per turn did not change, and every change is within the gate's
15%. Sandboxed bots and the parse itself are not measured: it walks the
command's characters once, against a list of at most 64 prefixes.

## A declined request goes to the bot's fallback, that request alone (#349)

Every model call now keeps its own provider and model beside the target it
sends to, and takes a parked fallback back on resume; a bot without a
fallback, as in every bench, carries `None` through both. A refusal builds a
fallback only on `stop_reason: "refusal"`. The Perf workflow's matched
screen, base main fc8560a against the PR head 7de1ff4, on the GitHub runner
(2026-10-29):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.67 | 29.48 | -0.6% |
| admission | burst submit p99, ms | 4.079 | 3.971 | -2.7% |
| completion | release to terminal p99, ms | 9.463 | 9.056 | -4.3% |
| footprint | idle RSS, MiB | 18.861 | 19.109 | +1.3% |
| footprint | per idle bot, KiB | 1.652 | 1.372 | -16.9% |
| footprint | RSS after a turn each, MiB | 28.752 | 28.312 | -1.5% |
| footprint | CPU per turn, ms | 0.893 | 0.867 | -2.9% |
| lifecycle | CPU, s | 0.88 | 0.885 | +0.6% |
| lifecycle | p95 turn, ms | 630.609 | 620.821 | -1.6% |
| lifecycle | peak RSS, MiB | 25.453 | 25.283 | -0.7% |

Store jobs per turn did not change (7.5 on both), and no change is a cost
past the gate's 15%; the per-idle-bot drop is the bench's noise, as the
change adds nothing to an idle bot. The refused path is not measured: it
runs once per refusal, a second request to the provider.

## Text deltas name their item (#396)

Each `text_delta` and `thinking_delta` notification carries one more
integer, `item`: the call's last node plus the output index the provider
names, worked out per delta with no store work and nothing kept per bot.
The Responses parser reads one more field of the delta frame. The Perf
workflow's matched screen, base main 96ae19a against the PR head 9e9034b, on
the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 25.835 | 25.585 | -1.0% |
| admission | burst submit p99, ms | 3.271 | 3.085 | -5.7% |
| completion | release to terminal p99, ms | 7.458 | 7.152 | -4.1% |
| footprint | idle RSS, MiB | 19.211 | 19.146 | -0.3% |
| footprint | per idle bot, KiB | 1.494 | 1.486 | -0.5% |
| footprint | RSS after a turn each, MiB | 28.596 | 30.133 | +5.4% |
| footprint | CPU per turn, ms | 0.718 | 0.701 | -2.3% |
| lifecycle | CPU, s | 0.7 | 0.675 | -3.6% |
| lifecycle | p95 turn, ms | 575.754 | 575.038 | -0.1% |
| lifecycle | peak RSS, MiB | 25.477 | 25.488 | +0.0% |

Store jobs per turn did not change (7.5 on both), and nothing passed the
gate's 15%. The RSS after a turn each moves by about this much between runs
of one build (27.7 to 30.3 MiB across the head's own runs); the change keeps
nothing between deltas.

## A follow can name the event kinds it wants (#407)

`fan_out` now checks each live follower's kinds before it queues an event,
a set lookup that a follow naming none skips, and a replay filters its
pages the same way. The Perf workflow's matched screen, base main c220be7
against the PR head 9ef1e5d, on the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 28.937 | 28.814 | -0.4% |
| admission | burst submit p99, ms | 4.164 | 4.117 | -1.1% |
| completion | release to terminal p99, ms | 9.213 | 8.815 | -4.3% |
| footprint | idle RSS, MiB | 19.303 | 19.279 | -0.1% |
| footprint | per idle bot, KiB | 1.34 | 1.478 | +10.3% |
| footprint | RSS after a turn each, MiB | 28.34 | 28.639 | +1.1% |
| footprint | CPU per turn, ms | 0.871 | 0.849 | -2.5% |
| lifecycle | CPU, s | 0.685 | 0.7 | +2.2% |
| lifecycle | p95 turn, ms | 579.55 | 574.058 | -0.9% |
| lifecycle | peak RSS, MiB | 25.436 | 25.426 | -0.0% |

Store jobs per turn did not change, and no change is a cost past the gate's
15%. The per-idle-bot rise is the bench's noise, as before (#349): the
change adds nothing to an idle bot. None of these benches names kinds, so
they measure the unfiltered path. Filtering pays off in
`bench/lookout_scale.py`: with 1,100 streaming bots, the lookout's follow
of `*` no longer carries the deltas, and it hears all 6,000 task endings,
where before the daemon dropped it.

## A follow of some kinds reads only those

A `follow` that names `kinds` (Sky reads the past this way, asking for how
turns started and ended) paged through every event in the store and
dropped the other kinds after reading and decoding each one. Now a follow
of every bot reads only the kinds asked for: one statement, so one
snapshot, takes each kind's next events from a new `events_kind_cursor`
index on `(kind, id)` and reads them in cursor order. Going live checks
for a wanted event behind the cursor with one index probe per kind, up to
64 kinds (`EVENT_PAGE_KINDS`). A follow of one bot, or of every bot with
more kinds than that, pages the events whole, as before, so each page
costs its limit, its cursor passes what it skipped and going live looks at
one event: going live runs on the writer, so it never scans the tail. The index is
created when a store opens, so it needs no schema number.

A page of some kinds ends at the last event of those kinds, which can sit
far behind what the store has committed. Going live therefore moves the
follow's cursor to the newest event already published, when that is
newer, and `follow_live` reports that: nothing wanted lies between the
two, and a follow resumed from it with wider kinds (Sky reads the past
narrowly, then follows what animates it from where the past ended)
replays nothing written before the switch. The published cursor is held
in memory, so this adds no read, with a few bots or thousands.

A store of 300,000 events of about 800 bytes each (307 MiB), six of them
`turn_finished`, followed with `bot='*', kinds=[accepted, steered,
turn_finished]` from cursor 0 until `follow_live`, three follows per open,
two opens each, `main` (272fed4) against this branch, on one 4-CPU Linux
box:

| Measure | `main` | Kinds in the store |
| --- | ---: | ---: |
| Follow to live, ms | 1,986 to 2,158 | 1 to 2 |
| First open of the existing store, ms | 186, 207 | 754, 775 (builds the index once) |
| Store size after, MiB | 307 | 314 |

The index adds about 24 bytes per event. In isolation (SQLite through
Python, 200,000 inserts in groups of 32), it adds about 6 µs to each event
written, on a cost of about 27 µs. In the daemon, where an event's write is
part of a turn's group commit, it falls within the runs' spread.
`bench.store_load --point heavy --idle-s 5`, twice each:

| Measure | `main` | Kinds in the store |
| --- | ---: | ---: |
| Daemon CPU, s | 12.81, 11.44 | 12.48, 11.58 |
| Turn p95, first burst, ms | 232, 209 | 241, 208 |
| Short read p95, first burst, ms | 7.7, 7.7 | 8.5, 7.3 |
| Store, MiB | 45 | 45 |

The AGENTS.md hot-path screen (`bench.admission_burst`, `bench.completion_burst`
and `bench.lifecycle` at `--repeat 5`, `bench.footprint` at `--repeat 2`,
two rounds alternating with `main` on the same box, compared by
`bench.perf_gate`): store work per turn is the same, and nothing passes
the gate's 15% warning. The completion p99 and lone-submit CPU medians
moved within overlapping runs (completion p99 10.4 to 20.8 ms here, 11.5
to 16.4 ms on `main`).

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.447 | 48.831 | +12.4% |
| admission | burst submit p99, ms | 6.366 | 6.785 | +6.6% |
| completion | release to terminal p99, ms | 13.144 | 15.803 | +20.2% |
| footprint | idle RSS, MiB | 21.1 | 20.975 | -0.6% |
| footprint | per idle bot, KiB | 1.488 | 1.514 | +1.7% |
| footprint | RSS after a turn each, MiB | 30.205 | 30.582 | +1.2% |
| footprint | CPU per turn, ms | 1.353 | 1.173 | -13.3% |
| lifecycle | CPU, s | 1.185 | 1.11 | -6.3% |
| lifecycle | p95 turn, ms | 587.629 | 585.464 | -0.4% |
| lifecycle | peak RSS, MiB | 27.756 | 27.617 | -0.5% |

## Approving each step of an exec script (#393)

A client answering a declared call can ask the bot's gate about each step
inside it (`approve_step`) and record how an allowed step ended
(`step_result`). Both run only for steps a client sends, so an ordinary turn
gains one check of whether the bot has gates, and the judge's history
queries read step events beside tool events. The Perf workflow's matched
screen, base main 91d7150 against the PR head afa2a54, on the GitHub runner
(2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 38.463 | 37.973 | -1.3% |
| admission | burst submit p99, ms | 6.065 | 5.91 | -2.6% |
| completion | release to terminal p99, ms | 13.072 | 13.291 | +1.7% |
| footprint | idle RSS, MiB | 18.998 | 19.277 | +1.5% |
| footprint | per idle bot, KiB | 1.568 | 1.49 | -5.0% |
| footprint | RSS after a turn each, MiB | 27.676 | 27.77 | +0.3% |
| footprint | CPU per turn, ms | 1.224 | 1.237 | +1.0% |
| lifecycle | CPU, s | 1.1 | 1.12 | +1.8% |
| lifecycle | p95 turn, ms | 580.302 | 581.017 | +0.1% |
| lifecycle | peak RSS, MiB | 25.193 | 25.289 | +0.4% |

Store jobs per turn did not change (7.5 on both), and nothing passed the
gate's 15%. The steps path itself is not measured: it runs once per step a
client asks about, one store job to decide it and one to record its end.

## Command rules a running turn takes at its next round (#759)

Each model round now takes rules given since the last one: one uncontended
`std::sync::Mutex` lock on the turn's slot for them, and one more with an
`Arc` clone where a call is ruled. A rules change looks up each running
turn it reaches in the active map, by the names the store's recursive
update of the bot's kin returns, so nothing is walked twice and no round
pays for a change it does not see.

The Perf workflow's matched screen, base `main` against this branch at
cc23489, on a GitHub runner:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 25.821 | 25.868 | +0.2% |
| Burst submit p99, ms | 3.211 | 3.147 | -2.0% |
| Release to terminal p99, ms | 7.335 | 7.423 | +1.2% |
| Idle RSS, MiB | 20.791 | 20.383 | -2.0% |
| Per idle bot, KiB | 1.534 | 1.562 | +1.8% |
| RSS after a turn each, MiB | 29.916 | 29.758 | -0.5% |
| Daemon CPU per turn, ms | 0.695 | 0.682 | -1.8% |
| Lifecycle CPU, s | 0.75 | 0.67 | -10.7% |
| Lifecycle p95 turn, ms | 661.748 | 573.666 | -13.3% |
| Lifecycle peak RSS, MiB | 27.533 | 26.877 | -2.4% |

Nothing moved past noise, and the gate counted no more store work per
turn. Sonny's code is not touched; its lookout CPU at 10x1 read 6.25 then
12.5 ms, the smallest of its screens, while the larger ones moved within
their noise.

## A session's queue is bounded by bytes, not 64 messages (#425)

A session's output channel is now unbounded, and its 2 MiB budget, at 64
bytes per packet on top of the packet's own size, is the only bound;
admission compares the same cost. The Perf workflow's matched screen, base
main 2cf8337 against the PR head 31a2e78, on the GitHub runner
(2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 27.321 | 27.04 | -1.0% |
| admission | burst submit p99, ms | 4.044 | 3.885 | -3.9% |
| completion | release to terminal p99, ms | 8.7 | 8.335 | -4.2% |
| footprint | idle RSS, MiB | 19.334 | 19.188 | -0.8% |
| footprint | per idle bot, KiB | 1.248 | 1.484 | +18.9% |
| footprint | RSS after a turn each, MiB | 28.061 | 29.012 | +3.4% |
| footprint | CPU per turn, ms | 0.788 | 0.786 | -0.3% |
| lifecycle | CPU, s | 0.67 | 0.66 | -1.5% |
| lifecycle | p95 turn, ms | 581.069 | 580.929 | -0.0% |
| lifecycle | peak RSS, MiB | 25.262 | 25.326 | +0.3% |

The per-idle-bot figure is past the gate's 15% warning, but it is the
bench's noise (#349, #407): an idle bot has no session and no queue, the
base's own runs spread 1.17 to 1.33 KiB, and the absolute change is a
quarter of a KiB. The change pays off in `bench/lookout_scale.py`: with
1,100 streaming bots, the lookout's follow of `*` is no longer dropped by
the count bound, and at 5,000 gated calls the approver's session stays
open.

## A lease renewal is answered as it is read (#436)

On the main socket, a session's reader now checks whether each request it
parses is a `renew_approvals` with a valid id, and answers that one itself from the hub,
without queueing it for the service loop. Every other request takes the
path it took before, one enum match later. The Perf workflow's matched
screen, base main 04fa687 against the PR head 8aac945, on the GitHub
runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.86 | 29.706 | -0.5% |
| admission | burst submit p99, ms | 4.283 | 3.978 | -7.1% |
| completion | release to terminal p99, ms | 9.354 | 9.171 | -2.0% |
| footprint | idle RSS, MiB | 19.381 | 19.383 | +0.0% |
| footprint | per idle bot, KiB | 1.468 | 1.43 | -2.6% |
| footprint | RSS after a turn each, MiB | 30.598 | 29.338 | -4.1% |
| footprint | CPU per turn, ms | 0.898 | 0.892 | -0.7% |
| lifecycle | CPU, s | 0.885 | 0.885 | -0.0% |
| lifecycle | p95 turn, ms | 577.757 | 574.285 | -0.6% |
| lifecycle | peak RSS, MiB | 25.559 | 25.494 | -0.3% |

Nothing moved past the gate's 15%; none of these benches serves approvals,
so they measure the extra match on every request. The change pays off in
`bench/lookout_scale.py --gated 5000 --judge-ms 5000`: with the approver's
client bound beside it, its longest renewal takes 94 ms, where without
this change it takes up to 234 ms, and up to 9.7 s with neither.

## The pull cord holds starts while paused (#408)

Admission now asks whether the daemon is held, draining or paused, in
one check where it asked about draining alone, and a pause is one row
read once at start. Nothing else runs per turn: the pause's own work
(ending turns, background commands and terminals) runs only when it is
pulled. The Perf workflow's matched screen, base main against the PR head
83252c6, on the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.472 | 40.04 | +1.4% |
| admission | burst submit p99, ms | 6.36 | 6.048 | -4.9% |
| completion | release to terminal p99, ms | 13.712 | 13.679 | -0.2% |
| footprint | idle RSS, MiB | 19.057 | 19.174 | +0.6% |
| footprint | per idle bot, KiB | 1.422 | 1.262 | -11.3% |
| footprint | RSS after a turn each, MiB | 28.178 | 27.998 | -0.6% |
| footprint | CPU per turn, ms | 1.257 | 1.265 | +0.6% |
| lifecycle | CPU, s | 1.16 | 1.16 | +0.0% |
| lifecycle | p95 turn, ms | 579.236 | 581.178 | +0.3% |
| lifecycle | peak RSS, MiB | 25.311 | 25.266 | -0.2% |

Store jobs per turn did not change (7.5 on both), and no change is a
cost past the gate's 15%; the per-idle-bot drop is the bench's noise, as
the change adds nothing to an idle bot.

## Waiting requests keep no task or timer (#434)

A client's `wait` with a timeout, a parked turn's wait deadline, and an
`approve_step` waiting for its step no longer spawn a task or timer each:
every deadline is one entry in the handles' schedule, which the run loop
sleeps on, and steps that come due together are checked in one storage
job. An ordinary turn gains one more arm in the run loop's select. The Perf
workflow's matched screen, base main 04fa687 against the PR head 93b93e1,
on the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.804 | 29.595 | -0.7% |
| admission | burst submit p99, ms | 4.086 | 3.954 | -3.2% |
| completion | release to terminal p99, ms | 9.299 | 8.836 | -5.0% |
| footprint | idle RSS, MiB | 19.369 | 19.467 | +0.5% |
| footprint | per idle bot, KiB | 1.508 | 1.356 | -10.1% |
| footprint | RSS after a turn each, MiB | 30.625 | 29.203 | -4.6% |
| footprint | CPU per turn, ms | 0.874 | 0.868 | -0.7% |
| lifecycle | CPU, s | 0.875 | 0.885 | +1.1% |
| lifecycle | p95 turn, ms | 665.672 | 585.85 | -12.0% |
| lifecycle | peak RSS, MiB | 25.648 | 25.561 | -0.3% |

Store jobs per turn did not change (7.5 on both), and nothing passed the
gate's 15%. The p95 turn and per-idle-bot drops are the bench's spread
between runs, as the change adds nothing to an idle bot or a turn's work.

## Sessions take turns at the service loop (#450)

The service loop's input is now one queue per session, taken one request
per session in turn, under the same 64-request bound for all of them. A
request now costs a mutex and a hash map lookup where it cost a channel
send. The Perf workflow's matched screen, base main 0f8e0e9 against the PR
head 1d8e800, on the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 24.109 | 24.303 | +0.8% |
| admission | burst submit p99, ms | 3.105 | 3.059 | -1.5% |
| completion | release to terminal p99, ms | 7.118 | 6.768 | -4.9% |
| footprint | idle RSS, MiB | 19.471 | 19.447 | -0.1% |
| footprint | per idle bot, KiB | 1.44 | 1.474 | +2.4% |
| footprint | RSS after a turn each, MiB | 30.592 | 30.48 | -0.4% |
| footprint | CPU per turn, ms | 0.69 | 0.671 | -2.7% |
| lifecycle | CPU, s | 0.655 | 0.64 | -2.3% |
| lifecycle | p95 turn, ms | 573.9 | 573.133 | -0.1% |
| lifecycle | peak RSS, MiB | 25.715 | 25.705 | -0.0% |

Nothing moved past the gate's 15%. Each of these benches drives the daemon
from one session, so the turn-taking itself never comes into play there.
It shows in `bench/fair_queuing.py`, where one session times an `inspect`
every 5 ms while another pipelines a flood (4-core container, 210 bots,
probe p50 / max in ms):

| Flood | Base | Head | Flood rate, base / head |
| --- | ---: | ---: | ---: |
| none | 0.8 / 3.8 | 0.8 / 3.8 | |
| 5,000 `inspect` | 10.5 / 13.6 | 1.1 / 14.6 | 6,158 / 6,411 per s |
| 5,000 `events` | 11.0 / 22.4 | 0.9 / 7.4 | 5,776 / 6,639 per s |
| 1,000 `bots` | 0.8 / 91.9 (p95 86.2) | 4.9 / 10.2 (p95 6.3) | 805 / 827 per s |
| 2,500 `create` + `delete` | 44.9 / 96.4 | 3.6 / 9.0 | 1,359 / 1,439 per s |

The probe used to wait behind the whole 64-request queue, mostly the
flood's. Now it waits behind one of the flood's requests, and the flood's
own rate holds.

## Opinions move out to clients (#447)

The daemon no longer strips terminal variables by name, requires `delivery`
on submit, reads a turn's round bound from the bot's `max_rounds`, and runs
its field-name and PEM redaction on the names a client passes at start
(`--redact-field`, `--redact-block`) instead of a constant list. The Perf
workflow's matched screen, base main 96228b5 against the PR head eb96cf9,
on the GitHub runner (2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.231 | 40.158 | -0.2% |
| admission | burst submit p99, ms | 6.308 | 6.049 | -4.1% |
| completion | release to terminal p99, ms | 13.545 | 13.622 | +0.6% |
| footprint | idle RSS, MiB | 19.293 | 19.355 | +0.3% |
| footprint | per idle bot, KiB | 1.402 | 1.452 | +3.6% |
| footprint | RSS after a turn each, MiB | 27.102 | 27.365 | +1.0% |
| footprint | CPU per turn, ms | 1.252 | 1.274 | +1.8% |
| lifecycle | CPU, s | 1.15 | 1.15 | +0.0% |
| lifecycle | p95 turn, ms | 579.367 | 583.056 | +0.6% |
| lifecycle | peak RSS, MiB | 25.621 | 25.662 | +0.2% |

Store jobs per turn did not change (about 7.5 on both), and nothing passed
the gate's 15%. The benches start the daemon with `serve` and no redact
flags, so the head runs no field scan where the base does. With the flags
the CLI passes, the scan is the base's code over the same twelve names, so
a CLI-started daemon does the base's work per tool result.

## A bot's speed tier (#467)

Each provider call now picks its pace pool through `pool_key`, which
appends the speed for an Anthropic bot served fast, and learns its limits
through `limits`, which reads the fast-mode headers for such a bot. The
request prefix gains two optional fields. The Perf workflow's matched
screen, base main 2b5bf4b against the PR head 8d5ddf5 (the daemon is the
same at later heads, which change only Sonny), on the GitHub runner
(2026-10-30):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.013 | 39.342 | +0.8% |
| admission | burst submit p99, ms | 6.396 | 6.125 | -4.2% |
| completion | release to terminal p99, ms | 13.691 | 13.623 | -0.5% |
| footprint | idle RSS, MiB | 18.986 | 19.09 | +0.5% |
| footprint | per idle bot, KiB | 1.636 | 1.35 | -17.5% |
| footprint | RSS after a turn each, MiB | 27.18 | 27.805 | +2.3% |
| footprint | CPU per turn, ms | 1.261 | 1.251 | -0.8% |
| lifecycle | CPU, s | 1.125 | 1.125 | +0.0% |
| lifecycle | p95 turn, ms | 580.268 | 586.311 | +1.0% |
| lifecycle | peak RSS, MiB | 25.506 | 25.271 | -0.9% |

Store jobs per turn did not change (about 7.5 on both), and nothing passed
the gate's 15% in the direction that costs. The per idle bot figure is a
difference of about a third of a KiB across runs of the same size, within
what earlier screens moved by (#447 measured 1.40 and 1.45). The benches
run standard bots, so the new path costs one match per call; a fast
Anthropic bot's key is one short string built per call.

## Messages sent to a turn stay whole after a cut (#479)

Building a window after a cut inside a turn now reads the messages the cut
keeps beside its prompt (`pins`, by its compaction, indexed) and their
total since the summary, and a turn's usage adds their bytes. A window with
no cut inside a turn, which is every bench's, runs neither read. The Perf
workflow's matched screen, base main 7ae53d8 against the PR head 82161f4,
on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.948 | 40.457 | +1.3% |
| admission | burst submit p99, ms | 6.266 | 6.188 | -1.2% |
| completion | release to terminal p99, ms | 13.804 | 13.78 | -0.2% |
| footprint | idle RSS, MiB | 19.102 | 19.236 | +0.7% |
| footprint | per idle bot, KiB | 1.472 | 1.46 | -0.8% |
| footprint | RSS after a turn each, MiB | 27.438 | 27.547 | +0.4% |
| footprint | CPU per turn, ms | 1.271 | 1.287 | +1.2% |
| lifecycle | CPU, s | 1.15 | 1.135 | -1.3% |
| lifecycle | p95 turn, ms | 578.239 | 578.803 | +0.1% |
| lifecycle | peak RSS, MiB | 24.805 | 25.504 | +2.8% |

Store jobs per turn did not change (about 7.5 on both), and nothing passed
the gate's 15% in the direction that costs. The later head that counts the
kept pictures toward a request's picture bound adds one indexed read to
picture elision only, which runs when a request carries too many pictures,
never in these benches.

## A person's words and quoted turns (#477)

A submit can now name the person who wrote it (`person`) and quote other
turns (`quotes`), and each history item records when it was written
(`nodes.written_ms`). A turn without quotes pays one empty check at begin;
a quoted turn copies at most 64 prompts or replies, bounded at 256 KiB, in
the same store job that starts it. Every node insert writes one more
integer. The Perf workflow's matched screen, base main dac04eb against the
PR head f4955a5, on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.915 | 30.551 | -1.2% |
| admission | burst submit p99, ms | 4.322 | 4.11 | -4.9% |
| completion | release to terminal p99, ms | 9.368 | 9.46 | +1.0% |
| footprint | idle RSS, MiB | 19.252 | 19.135 | -0.6% |
| footprint | per idle bot, KiB | 1.368 | 1.608 | +17.5% |
| footprint | RSS after a turn each, MiB | 29.414 | 29.174 | -0.8% |
| footprint | CPU per turn, ms | 0.89 | 0.899 | +1.1% |
| lifecycle | CPU, s | 0.835 | 0.905 | +8.4% |
| lifecycle | p95 turn, ms | 673.778 | 827.412 | +22.8% |
| lifecycle | peak RSS, MiB | 25.828 | 25.709 | -0.5% |

Store jobs per turn did not change (about 7.5 on both). Two timings warned,
and both came from too few runs on a busy runner: the lifecycle bench runs
once per round, and its base p95 here (674 ms) was itself far off the 580 ms
earlier screens measured. Run again alternately on a 4-core Linux box, four
rounds each, lifecycle p95 turn was 578 to 584 ms on the base and 581 to
589 ms on the head, CPU 0.93 to 1.00 s against 0.94 to 1.03 s. Per idle bot
over six runs each was 1.28 to 1.44 KiB on the base and 1.42 to 1.75 KiB on
the head, a median gap of about 60 bytes, inside the spread earlier screens
moved by (#467 measured 1.64 and 1.35 for one daemon). Idle bots write no
nodes and carry no new state, so nothing in this change adds to them.

## Cut outputs as files in a bot's outputs folder (#485)

A tool call whose output is cut for the model now asks, when its bot has
an `outputs` folder, whether its sandbox may write that folder, and writes
each cut stream there, synced, on a blocking thread, in place of the
store's LZ4 copy. A call with no cut stream, or a bot with no folder, pays
one check of an empty list. Retention and deletion read a turn's file
names before its rows go. The Perf workflow's matched screen, base main
678876e against the PR head bc36668, on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.431 | 39.977 | -1.1% |
| admission | burst submit p99, ms | 6.342 | 6.098 | -3.9% |
| completion | release to terminal p99, ms | 13.964 | 13.472 | -3.5% |
| footprint | idle RSS, MiB | 18.641 | 19.195 | +3.0% |
| footprint | per idle bot, KiB | 1.476 | 1.46 | -1.1% |
| footprint | RSS after a turn each, MiB | 28.119 | 27.91 | -0.7% |
| footprint | CPU per turn, ms | 1.272 | 1.278 | +0.5% |
| lifecycle | CPU, s | 1.155 | 1.175 | +1.7% |
| lifecycle | p95 turn, ms | 579.309 | 577.968 | -0.2% |
| lifecycle | peak RSS, MiB | 25.453 | 25.283 | -0.7% |

Nothing passed the gate's 15% in the direction that costs; idle RSS moved
by half a MiB, inside what earlier screens of unchanged idle code moved
by (#479 measured 19.10 and 19.24). The benches' outputs are short, so
none is cut: the screen shows the path every call takes, and a cut call
adds a file write and two syncs on a blocking thread, not the runtime's.
The later head that syncs each file and removes pruned files after the
group commits changes only cut calls and retention.

## Event times and follow from a time (#498)

Each event row now carries the time it was written, `written_ms`, taken in
the insert as the larger of the clock and the newest row's time, so times
never go back. That adds one indexed lookup of the newest row to every
event insert. `follow` from a time binary-searches the event ids for the
first written at or after it, reading the id bounds once; a follow from a
cursor is unchanged. The Perf workflow's matched screen, base main cd2813f
against the PR head da8d44f, on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.115 | 29.891 | -0.7% |
| admission | burst submit p99, ms | 4.205 | 4.242 | +0.9% |
| completion | release to terminal p99, ms | 9.658 | 9.313 | -3.6% |
| footprint | idle RSS, MiB | 19.578 | 19.295 | -1.4% |
| footprint | per idle bot, KiB | 1.468 | 1.49 | +1.5% |
| footprint | RSS after a turn each, MiB | 29.33 | 29.592 | +0.9% |
| footprint | CPU per turn, ms | 0.895 | 0.893 | -0.2% |
| lifecycle | CPU, s | 0.915 | 0.875 | -4.4% |
| lifecycle | p95 turn, ms | 700.653 | 594.664 | -15.1% |
| lifecycle | peak RSS, MiB | 25.857 | 25.615 | -0.9% |

Nothing passed the gate's 15% in the direction that costs. The lifecycle
p95 turn fell by 15%, the direction that saves, and nothing in the change
would make turns faster: it is the runner's noise (#485's screen measured
the same p95 at 578 ms on unchanged turn code). Every event insert reads
the newest row through the primary key, an index seek on a page the
insert just touched, so the per-turn CPU did not move.

## A finished turn keeps its reply (#503)

A turn's finish now also sets `turns.reply_node` in the write that marks it
finished: one subquery over the turn's message events, newest first through
the `(turn,kind,id)` index, that stops at the first node with text, which is
nearly always the last one. Quoting a reply and the `prompts` read of the turn
before now join one row by key instead of scanning and parsing events.
Measured with SQLite 3.45 by itself, the subquery took about 3.5 µs for a
typical turn and 0.47 ms for a turn of 200 large calls with no text; the
schema step fills 50,000 finished turns of 10 messages in 0.23 s. The Perf
workflow's matched screen, base main cd2813f against the PR head 62ed32a
(the later head changes only how the plan audit reads the statement), on the
GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 25.666 | 26.197 | +2.1% |
| admission | burst submit p99, ms | 3.823 | 3.735 | -2.3% |
| completion | release to terminal p99, ms | 7.909 | 7.871 | -0.5% |
| footprint | idle RSS, MiB | 19.707 | 19.475 | -1.2% |
| footprint | per idle bot, KiB | 1.462 | 1.53 | +4.7% |
| footprint | RSS after a turn each, MiB | 30.332 | 29.686 | -2.1% |
| footprint | CPU per turn, ms | 0.754 | 0.753 | -0.1% |
| lifecycle | CPU, s | 0.65 | 0.665 | +2.3% |
| lifecycle | p95 turn, ms | 574.506 | 574.659 | +0.0% |
| lifecycle | peak RSS, MiB | 25.727 | 25.377 | -1.4% |

Store jobs per turn did not change (about 7.5 on both), the head's 32
finishes in each completion burst ran 3 ms in all, and nothing passed the
gate's 15% in the direction that costs.

## Cut output files owned until recorded (#505)

`Outcome.files` became `Files`, an `Option<Arc>` that removes its files
when dropped unless the store recorded them; `tool_finish` and
`process_finish` mark it after their savepoint commits. A result with no
cut stream carries `None`: no allocation, and recording it reads one
`Option`. The Perf workflow's matched screen, base main cd2813f against the
PR head bb27dcb, on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.349 | 29.628 | -2.4% |
| admission | burst submit p99, ms | 4.115 | 3.994 | -2.9% |
| completion | release to terminal p99, ms | 9.514 | 9.137 | -4.0% |
| footprint | idle RSS, MiB | 19.336 | 19.453 | +0.6% |
| footprint | per idle bot, KiB | 1.494 | 1.45 | -2.9% |
| footprint | RSS after a turn each, MiB | 28.477 | 29.678 | +4.2% |
| footprint | CPU per turn, ms | 0.861 | 0.868 | +0.9% |
| lifecycle | CPU, s | 0.875 | 0.815 | -6.9% |
| lifecycle | p95 turn, ms | 734.262 | 849.132 | +15.6% |
| lifecycle | peak RSS, MiB | 26.045 | 26.258 | +0.8% |

Store jobs per turn held at 7.48. The lifecycle p95 warning is the
runner's: that bench cuts no output, so its path differs by one `Option`
check per result, and its base alone read 734 ms against 579 ms in the
#485 screen. Run again alternately, three rounds each, on a 4-core Linux
container, base cd2813f against the same head:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 1.19 | 1.16 | -2.5% |
| lifecycle | p95 turn, ms | 588.705 | 582.925 | -1.0% |
| lifecycle | peak RSS, MiB | 25.805 | 25.695 | -0.4% |

## Words attached to a call say so (#535)

`keep_sender`, the `INSERT … SELECT … RETURNING` that already runs as a
turn's prompt is absorbed, now also copies whether the turn was delivered
with `attach` into a new `senders.attached` column, and `history_items`
reads that column with the rest of the sender row. No store job is added:
the same statements run, one column wider. An attach from a client that
names no sender (no bot, origin, person or quotes) now keeps a sender row
where it kept none; steers and queued turns are unchanged. The Perf
workflow's matched screen, base main 09fe6ee against the PR head 2209f50
(the later head changes only Sonny's test and README examples), on the
GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.309 | 39.361 | -2.4% |
| admission | burst submit p99, ms | 6.253 | 6.197 | -0.9% |
| completion | release to terminal p99, ms | 13.813 | 14.151 | +2.4% |
| footprint | idle RSS, MiB | 19.088 | 19.211 | +0.6% |
| footprint | per idle bot, KiB | 1.598 | 1.532 | -4.1% |
| footprint | RSS after a turn each, MiB | 27.182 | 27.574 | +1.4% |
| footprint | CPU per turn, ms | 1.277 | 1.269 | -0.6% |
| lifecycle | CPU, s | 1.145 | 1.15 | +0.4% |
| lifecycle | p95 turn, ms | 582.418 | 579.83 | -0.4% |
| lifecycle | peak RSS, MiB | 25.004 | 25.391 | +1.5% |

Store jobs per turn held at about 7.5, and nothing passed the gate's 15% in
the direction that costs.

## The socket, the store and their folder are their owner's alone

`Owner::bind` binds the daemon's socket under a `177` umask and gives the
mask back after, so the name is `0600` from its first instant: two system
calls on the runtime thread, once, before any session is accepted or
companion started. `Store::open` makes a missing folder `0700`, makes a
new `state.sqlite` `0600` before SQLite first opens it (the `-wal` and
`-shm` SQLite makes take the main file's mode) and tightens a store an
earlier daemon left looser: one `open(O_CREAT|O_EXCL)` and, for a store
that exists, three `stat` calls and at most three `chmod`, on the storage
thread as the rest of `open` is. The companions' folder and logs, the
daemon's log and the lookout's log are made owner-only the same way,
once each. Nothing is added per bot or per turn, and no store job. The
matched screen, base main 36c6f49 against the head of this change, run
alternately, two rounds each, on an Apple M1 Max, macOS 27.2, external
power, Python 3.12.9 and psutil 7.2.2 (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| footprint | idle RSS, MiB | 13.117 | 13.055 | -0.5% |
| footprint | per idle bot, KiB | 2.312 | 2.176 | -5.9% |
| footprint | RSS after a turn each, MiB | 29.938 | 29.641 | -1.0% |
| footprint | CPU per turn, ms | 0.754 | 0.623 | -17.4% |
| lifecycle | CPU, s | 0.418 | 0.349 | -16.6% |
| lifecycle | p95 turn, ms | 608.342 | 600.122 | -1.4% |
| lifecycle | peak RSS, MiB | 24.289 | 23.734 | -2.3% |

Store jobs per turn held at about 7.5 on both sides (7.488 to 7.499 base,
7.455 to 7.498 head). The CPU drops are the laptop's: the base ran first
in each round, and the change adds nothing to a turn's path; read them as
no cost, not a gain. The Perf workflow screens the pull request with the
admission and completion bursts as well.

## Reads beside the service loop, on a reader pool (#391)

Observation reads (`history_nodes`, `history_items`, `history_search`,
`turns`, `bots`, `events`, `usage`, `prompts`) now run in a lane beside the
service loop, on a pool of reader connections (`--max-readers`, one per
logical CPU), taking all but one of them. A session waits for its read
before its next request is taken and reads at most 8 requests ahead; what
it queues while it waits does not count against the shared input queue.

`bench/fair_queuing.py` gained floods of whole histories and searches
across every bot, several flooding sessions at once (`--flooders`), deep
histories (`--history-turns`, `--history-bytes`), a probe that lists bots
(`--probe-bots`), and a probe in a process of its own, so parsing the
flood's replies no longer holds it up. 4-core Linux container, 210 bots
each with 10 turns of 64 KiB prompts (129 MiB store), 4 sessions flooding
at once, probe p50 / p95 / max in ms, base main 9a34fc2 against the head:

| Flood (4 sessions) | Probe | Base | Head | Flood rate, base / head |
| --- | --- | ---: | ---: | ---: |
| none | `inspect` | 1.3 / 1.6 / 4.6 | 1.1 / 1.5 / 10.5 | |
| 8,000 `history_nodes` | `inspect` | 8.8 / 11.6 / 20.8 | 1.1 / 2.3 / 5.5 | 1,146 / 1,172 per s |
| 1,600 `bots` | `inspect` | 18.0 / 25.5 / 33.5 | 2.4 / 4.8 / 6.9 | 509 / 903 per s |
| 320 `history_search` of `*` | `inspect` | 1.2 / 1.7 / 63.4 | 1.1 / 2.1 / 11.0 | 3 / 8 per s |
| none | `bots` | 3.8 / 5.1 / 14.7 | 3.5 / 4.5 / 10.2 | |
| 8,000 `history_nodes` | `bots` | 11.4 / 15.0 / 26.4 | 4.3 / 6.6 / 21.3 | 957 / 1,195 per s |
| 320 `history_search` of `*` | `bots` | 4.5 / 7.0 / 94,543 | 4.7 / 364 / 465 | 3 / 7 per s |

The search row is the one #391 named: on main a `bots` listing queued on
the one reader behind every search already sent, and the first probe
waited 95 s. Now it waits for a free seat, behind at most the searches
already running. Searches no longer wait for each other either, so the
flood finishes in 44 s rather than 101 s. Main already answered searches
off the loop, which is why `inspect` was quiet there; floods of history
pages and listings, which main answered in the loop, held every other
session's request behind one read each.

A lone session pipelining cheap reads pays for the hand-off: one read at a
time, each through the lane and back. The original single-session floods
(210 bots, shallow histories, probe `inspect`):

| Flood (1 session) | Base probe | Head probe | Flood rate, base / head |
| --- | ---: | ---: | ---: |
| 5,000 `inspect` | 1.0 / 1.9 / 10.5 | 1.0 / 1.5 / 5.1 | 6,050 / 4,813 per s |
| 5,000 `events` | 1.1 / 1.7 / 4.0 | 1.0 / 1.5 / 5.7 | 4,897 / 2,204 per s |
| 1,000 `bots` | 5.8 / 8.3 / 9.4 | 1.3 / 2.4 / 14.2 | 667 / 524 per s |
| 2,500 `create` + `delete` | 5.2 / 7.7 / 30.6 | 3.5 / 5.4 / 13.4 | 974 / 951 per s |

So a session that pipelines thousands of `events` pages gets about half
the rate it had, in exchange for no other session waiting behind them.
Several sessions reading at once get more than before in total, since
reads now run side by side. Each reader connection keeps its own 2 MiB
page cache and statement cache.

## History reads reach any ancestor in O(log n) (#472)

`history_nodes` and `history_items` used to walk a bot's lineage node by
node: an oldest-first page ordered the whole ancestry past its floor
before its `LIMIT`, checking `from` walked from the head to it, and a
batch of items walked from the head to the oldest one asked for. Each
node now has a narrow `lineage` row (parent, depth, a skip pointer chosen
as Bitcoin Core's block index chooses `pskip`, and its turn's start),
written by the insert that writes the node, so those reads take O(log n)
point lookups. A page also stops at 256 KiB sent.

A synthetic store of one bot with 2,000 turns of ten 2 KB nodes (20,000
nodes, 77.5 MiB), release build, main 16a9324 against the branch, two
alternating runs each (2026-10-31, the cloud container):

| Measure | Main | Branch |
| --- | ---: | ---: |
| writes, µs per node (each its own commit) | 906, 956 | 1,008, 1,022 |
| store size, MiB | 77.5 | 77.7 |
| newest page of 400, ms | 0.75, 0.74 | 1.06, 0.89 |
| oldest-first page after the first 10%, ms | 50.5, 48.6 | 1.4, 1.2 |
| oldest-first page after half, ms | 28.4, 29.1 | 1.3, 1.2 |
| page from an early node, ms | 44.8, 43.2 | 0.96, 0.86 |
| one early item, ms | 48.0, 48.1 | 0.61, 0.95 |
| 100 items spread over the history, ms | 46.9, 58.7 | 4.4, 6.5 |

The deep reads no longer grow with the history: they are 30 to 80 times
faster here, and the gap widens with depth. A write costs about 7 to 11%
more, mostly the lineage row's page in the same commit plus a skip walk of
O(log n) point reads, and storage grows about 10 bytes a node. The newest
page costs about 0.2 ms more, for sizing the page against its byte budget.
Stores from before schema 73 place every node when they open, in one pass
in id order with the places held in memory.

The write side under the hot-path screens, from the Perf workflow on the
pull request (GitHub runner, base main 30845ba against head 9a49159,
alternating rounds, medians):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 45.728 | 46.527 | +1.7% |
| admission | burst submit p99, ms | 6.214 | 6.152 | -1.0% |
| completion | release to terminal p99, ms | 16.832 | 17.781 | +5.6% |
| footprint | idle RSS, MiB | 20.059 | 20.152 | +0.5% |
| footprint | per idle bot, KiB | 1.506 | 1.42 | -5.7% |
| footprint | RSS after a turn each, MiB | 27.76 | 28.107 | +1.3% |
| footprint | CPU per turn, ms | 1.592 | 1.64 | +3.0% |
| lifecycle | CPU, s | 1.38 | 1.32 | -4.3% |
| lifecycle | p95 turn, ms | 586.813 | 589.251 | +0.4% |
| lifecycle | peak RSS, MiB | 26.826 | 26.877 | +0.2% |

Store jobs per turn held at about 7.5 on both sides (the lineage row rides
the node's own insert, so no job is added), and nothing passed the gate's
15% line; per-round completion p99s on both sides ran from about 16 to
20 ms, so its +0.9 ms is inside the noise. The extra per-write work shows in the
single-commit microbenchmark above and not at fleet scale, where group
commits carry it.

## Replays off the writer and the subscription lock

A `follow` replays its history in pages before it goes live. Each page
used to be a job on the storage worker, read while holding the
subscription's lock, so a client catching up from the first event put
hundreds of reads in front of every write and every other request that
needs the worker. Pages now come from the reader pool, sharing the
observation lane's seats (all but one reader, across every replay at
once), with no lock held while they read. Only the switch to live stays on
the worker, as one job that reads at most one event: if an event landed
since the last page it reads another page, and otherwise it marks the
follow live, so nothing committed between the two modes is lost.

`bench/fair_queuing.py` gained a `follow` flood: sessions that each follow
`*` from the first event and wait for `follow_live`. 4-core Linux
container, 210 bots each with 10 turns of 64 KiB prompts, 4 flooders with
4 replays each (16 whole-store replays, 132,032 events delivered), probe
`inspect` (a worker job) p50 / p95 / max in ms, base main 1413f05 against
the head, two alternating runs each:

| Flood | Base probe | Head probe | Flood, base / head |
| --- | ---: | ---: | ---: |
| none | 1.2 / 1.6 / 16.3, 1.3 / 1.7 / 3.7 | 1.1 / 1.4 / 21.1, 1.2 / 1.5 / 5.6 | |
| 16 replays of `*` | 10.0 / 36.5 / 49.3, 1.4 / 42.9 / 49.3 | 1.2 / 14.5 / 25.7, 1.4 / 16.4 / 20.7 | 1.37, 1.41 / 1.05, 1.13 s |
| 8,000 `history_nodes` (control) | 1.5 / 2.6 / 5.5, 1.4 / 2.8 / 4.9 | 1.4 / 2.8 / 6.6, 1.4 / 2.7 / 7.9 | 4.27, 4.05 / 4.05, 4.09 s |

The probe's p95 behind the replays falls from about 40 ms to about 15 ms
and its worst case halves, while the replays themselves finish about 20%
sooner, since their pages now run side by side. The worker now sees one
small job per replay, so what is left of the p95 is most likely the
container's four cores busy encoding and sending 132,000 events beside
the probe. The history flood, which this change
does not touch, is the control and holds still.

## Lasting processes under one cap, terminals killed whole (#562)

Terminals and detached commands now share one `--max-lasting` cap. A
terminal takes its permit before it spawns. A kill sweeps the command's
whole session, and a terminal read holds back a secret field's value
until it ends. The Perf workflow's matched screen, base main d617c75
against the PR head e58304f, on the GitHub runner (2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 46.117 | 45.963 | -0.3% |
| admission | burst submit p99, ms | 6.528 | 6.343 | -2.8% |
| completion | release to terminal p99, ms | 17.337 | 17.419 | +0.5% |
| footprint | idle RSS, MiB | 20.07 | 20.137 | +0.3% |
| footprint | per idle bot, KiB | 1.53 | 1.404 | -8.2% |
| footprint | RSS after a turn each, MiB | 27.799 | 27.979 | +0.6% |
| footprint | CPU per turn, ms | 1.625 | 1.622 | -0.2% |
| lifecycle | CPU, s | 1.395 | 1.375 | -1.4% |
| lifecycle | p95 turn, ms | 582.885 | 582.713 | -0.0% |
| lifecycle | peak RSS, MiB | 26.797 | 26.783 | -0.1% |

Store jobs per turn held at about 7.5. These benches run no terminal, so
the terminal read itself was timed separately, in a release build on a
4-core Linux container. Three credentials and three secret fields were
set, and each read decoded, held back and redacted a buffer the way a
`write_stdin` read does. Two alternating rounds:

| Read | Base, µs | Head, µs |
| --- | ---: | ---: |
| 64 KiB of `ls -l` lines, ending in a prompt | 822 / 801 | 818 / 791 |
| one 26-byte line | 1.41 / 1.41 | 1.55 / 1.42 |

The field scan looks at the last 4 KiB at most, and the copy of the
opening covers only a field's name and separator, so the cost of a read
stays with the redaction it already did. The session sweep runs once per
terminal or detached command, at its end, off the runtime thread.

## Private per-bot sockets for long daemon addresses

November 17, 2026. Matched offline release builds on macOS arm64 against `7860d0e5`. SHA-256 prefixes were `fa68990710aa` (base) and `70d3854dd265` (candidate).

The Linux sandbox CLI integration passed with the previously failing store path, and the listener lifetime test passed using an explicit 98-byte daemon address. The main socket keeps its configured address. Other daemons derive the same per-bot folder for their sandbox rules.

Both sides used 6.001 store jobs per turn in all four footprint trials. Admission and completion operation counts also matched. The initial footprint CPU medians crossed the 15% warning threshold (0.429 to 0.509 ms per turn). The footprint bench uses stdio and does not open per-bot sockets. In two additional socket-branch trials CPU was 0.442 and 0.419 ms per turn. The paired base trials were 0.416 and 0.443 ms per turn. This screen gives no sustained CPU gain or loss estimate.

The table gives medians after warmup. The base ran first and last across two blocks. Each side contributed six 32-bot admission and completion trials, four 1,000-bot footprint trials, and two 32-bot socket echo lifecycle trials.

| Benchmark | Measure | Base | Candidate |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 22.584 | 25.327 |
| admission | burst submit p99, ms | 2.341 | 2.395 |
| completion | release to terminal p99, ms | 5.434 | 5.220 |
| footprint | idle RSS, MiB | 13.523 | 13.500 |
| footprint | per idle bot, KiB | 2.528 | 2.536 |
| footprint | RSS after a turn each, MiB | 37.289 | 38.695 |
| footprint | CPU per turn, ms | 0.429 | 0.509 |
| lifecycle | CPU, s | 0.373 | 0.328 |
| lifecycle | p95 turn, ms | 600.258 | 600.890 |
| lifecycle | peak RSS, MiB | 27.750 | 26.672 |

## A bot's socket listens while it is used (#563)

A sandboxed bot's own socket now listens only while a share in it is
held: by its turn's policy, or by a running command's sandbox hold. It
closes 30 s after the last share goes. All the bots' graces wait in one
daemon-wide queue, which one task sleeps on, and they are checked and
unlinked off the runtime thread. A bot that never runs a sandboxed
command pays nothing; one that does pays one refcount per command and
one queue entry per last drop. The Perf workflow's matched screen, base
main ee94271 against the PR head 27a842c, on the GitHub runner
(2026-10-31):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 36.104 | 35.656 | -1.2% |
| admission | burst submit p99, ms | 4.065 | 4.03 | -0.8% |
| completion | release to terminal p99, ms | 12.768 | 12.083 | -5.4% |
| footprint | idle RSS, MiB | 20.18 | 19.771 | -2.0% |
| footprint | per idle bot, KiB | 1.596 | 1.482 | -7.1% |
| footprint | RSS after a turn each, MiB | 28.031 | 28.76 | +2.6% |
| footprint | CPU per turn, ms | 1.209 | 1.179 | -2.5% |
| lifecycle | CPU, s | 1.08 | 1.075 | -0.5% |
| lifecycle | p95 turn, ms | 724.404 | 600.866 | -17.1% |
| lifecycle | peak RSS, MiB | 27.516 | 27.018 | -1.8% |

Store jobs per turn held at about 7.5. These benches run unsandboxed, so
their path differs only by an `Option` that stays `None`. The lifecycle
p95 drop is the runner's: the base read 724 ms here against 583 ms on
the #562 screen. What the change is for is descriptors: before it, every
bot that had ever run a sandboxed command kept a listening socket and an
accept task until the bot was deleted. Now only bots in use, or within
30 s of their last use, keep one.

## Terminal polls park their turn (#567)

A terminal read longer than the bot's `approval_hold_ms` now waits live
only for the hold. After that its turn parks on the terminal's handle,
as `wait` parks, and resumes when the command ends or the read's time
runs out. A parked read holds no task and no active slot. It costs one
`suspend` and one resume, the same store jobs a parked `wait` takes,
and only reads past the hold pay them. Every other call's path differs
by one match guard. The Perf workflow's matched screen, base main
64590ae against the PR head a0e37bc, on the GitHub runner (2026-11-01):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 46.041 | 45.811 | -0.5% |
| admission | burst submit p99, ms | 6.561 | 6.348 | -3.2% |
| completion | release to terminal p99, ms | 17.35 | 17.782 | +2.5% |
| footprint | idle RSS, MiB | 20.23 | 20.07 | -0.8% |
| footprint | per idle bot, KiB | 1.426 | 1.578 | +10.7% |
| footprint | RSS after a turn each, MiB | 27.936 | 27.734 | -0.7% |
| footprint | CPU per turn, ms | 1.623 | 1.611 | -0.7% |
| lifecycle | CPU, s | 1.395 | 1.39 | -0.4% |
| lifecycle | p95 turn, ms | 586.408 | 585.136 | -0.2% |
| lifecycle | peak RSS, MiB | 26.924 | 27.072 | +0.6% |

Store jobs per turn held at about 7.5. These benches make no terminal
calls. The per-idle-bot figure moves by 150 bytes, inside the range
the head's own runs spread over (1.36 to 1.76 KiB), and the change
adds no per-bot state. What the change is for is slots: before it, a
bot polling a long build held an active slot and a task for every
second it waited. Now, past the hold, it holds a `waiting` row. The
head after a0e37bc changes only tests.

## A planned stop parks running turns (#565)

A turn now reads the daemon's stopping flag, one relaxed atomic load, at
the top of each model round, again just before each model call, before
each call a round runs in order, and as each call of a parallel batch
starts. No store job is added to a turn that is not stopping; the park
itself is the pull cord's one job. The other checks, before a gated
call starts, before a model call's retry and before a cache refresh, run
only on those paths.

The Perf workflow's screen, run here by hand: 4-core Linux container,
base main d617c75 against the head on the same base, both release builds,
two alternating rounds as `.github/workflows/perf.yml` runs them
(`bench.admission_burst` and `bench.completion_burst` 5 runs each,
`bench.footprint` 2, `bench.lifecycle` 32-bot socket echo 1), medians:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 74.8 | 72.4 | -3.2% |
| admission | burst submit p99, ms | 10.6 | 11.7 | +10.5% |
| completion | release to terminal p99, ms | 31.5 | 25.9 | -17.7% |
| footprint | idle RSS, MiB | 20.2 | 20.4 | +1.1% |
| footprint | per idle bot, KiB | 1.44 | 1.49 | +3.9% |
| footprint | RSS after a turn each, MiB | 28.6 | 28.6 | +0.2% |
| footprint | CPU per turn, ms | 2.40 | 2.53 | +5.2% |
| lifecycle | CPU, s (5 rounds) | 2.40 | 2.53 | +5.4% |
| lifecycle | p95 turn, ms | 633 | 610 | -3.6% |
| lifecycle | peak RSS, MiB | 27.0 | 27.0 | -0.1% |

Store work per turn is the same on both: every counted operation in the
admission, completion and footprint benches matches, and footprint's store
jobs per turn are 7.48-7.50 on the base and 7.47-7.51 on the head (how
jobs fall into group commits moves with timing). No timing passes the
gate's warning (15% on the median with no overlap). Lifecycle CPU's two
head runs both came out above the base's two, so it ran three more
alternating rounds: across five, the base spans 2.20-2.53 s and the head
2.30-2.64 s, and the medians are 5% apart. The burst p99 runs overlap the
same way (base 8.3-14.3 ms, head 9.1-15.2 ms). A relaxed load per round
is nanoseconds against a turn's milliseconds, so these moves are taken as
the container's noise.

## Request bytes read on credit

`bench/ingress_credits.py`: 400 clients connect to one socket daemon and each
sends a 4 MiB request line, a padded `inspect`. With `--stall-s 5` each sends
all of its line except the newline, and ends it five seconds later, as a slow
client would. A probe session times a short `inspect` every 5 ms. The
measurements are the daemon's peak resident memory (`VmHWM`) while the lines
stall and the probe's p95 over the whole flood. The machine is a 4-core Linux
container with 15 GiB of memory, so the default bound is a sixteenth of that,
about 1 GiB. Base is main with #560 (2661e5b).

| Daemon | Resident while stalled | Probe p95 | Flood |
| --- | ---: | ---: | ---: |
| base | 1,629 MiB | 6.0 ms | 10.4 s |
| head, default bound (about 1 GiB) | 464 MiB | 3.4 ms | 11.6 s |
| head, `--max-input-bytes 67108864` | 52 MiB | 19.0 ms | 12.3 s |

On base, each stalled reader keeps its partial line, so memory grows with the
number of clients. On head, a line that runs past 4 KiB waits for 8 MiB of
credit before it reads further. Only as many lines as the bound covers read at
once, and the others wait in their sockets' kernel buffers. At the default
that is about 120 lines of 4 MiB. Under the small bound the probe's p95 rises
to 19 ms, because the lines are read a few at a time across the whole flood.
Every request is still answered.

When the clients do not stall (1,000 clients sending 4 MiB lines at once), the
small bound held peak memory at 57 to 58 MiB in two runs. Base peaked at 45 MiB
in one run and 175 MiB in the other. In that test the senders, not the daemon,
limit how much is in flight.

An earlier version took credit 64 KiB at a time. In that version, 1,000 long
lines under the 64 MiB bound each held part of the credit they needed and
waited for the rest, so they deadlocked. That is why a line past its first
4 KiB now waits for all of its credit at once.
`long_lines_past_the_budget_together_all_get_in` is the regression test.

The Perf workflow's matched screen of the ordinary request path, base
main ec88749 against the PR head b739e2c, on the GitHub runner
(2026-11-01):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 45.908 | 46.601 | +1.5% |
| admission | burst submit p99, ms | 6.235 | 6.34 | +1.7% |
| completion | release to terminal p99, ms | 17.237 | 17.611 | +2.2% |
| footprint | idle RSS, MiB | 20.277 | 20.07 | -1.0% |
| footprint | per idle bot, KiB | 1.526 | 1.556 | +2.0% |
| footprint | RSS after a turn each, MiB | 28.279 | 27.814 | -1.6% |
| footprint | CPU per turn, ms | 1.617 | 1.614 | -0.2% |
| lifecycle | CPU, s | 1.4 | 1.395 | -0.4% |
| lifecycle | p95 turn, ms | 583.638 | 587.636 | +0.7% |
| lifecycle | peak RSS, MiB | 27.02 | 26.85 | -0.6% |

Every request line under 4 KiB, which is every line these benches send,
takes one uncontended semaphore permit before its read and gives it back
when the service takes the request up. No measure moves past 2.2%, inside
the runner's spread between screens (release to terminal read 17.35 and
17.24 ms on the base across the last two), and store jobs per turn held
at about 7.5.

## Redaction cost by size (#316)

This measures `Credentials::redact` in release mode with the CLI's default
fields (`agent_client::SECRET_FIELDS`), the `PRIVATE KEY` block, and eight
credentials, over prose that mentions `password` and `key:` on every line.
Each figure is the mean of 20 runs on a 4-core Linux container.

| Output | 4 KiB | 16 KiB | 64 KiB | 256 KiB | 1 MiB | 4 MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Redaction | 0.04 ms | 0.13 ms | 0.49 ms | 2.2 ms | 7.7 ms | 35 ms |

Output up to 64 KiB is still redacted inline, which costs at most half a
millisecond. Anything larger goes to `spawn_blocking` under a byte budget of
two of the largest results per logical CPU. A busy fleet's 1 MiB shell
outputs and 4 MiB pages therefore no longer stall the daemon's runtime for
8 to 35 ms each.

The matched screen (CI `screen` job, base 33f5e38 against head 4cfe08a,
two alternating rounds on one runner) shows nothing moving outside the
runner's spread. No store-work count changed, since the change only moves
where redaction runs. The screen's outputs are all under 64 KiB and stay
inline, so it measures the cost the change adds to every tool result: one
`Arc` clone of the credential set and a length check.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.789 | 29.862 | +0.2% |
| admission | burst submit p99, ms | 3.299 | 3.072 | -6.9% |
| completion | release to terminal p99, ms | 8.971 | 8.822 | -1.7% |
| footprint | idle RSS, MiB | 20.506 | 20.4 | -0.5% |
| footprint | per idle bot, KiB | 1.352 | 1.454 | +7.5% |
| footprint | RSS after a turn each, MiB | 28.4 | 28.268 | -0.5% |
| footprint | CPU per turn, ms | 0.934 | 0.884 | -5.3% |
| lifecycle | CPU, s | 0.865 | 0.845 | -2.3% |
| lifecycle | p95 turn, ms | 577.489 | 578.919 | +0.2% |
| lifecycle | peak RSS, MiB | 27.01 | 27.031 | +0.1% |

The per-idle-bot figure is about a tenth of a KiB on a 1.4 KiB measure,
which is within that figure's spread between runs; this change adds no
per-bot state.

## A quiet lead's window reads only its own tasks (bots by maker)

`bench.sonny_screen` opens one quiet lead's Sonny in an 80x24 terminal. A
socket in front of the daemon's counts what the window asks for and what
it reads back, while 1,000 tasks of ten other leads run turns it has
nothing to do with. Before this change, the window paged every running
bot every three seconds and kept its own locally. Now it asks `bots` for
those its lead made (`created_by_id`), which come from the `bots_maker`
index. Each figure is one run on a 4-core Linux container with release
builds:

| Quiet window, 1,000 busy tasks elsewhere | Before | After |
| --- | ---: | ---: |
| Bytes read from the daemon, KiB/s | 34.41 | 0.02 |
| `bots` requests, /s | 0.59 | 0.34 |
| Sonny CPU, ms/s | 7.49 | 5.03 |
| Sonny peak RSS, MiB | 18.4 | 18.1 |

Each page now holds that lead's own running tasks, which is none here, so
what the window reads no longer grows with the fleet. The Perf workflow
now runs this bench on `sonny/**` and `client/**` changes too. It also
covers the lookout at 10, 100 and 1,000 subscribers and a sky replay of
the hour at 512x, and like the daemon's timings it warns rather than
fails.

The Perf workflow's matched screen, base `main` against this branch at
dfd5509, three alternating rounds each on a GitHub runner (medians):

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Quiet window reads, KiB/s | 29.745 | 0.61 | -97.9% |
| Quiet window requests, /s | 0.6 | 0.445 | -25.8% |
| Quiet window CPU, ms/s | 4.12 | 3.705 | -10.1% |
| Quiet window RSS, MiB | 20.2 | 18.7 | -7.4% |
| Lookout CPU per 1k deltas at 1,000, ms | 10.46 | 10.26 | -1.9% |
| Lookout note p95 at 1,000, ms | 12199.0 | 11627.5 | -4.7% |
| Sky replay CPU per 1k lines, ms | 7.875 | 7.81 | -0.8% |
| Sky replay RSS, MiB | 65.7 | 80.35 | +22.3% |
| Daemon CPU per turn, ms | 1.198 | 1.164 | -2.8% |
| Lone submit CPU, ms | 36.139 | 35.855 | -0.8% |
| Burst submit p99, ms | 4.192 | 4.089 | -2.5% |

The daemon's own timings did not move. The sky's peak RSS warned. A
replay keeps the events it played to step back through, so its peak most
likely follows how much history the fleet wrote in the screen's fixed
time (this side's last round read 40,412 lines). Its CPU per line is
unchanged, and nothing in this change touches the sky.

The same run shows the next limit at 1,000 subscribers: of 5,000 task
turns that ended, the leads' notes named 660 within the ten seconds after
the load, at a p95 of 20 s. At 100 subscribers they named every one, at a
p95 of 2.8 s. A lead takes its notes one turn at a time, so a hundred
tasks finishing together queue behind each other. That is the lookout's
batching question, not the daemon's.

## Daemon limits from the config, and a load gate (#575)

Every tool round now asks the load gate whether its commands may start,
and a round's parallel batch is formed before that check. With no gate
(`serve` alone, as the screen runs it) the check is one `Option` test per
call; with one, a borrow of a `watch` value and a semaphore count. Parks
on the gate are one commit, as a verdict park is, and the waker reads the
store only after a turn parks.

The Perf workflow's matched screen, base `main` against this branch at
f933397, three alternating rounds each on a GitHub runner (medians):

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 30.129 | 30.134 | +0.0% |
| Burst submit p99, ms | 3.113 | 3.084 | -0.9% |
| Release to terminal p99, ms | 8.919 | 8.62 | -3.3% |
| Idle RSS, MiB | 20.34 | 20.396 | +0.3% |
| Per idle bot, KiB | 1.448 | 1.526 | +5.4% |
| RSS after a turn each, MiB | 28.805 | 28.506 | -1.0% |
| Daemon CPU per turn, ms | 0.93 | 0.901 | -3.1% |
| Lifecycle CPU, s | 0.9 | 0.84 | -6.7% |
| Lifecycle p95 turn, ms | 589.565 | 585.295 | -0.7% |
| Lifecycle peak RSS, MiB | 27.223 | 27.314 | +0.3% |

Nothing moved past noise. Per idle bot rose by 0.08 KiB, within the
footprint bench's spread from run to run; the change adds nothing kept
per bot (the gate's state is one per daemon). The later commits on this
branch (the batch held whole, forbidden commands refused before the
gate, the gate's waiters in order) change only which branch a call
takes, not what runs on the hot path.

### The load gate on a busy machine

The screen above runs with no gate, so it says only that the check is
cheap. `bench/load_gate.py` turns the gate on. Sixteen workers on a
4-CPU box each run 15 turns back to back, and each turn runs one shell
command of fixed CPU work (`sum(range(2e7))`, about half a CPU second).
Every half second, three probes, each on its own connection, measure:

- a turn with no command (submit to end);
- a turn whose command is `true`, which the gate holds like any other;
- a `bots` request.

Each run starts once the 1-minute load is under 1. All runs use the same
build. Work commands get the shell's longest timeout and each records that
it finished; a run counts only if all 240 did, and in every run all did.

| Measure | No gate | `--max-load 4` (CPUs) | `--max-load 8` (CPUs × 2, the CLI's default) |
| --- | ---: | ---: | ---: |
| Work's wall time, s | 39.2 | 68.7 | 35.8 |
| Work commands running, mean | 15.2 | 6.2 | 15.2 |
| 1-minute load, max | 7.85 | 4.77 | 7.7 |
| `true` command, p50 / p95 ms | 89 / 140 | 80 / 9,956 | 77 / 126 |
| Turn with no command, p50 / p95 ms | 38 / 71 | 14 / 56 | 36 / 67 |
| `bots` request, p50 / p95 ms | 4.7 / 15.9 | 1.3 / 12.3 | 4.4 / 15.7 |
| Daemon CPU, s | 3.74 | 4.26 | 3.42 |

Results:

- **The gate costs the daemon almost nothing.** Its own thread spends no CPU. The storage writer spends 2.2 to 2.8 s, the runtime about 1 s and the readers 0.2 to 0.3 s; the gated run, which lasts 1.75× as long, spends about 0.5 s more, mostly in the writer.
- **At the CPU count, the gate holds the machine's load where it was set.** Turns that run no command get faster (p50 38 → 14 ms), and so do control requests (p50 4.7 → 1.3 ms). The cost is that the same work takes 1.75× as long. The 1-minute average trails what runs now, so the gate stays shut a while after the machine has room, as make's `-l` does. Short commands wait behind it (p95 10 s).
- **At the default of twice the CPUs, the gate never shut** in this burst of under 40 seconds, because the 1-minute load peaked at 7.7. It acts only on overload that lasts.

An earlier version of the screen polled `wait` every 20 ms per worker. That polling cost the daemon more than the gate did, and the cost grew with the longer gated runs. The screen now waits on each worker's own connection.

## An attached message waits only so long (#609)

Submission gains a `wait_ms` field kept on the turn's row, and an attach
that sends one lowers one daemon-wide deadline (an `Option<Instant>`
minimum, no store work). The run loop's look at that deadline reads the
due bots on a reader through the partial `turns_due` index, then one
writer job delivers at most 64 lapsed messages and reads the next
deadline; nothing runs per turn, and an attach without `wait_ms` costs
nothing new. The look arms only the due bots' running turns.

The Perf workflow's matched screen, base `main` against this branch at
8461a26, three alternating rounds each on a GitHub runner (medians):

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 36.692 | 36.786 | +0.3% |
| Burst submit p99, ms | 4.193 | 4.324 | +3.1% |
| Release to terminal p99, ms | 12.627 | 12.327 | -2.4% |
| Idle RSS, MiB | 20.615 | 20.648 | +0.2% |
| Per idle bot, KiB | 1.42 | 1.488 | +4.8% |
| RSS after a turn each, MiB | 28.32 | 29.377 | +3.7% |
| Daemon CPU per turn, ms | 1.204 | 1.211 | +0.5% |
| Lifecycle CPU, s | 1.1 | 1.08 | -1.8% |
| Lifecycle p95 turn, ms | 698.14 | 590.174 | -15.5% |
| Lifecycle peak RSS, MiB | 27.955 | 27.16 | -2.8% |

Nothing moved past noise, and the gate counted no more store work per
turn. Per idle bot and RSS after a turn rose within the footprint bench's
spread from run to run (#575 saw the same per-bot swing with no change to
what is kept per bot); the screen's benches send no attach, so none of
the new path runs in them beyond the submit field's parse. Sonny's rows
moved within their noise too.

## A resting bot hears its background commands end (#625)

`processes` gains `told` and `bot`, and a partial index `processes_untold`
on `(bot, id)` holds only the ended commands nothing collected or saw.
`finish` and `process_finish`, store jobs that already run, look in that
index for the bot (empty in the common case, so one probe) and, when it
holds the bot's, read the first batch in order and queue one note with how
each ended, never its output. A terminal's seen end
is one more UPDATE inside the `tool_finish` op that records its result. No
task, timer or per-bot memory is added; the run loop gains one `Notify` arm.

The Perf workflow's matched screen, base `main` against this branch at
5c9e615, on a GitHub runner:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 32.825 | 32.554 | -0.8% |
| Burst submit p99, ms | 4.795 | 4.917 | +2.6% |
| Release to terminal p99, ms | 10.543 | 10.288 | -2.4% |
| Idle RSS, MiB | 19.965 | 20.674 | +3.6% |
| Per idle bot, KiB | 1.696 | 1.326 | -21.8% |
| RSS after a turn each, MiB | 30.145 | 30.395 | +0.8% |
| Daemon CPU per turn, ms | 1.008 | 1.009 | +0.2% |
| Lifecycle CPU, s | 0.825 | 0.805 | -2.4% |
| Lifecycle p95 turn, ms | 579.087 | 579.7 | +0.1% |
| Lifecycle peak RSS, MiB | 27.24 | 27.354 | +0.4% |

Nothing moved past noise, and the gate counted no more store work per turn.
Idle RSS and per idle bot moved in opposite directions within the footprint
bench's spread from run to run, as #609 saw. The screen's benches run no
background commands, so the new path costs them only the empty index probe
at each finish. Sonny's rows moved within their noise too. The commit after
5c9e615 reads only the fields that say how a command ended, in a bounded
batch, so a note never loads a command's output.

## Held turns (#633)

`turns` gains a `held` column. `next_ready` now reads its ready row only
where `held IS NULL OR due_ms<=?`, still in id order, and a partial index
`turns_held` on `due_ms` holds only the ready rows that are held, for the
held turns' next deadline and `retry_held`. A turn is held only on a cause
a person can fix, and its bot's later turns wait behind it, so a bot keeps
at most one held row and ordinary dispatch reads the rows it did before.
A held call is a pace park that keeps one more field (`held_since_ms`).
Whether a hold may go on is one comparison against the bot's settings,
which the turn already holds. Nothing runs per turn when nothing is held.

The Perf workflow's matched screen, base `main` against this branch at
648002c, on a GitHub runner (medians of two alternating rounds each):

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 30.711 | 31.09 | +1.2% |
| Burst submit p99, ms | 4.244 | 4.106 | -3.2% |
| Release to terminal p99, ms | 9.645 | 9.634 | -0.1% |
| Idle RSS, MiB | 20.773 | 20.098 | -3.3% |
| Per idle bot, KiB | 1.306 | 1.682 | +28.8% |
| RSS after a turn each, MiB | 30.969 | 30.691 | -0.9% |
| Daemon CPU per turn, ms | 0.881 | 0.926 | +5.0% |
| Lifecycle CPU, s | 0.925 | 0.91 | -1.6% |
| Lifecycle p95 turn, ms | 612.467 | 587.842 | -4.0% |
| Lifecycle peak RSS, MiB | 27.453 | 27.148 | -1.1% |

The screen on 013e71d, whose daemon code is the same as 648002c's,
measured +1.2%, +3.5%, +1.2%, +0.7%, +3.0%, +1.8% and -0.1% on the first
seven rows, and +2.1%, -0.1% and -0.6% on the lifecycle rows. Nothing
moved past noise in either run, and the gate counted no more store work
per turn. Per idle bot swings run to run, as #575 and #609 saw, and it
moved the other way from idle RSS here. The benches hold no turn, so the new path costs them
only the `held IS NULL` test on the ready row they already read.

Sonny's rows moved within their noise, except the quiet window's reads
and requests. In one of the head's two rounds, the window counted the TUI's
own opening reads and one `configure` and `submit`, which landed after
the two seconds the bench waits for it to open. That round read 1.38 KiB/s,
and the other read 0.01. The window runs no lookout, which is where this
branch's other Sonny changes are, and the 013e71d screen measured 0.01
against 0.01. The lookout's CPU per 1k deltas at 10x1 doubled from one
tick to two of its clock (6.25 to 12.5 ms); the larger shapes moved under
8%.

## The lookout's notes at 1,000 tasks (#576)

The lookout read every finished turn's reply on its one connection. The
daemon answers one read at a time from each session, so at 1,000 tasks
those reads queued: the stream heard each turn end within about 20 ms, but
its reply was read 8 to 10 s later, and the note waited on it. The lookout
now reads on a pool of connections (one per logical CPU, as many readers as
the daemon keeps by default). A completed turn's reply is its checkpoint,
so it is read in one request instead of two. A note waits only for reads
that started before its news settled, and holds as many tasks as its bytes
allow, where it took 32 before.

The screen is repaired too. Shapes are leads × tasks per lead (`10x100` is
ten leads of a hundred tasks), and the load is a fixed number of rounds
(every task one turn each), so both builds face the same turns. A turn
counts as told by the first note at or after its end that names its task
at that turn or later, read from the lookout's own log. A note reaches
its lead when its own turn starts or, for a note a busy lead took into its
running turn (a steer, or an attach its next message carried), when that
turn absorbed it; the screen reports how many notes went each way and how
many never reached their lead. The gate now fails a head that leaves turns
untold where its base told them all.

One 4-CPU box, base `main` against this branch, four rounds of 1,000
turns each:

| Shape | Build | Note p95, s | Untold | Notes | Rounds took, s | Daemon CPU, s |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 10 × 100 | base | 18.2 | 160 | 30 | 10.1 | 17.0 |
| 10 × 100 | head | 3.5 | 0 | 40 | 16.2 | 25.9 |
| 100 × 10 | base | 14.6 | 0 | 118 | 12.2 | |
| 100 × 10 | head | 3.7 | 0 | 400 | 17.8 | |

What it costs: reading concurrently takes more of the daemon. In a second pair of runs split by thread, the readers took 6.9 s on base and 13.4 s on head, and the storage writer took 9.6 s and 12.8 s. That stretched the tasks' own rounds by about 45% on this CPU-bound box, where the synthetic model streams from the same four CPUs; real tasks mostly wait on their model. A build of the head with one connection (cap and settle changes kept) sat between the two: p95 13.4 s and 20.9 s of daemon CPU. The pool is what brings the notes in on time.

A rerun on today's `main` with the delivery count (same shapes, four rounds) told all 4,000 turns in each shape, with note p95 2.9 s at 10 × 100 and 4.2 s at 100 × 10. Every note reached its lead, all of them as a turn of their own: the screen's leads are idle between notes, so none was absorbed.

## Cached statements planned once again (SQLite 3.54)

#544 moved the bundled SQLite from 3.53.2 to 3.54.1. In 3.54, a join that
binds an `x = ?` value is marked to be planned again whenever that value
changes. rusqlite clears a statement's bindings each time it goes back to
the cache, and SQLite now takes that clearing as a change. So every reuse
of such a statement parsed and planned it again. `history_items` read
each item that way: 384 of 384 calls planned again, at about half a
millisecond each for its picture-stripping query. Both store connections
now turn on SQLite's query planner stability guarantee (QPSG), so a plan
no longer depends on bound values. The store never runs ANALYZE, so no
statistics could make a plan better for one value than another.

One plan did read a value: a GLOB pattern's literal prefix (`lead-*`)
bounded the name index, in `list`, history search and `usage`. Those
queries now write the bound out, `name >= prefix AND name < prefix ||
x'ff'`, so the plan keeps the range whatever the planner reads. On
100,010 names, a `m-*` page of five took 200,046 VM steps under the
guarantee without the bound, and 65 with it, against 47 before.

`bench.lifecycle` at concurrency 32 (three turns, 384 `history_items`
calls), timing each request from the client. Three runs each, alternated
on one 4-CPU box:

| Build | `history_items` total, ms | Resume, replay, item, fork, ms |
| --- | ---: | ---: |
| SQLite 3.53.2 (before #544) | 313–352 | 518–592 |
| SQLite 3.54.1, `main` | 655–880 | 870–1,133 |
| SQLite 3.54.1, QPSG | 275–378 | 466–649 |

No other request moved.

## One owner for the live turns, and a slot count that is one read (#692)

A turn's task gives up its slot before it submits its finish, so a client
that saw `turn_finished` can start the next turn at once, as it may already
delete the bot. The first cut counted slots by walking every live turn on
each capacity check, and the run loop checks capacity in three `select!`
guards per pass plus once per submit. `Actives` now owns the per-bot map,
every change to it goes through `start`, `remove` or `drain`, and it keeps
the count beside the map: one atomic add when a turn starts, one swap and
subtract when it gives its slot back, and one load per check, where `main`
read `HashMap::len`.

`bench.admission_burst`, run through its own `run()` to pass the bench's
64-bot cap, alternating `main` (before this change), the walking first cut
(5b170d2) and the head on one 4-CPU Linux box. Each run creates and holds
twice the bots in live turns: 64 at 32 bots, 2,000 at 1,000. Medians;
five rounds at 32 bots, thirteen at 1,000 for `main` and the head, five
for the walk:

| Bots (live turns) | Measure | `main` | Walk | Head |
| --- | --- | ---: | ---: | ---: |
| 32 (64) | Lone submit CPU, ms | 27.9 | 30.6 | 31.4 |
| 32 (64) | Burst submit CPU, ms | 11.2 | 11.0 | 11.4 |
| 32 (64) | Burst submit p99, ms | 4.64 | 4.58 | 4.46 |
| 32 (64) | RSS, MiB | 25.9 | 25.9 | 25.8 |
| 1,000 (2,000) | Lone submit CPU, ms | 854 | 848 | 880 |
| 1,000 (2,000) | Burst submit CPU, ms | 480 | 470 | 483 |
| 1,000 (2,000) | Burst submit p99, ms | 361 | 351 | 371 |
| 1,000 (2,000) | Burst create p99, ms | 250 | 264 | 256 |
| 1,000 (2,000) | RSS, MiB | 122.2 | 122.1 | 122.2 |

Every head row sits inside `main`'s range: lone submit CPU at 1,000 bots
ran 753–933 ms on `main` and 835–959 on the head, burst submit CPU 454–499
and 459–537. The walk did not show at 2,000 live turns either; a pass over
2,000 entries is microseconds against a submit's store work. The count
removes it anyway, so nothing on the hot path grows with the fleet.

The Perf workflow's matched screen, base `main` against this branch at
d85dfd9 (the count, merged with `main`), on a GitHub runner:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 40.126 | 41.122 | +2.5% |
| Burst submit p99, ms | 6.306 | 6.354 | +0.8% |
| Release to terminal p99, ms | 13.782 | 13.985 | +1.5% |
| Idle RSS, MiB | 20.795 | 20.795 | +0.0% |
| Per idle bot, KiB | 1.584 | 1.51 | -4.7% |
| RSS after a turn each, MiB | 30.613 | 29.885 | -2.4% |
| Daemon CPU per turn, ms | 1.276 | 1.293 | +1.3% |
| Lifecycle CPU, s | 1.16 | 1.195 | +3.0% |
| Lifecycle p95 turn, ms | 579.333 | 581.458 | +0.4% |
| Lifecycle peak RSS, MiB | 27.678 | 27.338 | -1.2% |

Nothing moved past noise, and the gate counted no more store work per
turn. Sonny's rows moved within their noise.

## Context windows by model, and what each compaction left (#718)

A turn now reads the window the person set for its model before the
provider's listing: one walk over the `--context-window` patterns, most
specific first, and one `PROVIDER/MODEL` string, once per turn (the window
is kept in a `OnceLock`, as before). Each compaction adds a small `trigger`
object to its `compacted` event and the store a `room_bytes` beside it; a
summary longer than its limit makes another model call only where it used
to end the compaction. No store job is added on a turn's path.

The Perf workflow's matched screen, base `main` (be1a3bb) against this
branch at 64d82cd, on a GitHub runner:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 42.273 | 41.595 | -1.6% |
| Burst submit p99, ms | 6.713 | 6.441 | -4.1% |
| Release to terminal p99, ms | 14.704 | 14.241 | -3.2% |
| Idle RSS, MiB | 20.941 | 20.912 | -0.1% |
| Per idle bot, KiB | 1.5 | 1.372 | -8.5% |
| RSS after a turn each, MiB | 30.283 | 28.785 | -4.9% |
| Daemon CPU per turn, ms | 1.309 | 1.308 | -0.1% |
| Lifecycle CPU, s | 1.235 | 1.215 | -1.6% |
| Lifecycle p95 turn, ms | 583.926 | 583.07 | -0.1% |
| Lifecycle peak RSS, MiB | 27.189 | 27.375 | +0.7% |

Nothing moved past noise, and the gate counted no more store work per
turn. Sonny's rows moved within their noise (this change does not touch
Sonny's code).

What a compaction leaves, from `tests/test_turn_compaction.py`'s drive (a
lead's turns of four shell rounds, every summary the full 64 KiB it may
take, the scripted model counting the bytes per token given):

| Window | Bytes a token | Instructions | Round | Threshold | Kept target | View after | Room, 2nd to 20th |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 200K | 4 | 42 KB | 36 KB | 625 KB | 208 KB | 341 KB | 283 KB (~70K tokens) |
| 1M | 1 | 17 KB | 63 KB | 882 KB | 294 KB | 620 KB | 262 KB |

The room is the same after the twentieth compaction as after the second:
the pinned prefix is bounded (summary, kept prompts, note). At 1M the kept
tail ran past its target by about one turn, since a cut lands on a turn's
prompt or a round start of the newest turn.

## Readers opened as reads wait for them

The store opened one reader connection per CPU at start, each on its own
thread with its own 2 MiB SQLite page cache, so a quiet daemon paid for a
pool sized for a busy one, and every reader's cache filled with whatever
the deepest reads had paged in. Now one reader opens with the store; one
more opens when a read is queued with no reader waiting for it, up to
`--max-readers`; one past the first closes after 30 seconds without a read
(a pool's idle timeout, as HikariCP and Go's `database/sql` keep a floor
and close the rest). The open readers share one 2 MiB page cache budget,
each resizing its share when the pool changes: an idle reader at once, a
busy one as its read ends, since only its own thread may touch its
connection. A read in flight keeps the share it began with, so staggered
overlapping reads can briefly hold more than the budget, never more than
each reader's share when its read began. Since any write clears a WAL
reader's cache, under load a share outlives little more than one read.

`bench.store_load` (added in the prompt-openings change), alternating
`main` (be1a3bb) and this branch on one 4-CPU Linux box, 40 s idle between
the bursts so extra readers close. 32 KiB prompts in a 128 KiB window, 12
turns per live bot per burst; two runs each at `today` and `heavy`, one at
`team`; threads are the daemon's:

| Point | Measure | `main` | On demand |
| --- | --- | ---: | ---: |
| today (100 bots, 10 live) | RSS at start, MiB / threads | 21.4 / 6 | 20.8 / 3 |
| today | Peak RSS, MiB | 31.3, 30.8 | 31.6, 30.9 |
| today | Threads after 40 s idle | 6 | 3 |
| today | Daemon CPU, s | 2.73, 2.85 | 2.66, 2.94 |
| today | Short read p95 during the burst, ms | 4.2, 4.2 | 2.9, 3.8 |
| heavy (100 bots, 50 live) | Peak RSS, MiB | 37.1, 36.8 | 33.8, 33.7 |
| heavy | Daemon CPU, s | 11.8, 13.1 | 12.0, 13.7 |
| heavy | Turn p95, ms | 236, 236 | 233, 279 |
| heavy | Short read p95 during the burst, ms | 7.7, 8.3 | 8.1, 9.1 |
| team (2,000 bots, 200 live) | Peak RSS, MiB | 41.4 | 34.6 |
| team | Daemon CPU, s | 63.8 | 62.3 |
| team | Turn p95, ms | 1,155 | 1,033 |
| team | Short read p95 during the burst, ms | 19.3 | 17.6 |
| team | Second Sky open under load, ms | 431 | 192 |

With `--max-readers 12` (one per CPU on a 12-CPU machine), 32 live bots of
32, 30 turns per burst, 64 KiB prompts in a 256 KiB window: peak RSS 62.9
→ 38.2 MiB, RSS after 40 s idle 48.6 → 33.0 MiB with 14 → 3 threads,
daemon CPU 22.8 → 18.8 s, turn p95 171 → 157 ms, short read p95 13.2 →
11.5 ms. Latency elsewhere stays within the runs' spread; the pool widened
to what the reads asked for (7 threads at the 4-CPU points, 10 of 14 at
`--max-readers 12`).

The AGENTS.md hot-path screen (`bench.admission_burst`, `bench.completion_burst`
and `bench.lifecycle` at `--repeat 5`, `bench.footprint` at `--repeat 2`,
two rounds alternating with `main` on the same box, compared by
`bench.perf_gate`): store work per turn is the same, and nothing passes
the gate's 15% warning.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.447 | 45.0 | +3.6% |
| admission | burst submit p99, ms | 6.366 | 6.291 | -1.2% |
| completion | release to terminal p99, ms | 13.144 | 12.338 | -6.1% |
| footprint | idle RSS, MiB | 21.1 | 20.412 | -3.3% |
| footprint | per idle bot, KiB | 1.488 | 1.51 | +1.5% |
| footprint | RSS after a turn each, MiB | 30.205 | 30.449 | +0.8% |
| footprint | CPU per turn, ms | 1.353 | 1.219 | -9.9% |
| lifecycle | CPU, s | 1.185 | 1.135 | -4.2% |
| lifecycle | p95 turn, ms | 587.629 | 589.372 | +0.3% |
| lifecycle | peak RSS, MiB | 27.756 | 27.377 | -1.4% |
## Taken calls

`take_call` (protocol 49, schema 79) records when a client takes a
client-answered call, before it runs it, so no call runs twice. On the
daemon it is one keyed update of the call's `answers` row through the
unique `(turn, call_id)` index, so its cost doesn't grow with the number of
bots or waiting calls. Sonny's tool host adds one take, and so one commit,
to each call it runs, on top of the about three that call already costs
(start, answer, result). The daemon's own tools don't change. The upgrade
marks the calls an older host left unanswered with one `UPDATE` in the
migration, and nothing later.

Measured directly on a file-backed store in a release build: 2,000 takes
in 316 ms (0.16 ms and one commit each, about 6,000 a second on one
writer), and a full `tool_calls` listing of 2,000 waiting calls, `taken_ms`
included, in 6 ms.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner): store work per turn is the same. The
gate's one warning, the lookout's note p95 at 100x10, is on a path that
neither sends nor reads a take; the same measure at 10x100 moved +0.7%.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 42.371 | 40.038 | -5.5% |
| admission | burst submit p99, ms | 6.169 | 6.395 | +3.7% |
| completion | release to terminal p99, ms | 14.419 | 14.132 | -2.0% |
| footprint | idle RSS, MiB | 20.59 | 20.715 | +0.6% |
| footprint | per idle bot, KiB | 1.406 | 1.492 | +6.1% |
| footprint | RSS after a turn each, MiB | 29.342 | 30.562 | +4.2% |
| footprint | CPU per turn, ms | 1.307 | 1.289 | -1.4% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 11.815 | 11.0 | -6.9% |
| sonny | lookout note p95 at 10x100, ms | 2655.5 | 2675.0 | +0.7% |
| sonny | lookout note p95 at 100x10, ms | 2457.0 | 2920.5 | +18.9% |
| sonny | quiet window CPU, ms/s | 4.95 | 4.31 | -12.9% |
| sonny | sky replay CPU per 1k lines, ms | 13.73 | 13.645 | -0.6% |
| lifecycle | CPU, s | 1.235 | 1.185 | -4.0% |
| lifecycle | p95 turn, ms | 584.283 | 579.215 | -0.9% |
| lifecycle | peak RSS, MiB | 27.512 | 27.596 | +0.3% |


## Budgets count work (#729)

Each model call's usage commit now also adds the call's work to the turn
and the bot and stores the node its calls have read through (`bots.work`,
`work_read`; `turns.work`), as more columns in the two cached UPDATEs
that already recorded its usage, with no new statement and no new store
job. A turn's finish returns its `limited` column from the UPDATE that
already ends it. The check for a spent budget is arithmetic on the bot the
turn already holds.

The first screen of this branch showed daemon CPU per turn in
`bench.footprint` up about 20% (median 1.28 ms on `main` against 1.57 on
the head, over eight runs each, interleaved). Store work per turn was the
same (7.4 jobs), so the cost was in a statement: the finish had moved from
a cached statement to `query_row` on a `format!`ed one, which SQLite parsed
again on every turn. Cached again, sixteen interleaved runs read 1.434 ms
on `main` and 1.454 on the head.

The Perf workflow's matched screen (`bench.perf_gate`), base `main`
(be1a3bb) against the head with that fix, two alternating rounds on one
4-CPU Linux box:

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 51.211 | 59.876 | +16.9% |
| Burst submit p99, ms | 7.931 | 9.541 | +20.3% |
| Release to terminal p99, ms | 21.146 | 14.682 | -30.6% |
| Idle RSS, MiB | 21.062 | 21.188 | +0.6% |
| Per idle bot, KiB | 1.436 | 1.384 | -3.6% |
| RSS after a turn each, MiB | 29.217 | 29.236 | +0.1% |
| Daemon CPU per turn, ms | 1.542 | 1.487 | -3.6% |
| Lifecycle CPU, s | 2.065 | 1.42 | -31.2% |
| Lifecycle p95 turn, ms | 667.749 | 601.482 | -9.9% |
| Lifecycle peak RSS, MiB | 27.822 | 27.82 | -0.0% |

Store work per turn is identical on both sides, and the gate flags
nothing. The box is noisy at these sizes: the admission rows moved the
other way in the first screen (lone submit CPU -2.8%, burst p99 +3.0%),
and lone submit CPU ran 41–58 ms on `main` and 40–73 on the head across
both, a submit path this change does not touch.

A review found that measuring a call's new input as the request's growth over
the previous call (input less what that one sent and got back) hides new
material when the request also shrinks: an elision that drops 50K of old
results in the call that adds a 10K result reads as no growth. The measure
now counts the items each request sends past the node the bot's calls have
read through, from the end of the window the turn already holds: a walk over
the new items only (typically the prompt or a round's tool results), integer
adds on sizes the window already carries, no store read and no history
scan, then one multiply and divide for their share of the reported input.
The usage UPDATE writes one column (`work_read`) where it wrote two
(`carried`, `carried_model`), and the bot row reads one fewer. Per call that
is O(new items) at one bot or at thousands, the same order as appending
those items; the Perf workflow's screen of the head is checked before merge.

## A turn's reply shaped by a JSON Schema (#722)

`submit`'s `output_schema` (protocol 51, schema 81) is kept in one
nullable `turns.output_schema` column. A turn without one stores NULL and
reads one more column in the context query it already runs when it starts,
so its store work is unchanged: no new statement, row or index. A judge
turn sends its fixed schema, about 0.6 KB, with each model call, and gets
no keep-warm refresh. The migration adds the column once at open.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner, head 61b4ab1 against main 8bd20e2):
store work per turn is the same and the gate gave no warnings. Lifecycle
CPU moved +7.7% while its p95 turn moved -11.5%, both inside the runner's
spread, and the completion and footprint moves stay under 4%.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.77 | 30.917 | +0.5% |
| admission | burst submit p99, ms | 4.285 | 4.221 | -1.5% |
| completion | release to terminal p99, ms | 9.548 | 9.863 | +3.3% |
| footprint | idle RSS, MiB | 20.389 | 20.355 | -0.2% |
| footprint | per idle bot, KiB | 1.56 | 1.48 | -5.1% |
| footprint | RSS after a turn each, MiB | 30.451 | 30.555 | +0.3% |
| footprint | CPU per turn, ms | 0.893 | 0.927 | +3.8% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 8.435 | 8.685 | +3.0% |
| sonny | lookout note p95 at 10x100, ms | 2879.0 | 3004.5 | +4.4% |
| sonny | lookout note p95 at 100x10, ms | 2977.5 | 2901.0 | -2.6% |
| sonny | quiet window CPU, ms/s | 3.335 | 3.035 | -9.0% |
| sonny | sky replay CPU per 1k lines, ms | 10.17 | 9.34 | -8.2% |
| lifecycle | CPU, s | 0.845 | 0.91 | +7.7% |
| lifecycle | p95 turn, ms | 702.273 | 621.715 | -11.5% |
| lifecycle | peak RSS, MiB | 27.988 | 27.758 | -0.8% |

## A line's depth bound in the daemon (#774)

Each bot keeps its `depth` (protocol 52, schema 83) in one `bots` column,
so a create or fork checks the daemon's `max_depth` with no walk up the
line: the creator lookup a create already ran, `creator_id`, became one
cached statement that reads the creator's depth beside its id. A fork reads
its source's depth from the row it already loads. No statement, row, index
or store job is added to a turn, and a bot's row and its `created` and
`forked` events carry one integer more. The migration fills every bot's
depth once at open with one recursive query along its makers.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner, head 13b9d23 against main 9adf451):
store work per turn is the same and the gate gave no warnings. Per idle bot
moved +5.1% (1.53 to 1.61 KiB), inside the runner's spread for that
measure (#722's screen moved it -5.1%), and every other daemon measure
moved under 2%.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.89 | 39.995 | +0.3% |
| admission | burst submit p99, ms | 6.766 | 6.752 | -0.2% |
| completion | release to terminal p99, ms | 14.283 | 14.284 | +0.0% |
| footprint | idle RSS, MiB | 15.092 | 14.881 | -1.4% |
| footprint | per idle bot, KiB | 1.528 | 1.606 | +5.1% |
| footprint | RSS after a turn each, MiB | 24.102 | 24.188 | +0.4% |
| footprint | CPU per turn, ms | 1.323 | 1.327 | +0.3% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 10.935 | 10.75 | -1.7% |
| sonny | lookout note p95 at 10x100, ms | 2425.5 | 2590.5 | +6.8% |
| sonny | lookout note p95 at 100x10, ms | 2756.5 | 2665.0 | -3.3% |
| sonny | quiet window CPU, ms/s | 4.1 | 4.12 | +0.5% |
| sonny | sky replay CPU per 1k lines, ms | 12.27 | 12.52 | +2.0% |
| lifecycle | CPU, s | 0.615 | 0.615 | +0.0% |
| lifecycle | p95 turn, ms | 583.508 | 580.933 | -0.4% |
| lifecycle | peak RSS, MiB | 22.521 | 22.418 | -0.5% |

## A bot's `env` setting (#771)

A bot's `env` setting (protocol 53) is a `BTreeMap` in its settings,
empty unless a client sets one. A turn's shell environment starts from it:
an empty map adds no allocation, and one variable, as Sonny sets on a lead,
adds one name and value copy per turn beside the `AGENT_*` entries the turn
already builds. A bot carries an empty map, 24 bytes, until it has one.
Configuring `env` or `rules` writes the bot's kin in the same recursive
update as before, and the names it returns are taken once, so the work is
linear in the bots it reaches. Nothing new runs on submit or in the store
per turn.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner, head 0c40eb7 against main dbea88d):
store work per turn is the same and the gate passed. Lifecycle p95 turn
moved +8.4% while its CPU moved -1.2%, and footprint idle RSS +5.8% while
per idle bot moved -13.5%, both inside the runner's spread. Sonny's sky
replay peak RSS moved +11.5% on a path this change does not touch (the sky
reads no state folder or setting); the rest stay within 6%.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 31.477 | 30.609 | -2.8% |
| admission | burst submit p99, ms | 4.451 | 4.401 | -1.1% |
| completion | release to terminal p99, ms | 9.762 | 9.733 | -0.3% |
| footprint | idle RSS, MiB | 14.477 | 15.318 | +5.8% |
| footprint | per idle bot, KiB | 1.804 | 1.56 | -13.5% |
| footprint | RSS after a turn each, MiB | 25.436 | 26.801 | +5.4% |
| footprint | CPU per turn, ms | 0.91 | 0.91 | -0.1% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 8.06 | 8.185 | +1.6% |
| sonny | lookout note p95 at 100x10, ms | 2542.0 | 2398.0 | -5.7% |
| sonny | quiet window CPU, ms/s | 3.3 | 3.435 | +4.1% |
| sonny | sky replay CPU per 1k lines, ms | 9.8 | 9.46 | -3.5% |
| sonny | sky replay RSS, MiB | 76.45 | 85.25 | +11.5% |
| lifecycle | CPU, s | 0.43 | 0.425 | -1.2% |
| lifecycle | p95 turn, ms | 666.913 | 723.258 | +8.4% |
| lifecycle | peak RSS, MiB | 22.945 | 23.43 | +2.1% |

## An automation gate in its agent's sandbox (#783)

An `--if` an agent added runs through `agent sandbox --bot`: one `agent`
process, one `lend` round trip, and, for a confined agent, the sandbox
launch its own commands pay. `lend` builds the policy as a turn does and
the command's whole environment (the daemon's, some tens of variables),
and binds the bot's socket only when it was not listening, holding it
and the sandbox's placeholders, as for one of the bot's commands, until
the session closes. Nothing changes on the
turn path: the tool shell's environment comes from the same function, as
the same steps in the same order, and the service holds one more map, of
the shares sessions borrowed, empty unless a gate runs. A gate the person
or Sonny added runs as before.

Mean wall time of a gate of `sh -c true`, 50 runs each, release build on a
4-core Linux cloud container, two runs each (the person's 1.4 and 1.5 ms):

| Gate | Mean, ms |
| --- | ---: |
| The person's: `/bin/sh -c true` | 1.4 |
| An unconfined agent's: `agent sandbox --bot` | 4.7 |
| A read-only agent's: `agent sandbox --bot` (bubblewrap) | 14.3 |
| `agent sandbox` with no bot or daemon (bubblewrap) | 12.2 |

So the lend costs about 2 ms over the sandbox's own launch, and a confined
agent's gate about 13 ms over the person's, paid once per check: a gate
that says no still costs no model call.

The Perf workflow's matched screen (base `main`, head 3515a11) shows no
change past noise on any daemon or Sonny measure, as nothing on the turn
path changed: lone submit CPU 31.1 → 30.8 ms, burst submit p99 4.54 →
4.52 ms, release to terminal p99 9.73 → 9.92 ms, idle RSS 15.2 → 15.3 MiB,
CPU per turn 0.92 → 0.92 ms, lifecycle p95 turn 697 → 714 ms, the quiet
window 1.54 → 1.34 ms/s.

## A waiter leaving touches only its own handles

A waiter (a parked turn, or a client's `wait`) that finished, timed out or
left took itself off every other waiter's lists: `detach_locked` ran
`retain` over every handle anyone waited on, so n waiters finishing cost
Θ(n²), under the registry lock on the daemon's one thread. A session
closing likewise read every waiter to find its own requests. Now a waiter
leaves only the lists of its own handles (those still remaining and those
with results, which together are every one it attached with), and the
registry keeps each session's requests, so closing reads only those. A
waiter attached again lets go of its earlier wait first, which also
returns its share of results it held (they stayed retained before).

Wall time of the registry alone, release build, 4-core Linux cloud
container (Xeon 2.1 GHz), main d82ec12 against this change. Each parked
turn waits on a command of its own and on a peer's turn; each wakes on its
command and leaves:

| Parked turns | Before: all leave | After | Before: one session closes | After |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 0.09 ms | 0.07 ms | 0.23 µs | 0.03 µs |
| 1,000 | 3.5 ms | 0.48 ms | 2.6 µs | 0.02 µs |
| 4,000 | 82 ms | 2.9 ms | 12 µs | 0.02 µs |
| 16,000 | 2,950 ms | 12.6 ms | 40 µs | 0.03 µs |

Per waiter it stays near 0.7 µs from 100 to 16,000. The waiters on one
handle, and one session's requests, are ordered sets (in the order they
were made), so many waits on the same handle each leave in a log of how
many there are: one session pipelining 32,000 waits on one command beside
32,000 parked turns finishes in well under a second, where lists take
seconds. Memory: a set per handle someone waits on (a B-tree node, about
200 bytes, where a list held 64), and one per session with a `wait`
pending, each removed with its last waiter. The
tests `a_waiter_leaving_costs_the_same_however_many_others_wait` and
`a_closing_session_takes_its_own_waits_and_no_one_elses` time 8,000 and
16,000, and `many_waits_on_one_handle_each_leave_at_the_same_cost` times
32,000 and 64,000; each fails when twice as many take three times as long,
and each failed against the scans or lists it replaces.

The Perf workflow's matched screen (`bench.perf_gate`, GitHub runner, head
e34d148 against main 6a15a54) passed with store work per turn the same and
nothing past the runner's spread: no measured path parks thousands of
waiters, so it shows the change costs the light path nothing.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 32.197 | 31.881 | -1.0% |
| admission | burst submit p99, ms | 4.589 | 4.693 | +2.3% |
| completion | release to terminal p99, ms | 9.785 | 9.691 | -1.0% |
| footprint | idle RSS, MiB | 15.324 | 15.207 | -0.8% |
| footprint | per idle bot, KiB | 1.612 | 1.638 | +1.6% |
| footprint | CPU per turn, ms | 0.96 | 0.93 | -3.2% |
| lifecycle | CPU, s | 0.45 | 0.435 | -3.3% |
| lifecycle | p95 turn, ms | 729.244 | 698.447 | -4.2% |
| lifecycle | peak RSS, MiB | 23.611 | 23.568 | -0.2% |

On a live daemon, `bench.parked_waits` gives `bots` bots one held turn each
(8 active slots, the rest queued), sends one client `wait` per turn with
the same timeout over 8 connections, and times a `stats` request in a loop
while they give up together; the stall is the slowest of those requests.
Release builds of main d82ec12 and this change (b33e6e7), same
4-core container, alternated, two runs each at 8,000 and 16,000:

| Waits | Main: stall | Head: stall | Main: drain | Head: drain | Main: CPU | Head: CPU |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 1.9 ms | 41.5 ms* | 97 ms | 160 ms | 160 ms | 230 ms |
| 4,000 | 5.4, 6.0 ms | 3.9, 8.1 ms | 314, 291 ms | 313, 299 ms | 380, 410 ms | 360, 380 ms |
| 8,000 | 53, 101 ms | 2.2, 4.4 ms | 685, 641 ms | 680, 463 ms | 840, 820 ms | 790, 590 ms |
| 16,000 | 1,177, 1,112 ms | 6.1, 9.0 ms | 1,700, 1,592 ms | 1,195, 1,327 ms | 2,060, 1,970 ms | 1,360, 1,480 ms |

\* one run, a single slow probe; the 4,000 runs show no difference either
way. Up to about 4,000 waits the registry's share is lost in the cost of
answering them; at 16,000 the old scan held the daemon's one thread for
over a second while they gave up, where now no request waits more than
10 ms, and the drain takes a third less CPU.

## Spend kept by the model that spent it (#345)

Every recorded model call now also upserts one `turn_models` row, keyed
`(turn, model)`, `WITHOUT ROWID`, inside the job and transaction that
already record the call's usage event, turn totals and bot totals: no new
store job, no new commit. A call that names its attempts (a summary on
another model, a refused request's fallback, a provider-side fallback)
upserts one row per attempt. `usage` adds one grouped scan of the table,
joined by primary key to the turns its window already reads.

Matched screen, base `main` (3322847) against head, as the Perf workflow
runs it (`bench.admission_burst` and `bench.completion_burst` at
`--repeat 5`, `bench.footprint` at `--repeat 2`, `bench.lifecycle` socket
32 echo bots), two alternating rounds, release builds on a 4-core Linux
cloud container that was also compiling during the later rounds, so CPU
and latency are noisier than usual:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 46.051 | 40.404 | -12.3% |
| admission | burst submit p99, ms | 8.884 | 7.786 | -12.4% |
| completion | release to terminal p99, ms | 17.546 | 18.826 | +7.3% |
| footprint | idle RSS, MiB | 15.258 | 15.361 | +0.7% |
| footprint | per idle bot, KiB | 1.642 | 1.584 | -3.5% |
| footprint | RSS after a turn each, MiB | 23.965 | 24.703 | +3.1% |
| footprint | CPU per turn, ms | 1.282 | 1.299 | +1.3% |
| lifecycle | CPU, s | 0.685 | 0.71 | +3.6% |
| lifecycle | p95 turn, ms | 679.39 | 660.488 | -2.8% |
| lifecycle | peak RSS, MiB | 22.986 | 23.07 | +0.4% |

Store work per turn is unchanged (the gate counts it and passed): the
upsert rides the existing job. Every timing moved both ways within noise.

The upsert alone, on a 1M-turn store with random turn ids (Python
`sqlite3`, so with its call overhead): 12.8 µs; its plan is two
primary-key searches. The schema 85 backfill, one `INSERT … SELECT` over
`turns`, took 1.4 s on 1M turns (398 MB store) and added about 45 bytes a
turn.

## A reply the model's cap cuts short (#822)

The daemon no longer counts a reply's bytes as it streams: the per-delta
encoded-length accounting and the per-item counts are gone, and a delta
costs one length compare before it goes live (in 128 KiB pieces, so one
piece for every real delta). An output item's start parses two fields of
it, borrowed, to name what a cut reply was writing. A reply the cap cuts
costs one store job, `drop_reply` (its `dropped` event, its round, the
note to the model and the turn's `drops` count, in one commit); a kept
reply's commit sets `drops` back with the update it already made, and a
resumed turn reads it in the `context` query it already ran. A bot's
`max_drops` setting is one more `Option` in its settings JSON. Nothing is
added to submit, to an ordinary turn's store jobs, or to its events.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner, head 2fb9a56 against main a53e1eb): store
work per turn is the same and the gate passed. Release to terminal p99 moved
+6.3% (9.73 to 10.35 ms) inside the runner's spread for it (#771's screen
moved it -0.3%, #774's +0.0%), with CPU per turn -0.3%; every other daemon
measure moved under 3%. Sonny's moves are on paths this change does not
touch (its only change draws a notice on a `dropped` event).

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.75 | 31.036 | +0.9% |
| admission | burst submit p99, ms | 4.566 | 4.497 | -1.5% |
| completion | release to terminal p99, ms | 9.731 | 10.347 | +6.3% |
| footprint | idle RSS, MiB | 15.342 | 15.248 | -0.6% |
| footprint | per idle bot, KiB | 1.666 | 1.62 | -2.8% |
| footprint | RSS after a turn each, MiB | 24.982 | 24.93 | -0.2% |
| footprint | CPU per turn, ms | 0.929 | 0.926 | -0.3% |
| sonny | lookout note p95 at 100x10, ms | 2437.0 | 2441.5 | +0.2% |
| sonny | quiet window CPU, ms/s | 2.07 | 1.745 | -15.7% |
| sonny | sky replay CPU per 1k lines, ms | 9.815 | 8.995 | -8.4% |
| sonny | sky replay RSS, MiB | 88.45 | 74.25 | -16.1% |
| lifecycle | CPU, s | 0.44 | 0.44 | +0.0% |
| lifecycle | p95 turn, ms | 579.066 | 578.157 | -0.2% |
| lifecycle | peak RSS, MiB | 22.469 | 22.502 | +0.1% |

## The audit trail (protocol 57, schema 87)

Each tool call writes one `audit` row inside the commit that starts it (or
denies it) and updates it inside the commit that records its result, and
each step a client reports writes one when it is decided and updates it on
`step_result`. No store job is added to a turn: the statements join
transactions the turn already commits. A row's time is kept monotone with
one lookup of the newest row by its primary key, so a time bound is found
by bisecting ids and the table needs no index but its own.

The row's own cost, measured on its statements alone (the insert and the
update a call makes, 20,000 calls a round inside one transaction, release
build, 4-core Linux cloud container, a file store in WAL): 3.0 to 3.2 µs a
call, up to 5.2 µs in a round where the WAL grew. Ids are `AUTOINCREMENT`, so
a call still running when the trail is trimmed never finishes another's row;
that bookkeeping row did not move the cost past the runs without it (2.7 to
5.2 µs). The store grew about 200
bytes a row for a shell call of an 85-character command.

A page of 100 rows with 60,000 in the trail reads in about 0.5 ms whether it
filters by kind, a bot pattern or a time (the time found in about 16 probes
of the primary key). A filter that matches no recent row scans the trail:
4.7 ms for 60,000 rows, so about 80 ms a million. That is a read the person
or an agent asks for on a reader connection, never on a turn's path; an
index on a category waits for a trail where that read is slow in use.

A step a client would not have put to a gate before (a script's MCP call
under Full or a read-only tool, a browser command that does not confirm)
now costs its client an `approve_step` with `record`, answered at once, and
a `step_result`: two round trips on the socket and two small store jobs,
against an MCP call's own milliseconds. An ordinary turn sends none.

The Perf workflow's matched screen of this change against its base
(`bench.perf_gate`, GitHub runner, head 22ac1a7 against main d11cdd8):
store work per turn is the same and the gate passed. Every daemon measure
moved under 5%: burst submit p99 +4.5%, inside the runner's spread for it,
with lone submit CPU -0.3% and CPU per turn -0.6%. Sonny's lookout at 10x1
reads 0 on a run too short for its 10 ms CPU ticks.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 35.709 | 35.598 | -0.3% |
| admission | burst submit p99, ms | 5.876 | 6.139 | +4.5% |
| completion | release to terminal p99, ms | 12.384 | 11.995 | -3.1% |
| footprint | idle RSS, MiB | 15.443 | 15.465 | +0.1% |
| footprint | per idle bot, KiB | 1.536 | 1.556 | +1.3% |
| footprint | RSS after a turn each, MiB | 24.199 | 24.35 | +0.6% |
| footprint | CPU per turn, ms | 1.155 | 1.148 | -0.6% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.685 | 4.625 | -1.3% |
| sonny | lookout note p95 at 100x10, ms | 2879.5 | 2869.0 | -0.4% |
| sonny | quiet window CPU, ms/s | 1.73 | 1.73 | +0.0% |
| sonny | sky replay CPU per 1k lines, ms | 11.77 | 11.77 | +0.0% |
| lifecycle | CPU, s | 0.51 | 0.51 | +0.0% |
| lifecycle | p95 turn, ms | 580.477 | 581.998 | +0.3% |
| lifecycle | peak RSS, MiB | 22.75 | 22.775 | +0.1% |

## A parked call admitted beside any number of others

Each call coming back to a provider pool that rate limits it refilled the
allowance by summing every parked call's booking in each dimension, found a
due booking by scanning them, and summed them again beside it: Θ(K) per
admission, so K parked calls draining cost Θ(K²) under the pool's lock on
the daemon's one thread. Now the bookings are kept soonest due first, with
running totals per dimension: an admission reads the soonest and the
totals, and a booking whose grace ran out leaves from the front. A due
booking is now always the soonest one, where it was the first in the list,
which a spent booking's swap could reorder.

Wall time of K parked calls coming back, each spending its booking
(refill, find the due booking, admit), release build, 4-core Linux cloud
container (Xeon 2.1 GHz), main d82ec12 against this change:

| Parked calls | Before | After |
| ---: | ---: | ---: |
| 100 | 0.04 ms | 0.02 ms |
| 1,000 | 3.5 ms | 0.09 ms |
| 4,000 | 48 ms | 0.39 ms |
| 16,000 | 822 ms | 1.7 ms |

About 0.1 µs per admission from 1,000 to 16,000. Memory: a B-tree entry per
parked call where a vector element was, and three counters per pool.
`a_parked_call_is_admitted_at_the_same_cost_however_many_are_parked` times
8,000 and 16,000; with the totals summed per admission again it fails.

The Perf workflow's matched screen, base main c87a374 against the PR head
c2ea71a, on the GitHub runner (2026-11-08), passed:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.967 | 40.216 | +0.6% |
| admission | burst submit p99, ms | 6.777 | 6.835 | +0.9% |
| completion | release to terminal p99, ms | 14.245 | 14.355 | +0.8% |
| footprint | idle RSS, MiB | 15.293 | 14.438 | -5.6% |
| footprint | per idle bot, KiB | 1.36 | 1.756 | +29.1% |
| footprint | RSS after a turn each, MiB | 24.914 | 23.623 | -5.2% |
| footprint | CPU per turn, ms | 1.33 | 1.353 | +1.7% |
| lifecycle | CPU, s | 0.62 | 0.61 | -1.6% |
| lifecycle | p95 turn, ms | 580.79 | 581.849 | +0.2% |
| lifecycle | peak RSS, MiB | 22.057 | 22.271 | +1.0% |

No bench here is rate limited, so every call is admitted at once, nothing
is booked, and an empty B-tree allocates nothing. The per idle bot row
moves by itself between runs on the shared runner (1.74 to 1.66 KiB on
#812's screen, which touched nothing per bot), and the idle and
after-a-turn RSS both fell here; the drain itself is the table above.

## A session closing visits only the bots it followed

A session closing ran `retain` over the followers of every bot anyone
followed by name, to find its own: Θ(followed bots) per close, so as many
sessions closing as bots followed cost Θ(n²) under the hub's lock on the
daemon's one thread. Sonny's lookout, Sky and tool host follow `*`, so it
grew with the bots programs and windows follow one by one. Now the hub
keeps the bots each session follows by name, and closing visits only
those. Approver tags are still read in full at a close; they number a few.

Wall time of n short sessions closing, each following one bot, beside one
session following all n, release build, 4-core Linux cloud container (Xeon
2.1 GHz), main d82ec12 against this change:

| Bots followed | Before | After |
| ---: | ---: | ---: |
| 100 | 0.09 ms | 0.04 ms |
| 1,000 | 10 ms | 0.5 ms |
| 4,000 | 134 ms | 3.3 ms |
| 16,000 | 5,887 ms | 18 ms |

About 1 µs per close, growing only with the hash maps' size. Memory: one
set per session that follows a bot by name, holding those names.
`a_session_closing_costs_the_same_however_many_bots_others_follow` times
8,000 and 16,000; with the full scan back it fails.

The Perf workflow's matched screen, base main d34479c against the PR head
65ca5c1, on the GitHub runner (2026-11-08), passed:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.299 | 39.943 | +1.6% |
| admission | burst submit p99, ms | 6.847 | 6.873 | +0.4% |
| completion | release to terminal p99, ms | 14.257 | 14.092 | -1.2% |
| footprint | idle RSS, MiB | 15.412 | 15.242 | -1.1% |
| footprint | per idle bot, KiB | 1.528 | 1.64 | +7.3% |
| footprint | RSS after a turn each, MiB | 25.035 | 24.707 | -1.3% |
| footprint | CPU per turn, ms | 1.302 | 1.304 | +0.2% |
| lifecycle | CPU, s | 0.615 | 0.615 | +0.0% |
| lifecycle | p95 turn, ms | 580.032 | 582.222 | +0.4% |
| lifecycle | peak RSS, MiB | 22.73 | 22.822 | +0.4% |

A follow now adds one hash insert, and a session that follows by name holds
one set of those names; neither shows past the runner's noise. The per idle
bot row moved the other way on #827's screen, which changed nothing per
bot, and the idle and after-a-turn RSS fell here.

## Each bot carries its whole status (protocol 58, schema 88, #658)

A bot's row now says what its turn is doing (`started_ms`, `waiting_on`,
`held`) and how its newest turn that counts ended (`last`), kept in the
commit of each transition. Starting, parking, resuming and finishing a turn
widen the update of the bot row each already made: no statement is added
(finishing keeps the newer of two endings with `CASE`s in its one update).
A hold and an ending in line, which did not touch the row, add one update by
name in their own commit. `bots` reads seven more columns a row and returns
the events' cursor, one read of the events' sequence.

Who gains is a client that shows the fleet. Sonny's `/status` asked every
agent for its last eight turns at each refresh; it now reads each agent's
turn from the listing. Measured on a store of one lead with N tasks of three
finished turns each (fixture provider, release builds of main d34479c and
this change, 4-core Linux cloud container, one run each, medians of the
refreshes after the first):

| Agents | `/status` refresh, main | This change | First refresh, main | This change | `bots` listing, main | This change |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 11 | 2.9 ms | 0.9 ms | 18 ms | 17 ms | 0.40 ms | 0.57 ms |
| 101 | 27 ms | 4.0 ms | 135 ms | 102 ms | 3.0 ms | 4.2 ms |
| 1,001 | 333 ms | 48 ms | 1.71 s | 1.27 s | 21 ms | 26 ms |
| 4,001 | 1.48 s | 189 ms | 6.84 s | 5.32 s | 111 ms | 97 ms |

A refresh is 3 to 8 times faster, and the gain grows with the fleet: the
per-agent `turns` reads it no longer makes cost about 0.3 ms an agent
(298 ms at 1,001, 1.27 s at 4,001, measured alone). The listing grew about
30% in bytes (530 to 691 KB at 1,001 agents, for `last` and the new keys)
and up to a millisecond a page to read. The first refresh still reads every
agent's latest history items and asks once per agent what its last turn left
open, so it keeps most of its cost: that is Sonny's to bound next, by keeping
what it read across windows and reading what moved off the loop.

The matched hot-path screen against main (Perf workflow on 0cb264e, base
3b3a00f, GitHub's shared runner) adds no store work per turn, which it
counts and would fail on:

| Bench | Measure | main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 32.12 | 32.37 | +0.8% |
| admission | burst submit p99, ms | 4.63 | 4.64 | +0.2% |
| completion | release to terminal p99, ms | 10.25 | 10.40 | +1.5% |
| footprint | idle RSS, MiB | 15.30 | 15.48 | +1.2% |
| footprint | per idle bot, KiB | 1.63 | 1.44 | -11.6% |
| footprint | RSS after a turn each, MiB | 25.38 | 25.16 | -0.9% |
| footprint | CPU per turn, ms | 0.965 | 0.985 | +2.0% |
| lifecycle | CPU, s | 0.465 | 0.465 | +0.0% |
| lifecycle | p95 turn, ms | 922.7 | 741.9 | -19.6% |
| lifecycle | peak RSS, MiB | 23.75 | 23.63 | -0.5% |

Seven more columns on a bot row cost nothing a turn can see: every move is
inside the runner's noise. The screen warned once, on the lookout's CPU per
1,000 deltas at 100 leads of 10 tasks (5.25 to 6.5 ms), a Sonny companion
this change does not touch past one listing at its start: that measure moves
in steps of 1.25 ms (one 10 ms CPU tick over 8,000 deltas), and the 10x10
row moved the same one step while the 10x100 row barely moved.

## A summary written as the turn ends (protocol 59)

A turn that ends with its view past the compaction threshold now writes the
next turn's summary at once, after its end is committed, rather than
leaving it to hold the next turn before its first call. On George's Mac
that hold was 168 s on one lead turn (77% of the turn).

**Cost at a turn's end.** When no summary is due, the turn adds one
comparison: the view the last call sent plus the reply's bytes and items,
against the threshold. That is O(1) in the length of the history, and it
adds no store job. When a summary is due, the turn makes one view read
(a writer job the next turn's boundary would have made anyway). It then
registers the summary in a map keyed by bot. The entry, the turn's record
and the view the summary copies (bytes shared with the last call) are held
only while the summary is running; they are gone once it lands. An idle bot
holds nothing.

**One lead** (`bench.summary_after_turn lead`, synthetic provider with 2 s
summaries, 24 turns of about 6 KiB each in a 64 KiB view compacted at
half, Linux, 4 CPUs, release). "Gap" is the time between a turn's end and
the next prompt, standing in for the person reading and answering.

| Build | Gap | Summaries | Turns held | Held in all | Wait p50 | Wait max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| main d34479c | 0 | 14 | 14 | 28.1 s | 2005 ms | 2018 ms |
| main d34479c | 2.5 s | 14 | 14 | 28.1 s | 2006 ms | 2008 ms |
| head | 0 | 5 | 4 | 7.6 s | 2.6 ms | 2006 ms |
| head | 2.5 s | 15 | 0 | 0 | 3.5 ms | 6.9 ms |

- **Gap of 2.5 s** (the person takes longer than the summary): no turn waits.
- **No gap** (turns back to back, faster than a summary): a turn waits only when the view has grown past what fits while the summary was running. Turns that arrive meanwhile share one summary.

**Many leads** (`bench.summary_after_turn fleet`). Each bot is brought just
under the threshold. Then every bot gets one turn whose reply crosses it,
all at once, and then every bot gets its next turn, all at once.

| Build | Bots | Turns end | Summaries landed | Next turns end | Summaries in next turns | CPU through next | RSS after next | `stats` max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 100 | 0.22 s | none started | 2.20 s | 100 | 0.54 s | 23.7 MiB | 1.3 ms |
| main | 200 | 0.35 s | none started | 2.38 s | 200 | 0.91 s | 28.8 MiB | 1.7 ms |
| head | 100 | 0.24 s | 100 by 2.31 s | 0.19 s | 0 | 0.50 s | 24.6 MiB | 1.7 ms |
| head | 200 | 0.49 s | 200 by 2.57 s | 0.51 s | 0 | 1.06 s | 29.6 MiB | 2.8 ms |

- **Same work, done earlier.** Both builds write the same summaries; head writes them while the bots are idle instead of inside their next turns. The next turns drop from 2.2 s to 0.19 s at 100 bots and from 2.4 s to 0.51 s at 200.
- **Doubling the fleet.**
  - Settle time stays flat.
  - CPU and the RSS a summary leaves behind roughly double on both builds, about 46 KiB per summarized bot. That is allocator high water from the summary calls, which main shows the same after its next turns.
  - Nothing more is held per idle bot.
- **Daemon stays responsive.** The slowest `stats` answer stays under 3 ms while 200 summaries run beside the run loop.

**Hot-path screen** (AGENTS.md: `bench.admission_burst` and
`bench.completion_burst` at `--repeat 5`, `bench.footprint` at `--repeat 2`,
`bench.lifecycle` socket 32 echo bots), base `main` (3b3a00f) against head,
two alternating rounds each. The Perf workflow's run on f25b67c (GitHub
runner); the later commits do not touch the turn's path:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.276 | 44.478 | +2.8% |
| admission | burst submit p99, ms | 7.214 | 7.362 | +2.0% |
| completion | release to terminal p99, ms | 15.158 | 14.894 | -1.7% |
| footprint | idle RSS, MiB | 15.391 | 15.203 | -1.2% |
| footprint | per idle bot, KiB | 1.346 | 1.604 | +19.2% |
| footprint | RSS after a turn each, MiB | 23.895 | 24.918 | +4.3% |
| footprint | CPU per turn, ms | 1.391 | 1.403 | +0.9% |
| lifecycle | CPU, s | 0.67 | 0.67 | +0.0% |
| lifecycle | p95 turn, ms | 582.072 | 584.937 | +0.5% |
| lifecycle | peak RSS, MiB | 22.439 | 22.787 | +1.5% |

The same screen on a 4-CPU Linux container, release builds of 3b3a00f and
132b875:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.466 | 40.599 | -2.1% |
| admission | burst submit p99, ms | 8.013 | 8.265 | +3.2% |
| completion | release to terminal p99, ms | 14.293 | 14.167 | -0.9% |
| footprint | idle RSS, MiB | 15.516 | 15.094 | -2.7% |
| footprint | per idle bot, KiB | 1.572 | 1.75 | +11.3% |
| footprint | RSS after a turn each, MiB | 25.086 | 25.057 | -0.1% |
| footprint | CPU per turn, ms | 1.199 | 1.287 | +7.4% |
| lifecycle | CPU, s | 0.63 | 0.67 | +6.3% |
| lifecycle | p95 turn, ms | 608.999 | 586.029 | -3.8% |
| lifecycle | peak RSS, MiB | 22.891 | 22.98 | +0.4% |

- **Store work per turn is unchanged.** The gate counts it, and it passed on both runs. A turn that ends below the threshold adds one comparison and no store job.
- **Per idle bot moves both ways.** It reads -8.8% on another local round, against +19.2% and +11.3% here, at 1.3 to 1.75 KiB. Nothing new is held per idle bot: the map of summaries running has an entry only while one runs.
- **A false RSS reading.** A first local footprint and lifecycle run showed head's RSS 2.8 MiB higher. All of the gap was in file-backed pages of the head binary (13.8 MiB resident against 11.1 MiB), and its anonymous memory and heap matched main's to the KiB (1644 KiB each). The head binary had just been built, so more of it sat in the page cache. Fresh copies of the two binaries gave 15.9 and 15.8 MiB idle, and the footprint and lifecycle rows above are from those copies.
- **CPU and latency** moved both ways within the runner's noise. Under the gate's rule, nothing warned.

## A turn's start parses nothing it already has

Found while benchmarking after Wave 3 (2026-11-08). Callgrind on the
five-harness screen's c32-h65536 case (32 agents, 3 turns each, 64 KiB of
history, synthetic model) showed where the store thread's instructions went
on main 0b35e4c (daemon unchanged since deaff2c):

- **Each prompt's opening was parsed back out of its item by SQLite.** The
  `openings` insert ran `json_extract` over the whole 64 KiB item, twice, to
  get the first part's text and its length: 2.4 million instructions a turn,
  19% of the daemon's instructions in this case. That first part is the
  prompt's own words, which the store holds as it writes the item, so the
  opening and its length now come from them. An item rewritten in place (a
  declined note) still has its opening read back from the item.
- **The bot row's 52-column `SELECT` was prepared on every read.** `inspect`
  and `inspect_id` built the statement with `format!` and ran it uncached:
  about 265,000 instructions to parse each time, 5 reads a turn, 11% of the
  instructions. #831's six status columns made each parse 17% dearer. Both
  reads now use the statement cache.
- The per-turn `UPDATE`s of a turn's start and model round, and the
  checkpoint insert, were prepared on each run too; they are cached now.

| Measure, c32-h65536 | main | head | Change |
| --- | ---: | ---: | ---: |
| daemon instructions (callgrind, one run) | 1,218 M | 766 M | -37% |
| store thread instructions | 829 M | 377 M | -55% |
| daemon CPU, s (16 runs each, interleaved) | 0.305 | 0.245 | -20% |
| first chunk p50, ms | 67 | 57 | -15% |
| turn p99, ms | 590 | 576 | -2% |
| RSS, MiB | 26.2 | 26.3 | 0% |

The rest of a turn's start is now writing the item (`insert_node`) and
building it (`prompt_item`). Openings read the same: the store contract
tests that read them back pass unchanged.

The hot-path screen (`bench.perf_gate`'s four benches, two alternating
rounds) on the same 4-CPU Linux container, main 0b35e4c against head:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.292 | 36.011 | -12.8% |
| admission | burst submit p99, ms | 6.888 | 3.926 | -43.0% |
| completion | release to terminal p99, ms | 12.916 | 9.41 | -27.1% |
| footprint | idle RSS, MiB | 15.266 | 15.254 | -0.1% |
| footprint | per idle bot, KiB | 1.766 | 1.776 | +0.6% |
| footprint | RSS after a turn each, MiB | 25.299 | 28.436 | +12.4% |
| footprint | CPU per turn, ms | 1.241 | 0.868 | -30.1% |
| lifecycle | CPU, s | 0.635 | 0.54 | -15.0% |
| lifecycle | p95 turn, ms | 595.095 | 583.936 | -1.9% |
| lifecycle | peak RSS, MiB | 22.949 | 23.273 | +1.4% |

The Perf workflow's screen on the pull request (GitHub runner, base
0b35e4c against head 2321b86):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.475 | 35.732 | -13.8% |
| admission | burst submit p99, ms | 7.162 | 4.532 | -36.7% |
| completion | release to terminal p99, ms | 14.283 | 10.607 | -25.7% |
| footprint | idle RSS, MiB | 15.027 | 15.102 | +0.5% |
| footprint | per idle bot, KiB | 1.862 | 1.872 | +0.5% |
| footprint | RSS after a turn each, MiB | 25.176 | 27.871 | +10.7% |
| footprint | CPU per turn, ms | 1.333 | 0.996 | -25.3% |
| lifecycle | CPU, s | 0.625 | 0.515 | -17.6% |
| lifecycle | p95 turn, ms | 583.032 | 580.025 | -0.5% |
| lifecycle | peak RSS, MiB | 22.801 | 23.084 | +1.2% |

It warned on two Sonny rows the change does not touch: lookout note p95 at
10x100 (2,408 to 2,930 ms) and quiet window CPU (0.76 to 0.98 ms/s). Three
local rounds of the same screen read them the other way and inside noise
(note p95 2,900 to 2,519 ms; quiet window 1.19 to 1.16 ms/s), with no
warning.

Store work per turn is the same (7.37 jobs a turn on both). The footprint
prompts are two bytes long, so their gain is the cached bot read and
`UPDATE`s, not the openings.

**RSS after a turn each is glibc's arenas, not held memory.** That row is
the allocator's high-water mark after 1,000 turns submitted at once. Over
six fresh-copy runs at 1,000 bots it read 25.1 MiB on main and 27.1 on the
head. At 3,000 bots the head's growth over the created bots was bimodal: 7
to 8 MiB like main's in some runs, 15 to 34 MiB in others. With
`MALLOC_ARENA_MAX=1` every head run read 7.1 to 8.5 MiB (and CPU per turn
went from about 1.0 to 1.2 ms). A store thread that answers faster meets the
runtime's threads in malloc more often, and glibc opens another arena for
them, which keeps what it freed. The head with only the openings change
(bot read uncached) showed no such run at either size. No live state grows
with the change: idle RSS and per idle bot are flat. Capping glibc's arenas
is its own decision (it costs CPU), and macOS's allocator has no arenas.

## A configure kept for its turn's end (protocol 61, schema 89, #848)

`configure` on a bot whose turn runs no longer answers `bot_busy`: the
daemon checks the change and keeps it in `bots.configure_pending` for the
turn's end. What a bot with nothing kept pays, on each path:

- **Submit**: one lookup in an in-memory set of bot names with a change
  kept. `begin` reads `configure_pending` with the rest of the bot's row
  it already reads, and starts the turn at once only when it is null.
- **Turn end, a turn start, a parked turn's interrupt**: the same set
  lookup.
- **Daemon start**: one query for bots with a change kept, answered from
  the partial index `bots_configure_pending` (the query-plan gate refuses
  a scan).

A bot with a change kept pays, once per change: the `configure` that keeps
it (one store op: a rolled-back trial of the write, then the keep), and at
the turn's end one read of whether a turn still runs plus one `configure`
op that takes it (or one `configure_failed` op that lets it go). A submit
that arrives while the turn still runs pays the read and leaves the change
kept.

The hot-path screen (`bench.perf_gate`'s four benches) on the same 4-CPU
Linux container. Main 13335a3 against head ee094e8, two alternating
rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 35.645 | 39.798 | +11.6% |
| admission | burst submit p99, ms | 5.349 | 6.106 | +14.2% |
| completion | release to terminal p99, ms | 12.44 | 12.015 | -3.4% |
| footprint | idle RSS, MiB | 15.225 | 15.357 | +0.9% |
| footprint | per idle bot, KiB | 1.762 | 1.758 | -0.2% |
| footprint | RSS after a turn each, MiB | 26.633 | 25.658 | -3.7% |
| footprint | CPU per turn, ms | 1.025 | 1.039 | +1.3% |
| lifecycle | CPU, s | 0.63 | 0.715 | +13.5% |
| lifecycle | p95 turn, ms | 586.31 | 594.183 | +1.3% |
| lifecycle | peak RSS, MiB | 23.482 | 23.27 | -0.9% |

Main 13335a3 against head 5b9fda3 (with the admission guard), three
alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 38.231 | 42.893 | +12.2% |
| admission | burst submit p99, ms | 5.438 | 5.52 | +1.5% |
| completion | release to terminal p99, ms | 12.281 | 12.734 | +3.7% |
| footprint | idle RSS, MiB | 15.248 | 15.418 | +1.1% |
| footprint | per idle bot, KiB | 1.77 | 1.802 | +1.8% |
| footprint | RSS after a turn each, MiB | 25.85 | 26.916 | +4.1% |
| footprint | CPU per turn, ms | 1.018 | 0.981 | -3.6% |
| lifecycle | CPU, s | 0.66 | 0.6 | -9.1% |
| lifecycle | p95 turn, ms | 588.403 | 594.887 | +1.1% |
| lifecycle | peak RSS, MiB | 23.316 | 23.285 | -0.1% |

Store work is the same on both sides: 128 store jobs for each admission
phase, and 7.35 to 7.41 jobs a turn in the footprint runs on each.

**Lone submit CPU is noise.** It read about 12% higher on the head in both
screens, and nothing the head adds to a submit should cost 0.13 ms. Four
more alternating rounds of the admission bench alone (20 measured runs a
side), with a third binary that boxes the rare path of the take so the
submit's future carries a pointer: median 34.7 ms on main, 32.9 on the
head, 35.5 boxed; best runs 28.9, 29.2 and 29.1. The head is not slower,
and the box bought nothing, so it is not in the change. Lifecycle CPU went
the same way: +13.5% over one run a round in the first screen, -9.1% over
three in the second.

The Perf workflow's screen on the pull request (GitHub runner, base main
against head ce31262; the daemon is the same at the merged head):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 23.913 | 23.727 | -0.8% |
| admission | burst submit p99, ms | 2.589 | 2.423 | -6.4% |
| completion | release to terminal p99, ms | 6.875 | 6.295 | -8.4% |
| footprint | idle RSS, MiB | 15.264 | 15.525 | +1.7% |
| footprint | per idle bot, KiB | 1.854 | 1.74 | -6.1% |
| footprint | RSS after a turn each, MiB | 31.105 | 31.137 | +0.1% |
| footprint | CPU per turn, ms | 0.567 | 0.608 | +7.2% |
| lifecycle | CPU, s | 0.315 | 0.32 | +1.6% |
| lifecycle | p95 turn, ms | 579.066 | 575.744 | -0.6% |
| lifecycle | peak RSS, MiB | 23.389 | 23.182 | -0.9% |

Lone submit CPU is flat on the runner too. The same screen warned on two
Sonny rows the change does not touch: sky replay CPU (7.54 to 9.23 ms per
1k lines) and RSS (84.5 to 97.9 MiB). Sky's replay reads no configure
field; this change's Sonny paths are `/permissions` spreading, `regate`
and the config watcher.

## ssh's system config from the person's copy, a shell's `workdir`, nested repositories gone (#862)

What a turn pays, on each path:

- **A sandboxed command, from a daemon started with `--own-copy`** (the
  CLI's, on Linux, not as root): `Policy::new`, which already runs off the
  runtime thread, stamps each folder named (one listing plus a `stat` per
  file) and compares it with the stamp kept in memory. It copies again
  only when the stamp changed or the copy is gone, under a lock file
  beside the copy, so two processes never write it at once. A daemon
  started without `--own-copy` (macOS, root, every bench here) does none
  of it.
- **A shell call**: one `PathBuf::join` when it names a `workdir`. The
  check that names a missing folder runs only after a failed start.
- No store jobs, protocol or schema change, or state per bot.

Mean cost of the copy check and of a policy build, measured as a non-root user
on a 4-CPU Linux cloud container, release build. Three runs: 20,000 checks
and 2,000 policies, alternating, against a `/etc/ssh/ssh_config.d` with one
file:

| Measure | Run 1 | Run 2 | Run 3 |
| --- | ---: | ---: | ---: |
| Copy check, folder unchanged, µs | 2.9 | 4.4 | 3.2 |
| `Policy::new`, workspace-write, no `--own-copy`, µs | 1.9 | 3.0 | 1.9 |
| `Policy::new`, workspace-write, with it, µs | 5.5 | 8.2 | 5.3 |

So a sandboxed command pays about 3.5 µs more before its sandbox
starts. The bubblewrap launch that follows takes about 12 ms.

The Perf workflow's matched screen (GitHub runner, base main 1922ab4
against head b6d6a02) shows no daemon change past noise. Lone submit CPU
went 29.9 → 29.7 ms, burst submit p99 4.13 → 4.04 ms, release to terminal
p99 9.37 → 9.55 ms, idle RSS 15.57 → 15.60 MiB, CPU per turn 0.886 → 0.880
ms, lifecycle CPU 0.46 → 0.44 s, and p95 turn 577 → 576 ms. It warned on
one Sonny row: lookout seated at 100x10 went from 0.1 to 0.3 s. In that
head, the upgrade migration that takes nested repositories out of every
agent's sandbox inspected each bot (1,000 at 100x10) before the lookout
seated its leads. The bench starts each run on a new store, so it pays the
migration every time. A store pays it once. The migration now runs beside
the lookout's start. The same 100x10 screen on this container, main
against the fixed head:

| Measure | Base | Head |
| --- | ---: | ---: |
| Seated, s | 0.1 | 0.1 |
| Busy until, s | 0.6 | 1.1 |
| Start CPU, s | 0.11 | 0.28 |
| CPU per 1k deltas, ms | 6.25 | 6.62 |
| Note p95, ms | 2,483 | 2,636 |
| Untold turns | 0 | 0 |

Leads are seated as fast as on main. The once-per-store migration's
1,000 inspects show up as 0.17 s more lookout CPU at start, spread over
its first second. Once its record is written, a start pays one read of
the record.

## Speeds per model, spend by speed (protocol 63, schema 90)

A bot's speed is sent only to a model that serves it, looked up per call
in the provider's list of exact model ids, and each call's spend is kept by
model and the speed that served it. What each call pays:

- **A bot at standard** (most): nothing new. `speed_for` returns at once
  when the bot has no speed, so the prompt prefix, the pool key and the
  limits look up nothing.
- **A bot at fast or ultrafast**: a scan of at most nine `&'static str`
  ids for each of those three lookups, plus the person's `[speeds]`
  patterns only when they set any (an empty set names no path, so formats
  nothing).
- **Recording a call**: the same one `turn_models` upsert in the same
  transaction, keyed on one more short text column (`speed`, `standard`
  for nearly every row). The `usage` read groups by one more column.
- **Migration**: one rebuild of `turn_models` (copy, drop, rename) at the
  schema 90 upgrade; earlier rows count as `standard`.

The hot-path screen (`bench.perf_gate`'s benches, the Perf workflow's
script) on the same 4-CPU Linux container. Main 022f47d against the head,
two alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.382 | 41.948 | +6.5% |
| admission | burst submit p99, ms | 5.376 | 4.789 | -10.9% |
| completion | release to terminal p99, ms | 10.486 | 11.351 | +8.2% |
| footprint | idle RSS, MiB | 15.07 | 15.533 | +3.1% |
| footprint | per idle bot, KiB | 1.88 | 1.864 | -0.9% |
| footprint | RSS after a turn each, MiB | 26.584 | 26.736 | +0.6% |
| footprint | CPU per turn, ms | 0.902 | 0.948 | +5.2% |
| sonny | quiet window CPU, ms/s | 1.535 | 1.355 | -11.7% |
| sonny | quiet window RSS, MiB | 22.8 | 22.95 | +0.7% |
| sonny | sky replay CPU per 1k lines, ms | 12.48 | 12.945 | +3.7% |
| sonny | sky replay RSS, MiB | 84.3 | 89.3 | +5.9% |
| lifecycle | CPU, s | 0.635 | 0.575 | -9.4% |
| lifecycle | p95 turn, ms | 588.297 | 585.896 | -0.4% |
| lifecycle | peak RSS, MiB | 23.621 | 23.381 | -1.0% |

Store work is the same on both sides (128 jobs for each admission submit
phase, the same operation counts in the completion and footprint runs),
and the gate warned on no row: every move is inside the runner's spread,
in both directions (lone submit CPU read +12% on a change that added
nothing to a submit in the screen before this one). The benches run at
standard, which is what nearly every call is.

## Daemon start after upgrades, keys from `~/.agent/env`, open-file limit

No turn, store or socket path changes: the store and socket locks wait only
in a daemon started with `--await-owner` (a replacement), the env file is
read only by an `agent` that starts a daemon, and `stats` reads its open
files off the run loop. The daemon raises its soft open-file limit at start
and the commands it runs inherit the raised one. Handing each command the
limit the daemon found was measured and not kept: it needs a `pre_exec`
hook, which makes Rust start the command by fork and exec rather than
posix_spawn (which has no way to set a limit, on Linux or macOS). Linux
sandboxed commands already start that way (bubblewrap's descriptors);
unsandboxed ones and every macOS command would have paid.

Same release binary, 4-CPU Linux container, one turn of 200 `true` shell
calls in one model response, three alternating rounds, total ms:

| Daemon started with | Round 1 | Round 2 | Round 3 |
| --- | ---: | ---: | ---: |
| soft = hard (no hook, posix_spawn) | 152 | 168 | 177 |
| soft 1024, raised to 20000 (hook, fork) | 221 | 291 | 233 |

About 0.35 ms more per unsandboxed command for a daemon of this size; a
standalone spawn loop puts fork's extra at 0.6 ms for a 15 MiB process and
1 ms for 30 MiB, against a command's own start (a shell) of a few ms. With
no hook, commands start exactly as before this change.

## A message lifts a wait the agent started (protocol 64, schema 91, #876)

A message that joins a turn waiting on an approval or a client's answer
lifts that call to the background as a `proc:N` handle; waits the agent
did not start keep the message. What each path pays:

- **A turn with no lifted call**: nothing new on submit, admission or a
  call's completion. The bot's `approvals` listing reads its running
  turn's calls as before; a call there with no handle of its own looks up
  the answered call it is a step of in `answers_call`, one probe that
  finds nothing for an ordinary call. Its lifted branches start from the
  partial index `processes_bot_running`, so a bot with no running command
  reads no other bot's (the query-plan gate checks it).
- **The lift**: one store op (`lift`) per call a message lifts, in place
  of the steer's wait for the verdict; its time, when a gate or answer
  has one, goes on the run loop's one schedule (no task, no timer).
- **The lifted call's end**: one store op, as a background command's end.
  A result with pictures is built, and a wait's pictures taken out of a
  shared result, on a blocking worker, never on the runtime thread; the
  store job hands the result back instead of a copy. A kill by handle
  takes the call's time off the schedule as it commits, and a killable
  run's registration goes when the run is dropped, so a pause leaves none
  behind.

The Perf workflow's screen (`bench.perf_gate`, GitHub's ubuntu-24.04
runner), the pull request's base against head d21a85e, two alternating
rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 36.39 | 36.447 | +0.2% |
| admission | burst submit p99, ms | 4.702 | 4.726 | +0.5% |
| completion | release to terminal p99, ms | 11.049 | 11.409 | +3.3% |
| footprint | idle RSS, MiB | 15.799 | 15.828 | +0.2% |
| footprint | per idle bot, KiB | 1.858 | 2.04 | +9.8% |
| footprint | RSS after a turn each, MiB | 26.881 | 28.086 | +4.5% |
| footprint | CPU per turn, ms | 1.01 | 1.005 | -0.5% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 25.0 | +100.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 6.25 | 5.0 | -20.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.0 | 5.125 | +2.5% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.5 | 5.62 | +2.2% |
| sonny | lookout note p95 at 10x100, ms | 2502.0 | 2444.0 | -2.3% |
| sonny | lookout note p95 at 100x10, ms | 2589.5 | 2689.5 | +3.9% |
| sonny | quiet window CPU, ms/s | 1.155 | 0.77 | -33.3% |
| sonny | quiet window RSS, MiB | 23.2 | 23.0 | -0.9% |
| sonny | sky replay CPU per 1k lines, ms | 12.94 | 13.405 | +3.6% |
| sonny | sky replay RSS, MiB | 78.5 | 82.25 | +4.8% |
| lifecycle | CPU, s | 0.535 | 0.525 | -1.9% |
| lifecycle | p95 turn, ms | 595.696 | 580.987 | -2.5% |
| lifecycle | peak RSS, MiB | 23.404 | 23.572 | +0.7% |

Store work is the same on both sides: the gate counts every store job in
the admission, completion and footprint runs and failed on none. The one
warning, the lookout's CPU at 10x1, is 12.5 ms against 25 ms per 1k
deltas: a run that small reads its CPU in whole ticks, so one tick more
doubles it, and the same bench at 10x10 moved the other way. No path the
screen runs lifts a call, and the change keeps nothing per bot (the
schedule and the kill registrations hold only lifted calls and running
commands); per idle bot read 0.18 KiB more and after a turn 1.2 MiB more,
both under the gate's 15%, the latter as wide as earlier screens' spread
for that row (-3.7% and +4.1% on changes that touched no memory).

## Messages split from turns (protocol 65, schema 92)

Every submission is now a `messages` row with its own number, and only a
message that opens a run has a `turns` row. This changes the admission
path: a new message writes a `messages` row and, when it starts at once,
a `turns` row beside it.

Store alone, in process: 32 bots, 60 rounds in memory, each round a
new submission per bot, a finish, a duplicate resend and an event page.
Mean µs per call, alternating base and head:

| Call | main | head before trims | head |
| --- | ---: | ---: | ---: |
| new submission | 67 to 81 | 93 to 102 | 73 |
| duplicate resend | 20 to 26 | 33 to 36 | 7 |
| finish | 62 to 79 | 69 to 74 | 74 |
| event page | 247 to 313 | 291 to 309 | 295 |

There were two trims. A resend reads its earlier message with a cached
statement that also says whether that message opened a turn. Before, it
prepared a join and then asked again. A message that starts at once is
written as already taken by the turn it opens, so it never enters the
line's partial indexes and then leaves them.

Daemon screen (`bench.perf_gate`), 4-CPU Linux container, two
alternating rounds of each bench against main:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 35.502 | 39.017 | +9.9% |
| admission | burst submit p99, ms | 4.611 | 4.305 | -6.6% |
| completion | release to terminal p99, ms | 12.096 | 10.438 | -13.7% |
| footprint | idle RSS, MiB | 17.836 | 15.693 | -12.0% |
| footprint | per idle bot, KiB | 1.598 | 1.858 | +16.3% |
| footprint | RSS after a turn each, MiB | 28.219 | 27.639 | -2.1% |
| footprint | CPU per turn, ms | 0.893 | 0.928 | +4.0% |
| lifecycle | CPU, s | 0.54 | 0.595 | +10.2% |
| lifecycle | p95 turn, ms | 582.62 | 586.602 | +0.7% |
| lifecycle | peak RSS, MiB | 24.672 | 23.943 | -3.0% |

Store work counts are the same on both sides, and the gate warned on no
row. The CPU rows overlap run to run: lone submit CPU was 31.6 to 43.1 ms
on main and 31.0 to 43.2 ms on head. A separate interleaved screen
against 0.9.2 put the team-point store load at the same CPU and turn
p95, with peak memory about 0.85 MiB higher. Of that, about 0.14 MiB is
the larger binary. The rest is a larger schema and more cached statements
per connection.

Upgrade: a schema-90 store made of 50 bots and 1,200 turns (queued,
steered and attached messages), copied 60 times to 72,000 turns, 247,730
events and 75.8 MiB. Its steers' `steered` events no longer match their
copies, so every copy goes through the time-based fallback, which is the
worst case. Daemon ready, two runs each:

| Binary | Ready, s |
| --- | ---: |
| main, schema 90, no upgrade | 0.010 to 0.012 |
| head, first fallback | 21.3 to 21.4 |
| head | 2.2 to 2.4 |

The first fallback counted every earlier run of the bot for each
message. It now looks only at the last two runs to start, through a
temporary index on `(bot, started_ms)`, and gives the same answers, ties
included.

## Refusal records, daemon fallbacks (protocol 66, schema 93)

A failed turn now keeps its error on its `turns` row, a refusal keeps the
provider's explanation and how far the answer got, and the daemon reads
`[fallbacks]` at start. What each path pays:

- **A provider call**: one header lookup when the response arrives, over
  three names, and a clone of the value it finds (a few dozen bytes). It
  joins the error's facts only when the call fails.
- **A turn's start**: when the bot names no fallback, one pattern match
  of the turn's model against the daemon's `[fallbacks]`. An empty table
  answers before matching.
- **A turn's end**: a completed turn writes the new `error` column as
  NULL in the same `UPDATE` as before. A failed turn writes one bounded
  JSON object there. No new statement, index or store job.
- **A `turns` read**: one more column, parsed only when it is not NULL.

Daemon screen (`bench.perf_gate`), 4-CPU Linux container, base main
6a1dc03 against head 42e1e27, two alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.894 | 39.799 | +5.0% |
| admission | burst submit p99, ms | 4.498 | 4.684 | +4.1% |
| completion | release to terminal p99, ms | 10.466 | 10.023 | -4.2% |
| footprint | idle RSS, MiB | 15.855 | 16.014 | +1.0% |
| footprint | per idle bot, KiB | 1.874 | 1.792 | -4.4% |
| footprint | RSS after a turn each, MiB | 27.236 | 29.092 | +6.8% |
| footprint | CPU per turn, ms | 0.919 | 0.89 | -3.2% |
| lifecycle | CPU, s | 0.595 | 0.565 | -5.0% |
| lifecycle | p95 turn, ms | 585.212 | 580.048 | -0.9% |
| lifecycle | peak RSS, MiB | 24.068 | 23.623 | -1.9% |

Store work counts are the same on both sides, and the gate warned on no
row. RSS after a turn each was 26.6 to 28.7 MiB on main and 27.0 to 29.8
MiB on head across the six runs, so the two ranges overlap. Lone submit
CPU has spanned 31 to 43 ms on one binary in earlier screens. The
lifecycle row, which runs whole turns, is lower on head for both CPU and
memory.

## Compaction failures kept with their turn (schema 94)

A turn's end now reads its last compaction outcome, which is one probe of
`events(turn, kind, id)`. A summary that is due first reads the bot's last
refused summary from its own row (`bots.refused_summary`, a primary-key
read). Only a failed summary writes that column, so no other write touches
it. The screen below ran while that check was a partial index on `events`;
the row read that replaced it does less work.

The Perf workflow's daemon screen (`bench.perf_gate`) compared this head
against main on the CI runner:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 28.598 | 27.61 | -3.5% |
| admission | burst submit p99, ms | 2.99 | 2.976 | -0.5% |
| completion | release to terminal p99, ms | 7.743 | 7.91 | +2.2% |
| footprint | idle RSS, MiB | 15.941 | 15.918 | -0.1% |
| footprint | per idle bot, KiB | 1.854 | 1.854 | +0.0% |
| footprint | RSS after a turn each, MiB | 29.053 | 28.174 | -3.0% |
| footprint | CPU per turn, ms | 0.706 | 0.707 | +0.2% |
| lifecycle | CPU, s | 0.39 | 0.385 | -1.3% |
| lifecycle | p95 turn, ms | 612.282 | 618.897 | +1.1% |
| lifecycle | peak RSS, MiB | 24.217 | 23.855 | -1.5% |

The gate's store-work check passed, and no daemon row warned. Every change
is within the run-to-run spread of earlier screens. The one warning was a
Sonny row this change does not touch: lookout CPU at 10x1 went from 6.25
to 12.5 ms. That row is one or two samples of a 6.25 ms tick, and it showed
the same doubling on an earlier head of this change.

## Daemon stats: call timing, footprint, request holds (protocol 67, schema 95)

Every answered call now carries `model_ms`, `first_token_ms` and
`daemon_ms`, `stats` reports the daemon's process footprint and how long
each kind of request held the service loop, and spend by model keeps its
timed rounds. What each path pays:

- **A provider call**: two `Instant` reads (the send and the start of
  output, the latter once per call in the stream parser) and, on success,
  five relaxed atomic adds for the `stats` totals.
- **A turn's clock**: one `Instant` read where each round starts and after
  each call returns, and one subtraction per call. No allocation.
- **A request on the service loop**: one `Instant` read either side of
  dispatch and an update of that op's entry in a map the loop alone
  touches; the entry is allocated once per kind of request.
- **A recorded call**: the same `turn_models` upsert and `turns` update as
  before, with four and one more integer parameters. No new statement,
  index or store job.
- **`stats`**: the footprint is read off the loop (`getrusage`,
  `/proc/self/status` or `proc_pidinfo`), beside the open-file count it
  already read there.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main e1fff4a against head 8122f35, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.008 | 36.259 | -2.0% |
| admission | burst submit p99, ms | 4.368 | 4.396 | +0.6% |
| completion | release to terminal p99, ms | 11.0 | 11.249 | +2.3% |
| footprint | idle RSS, MiB | 15.928 | 16.275 | +2.2% |
| footprint | per idle bot, KiB | 1.796 | 1.716 | -4.5% |
| footprint | RSS after a turn each, MiB | 28.406 | 27.57 | -2.9% |
| footprint | CPU per turn, ms | 1.001 | 1.002 | +0.1% |
| lifecycle | CPU, s | 0.545 | 0.53 | -2.8% |
| lifecycle | p95 turn, ms | 575.963 | 579.204 | +0.6% |
| lifecycle | peak RSS, MiB | 23.938 | 23.975 | +0.2% |

Store work per turn is the same on both sides, and the gate warned on no
row. Every change is inside the run-to-run spread of earlier screens; the
lifecycle row, which runs whole turns through the timed paths, is lower on
head for CPU and level for latency and memory.

## No carry-forward note (protocol 68, schema 96)

The `note` tool and the pinned note are gone. What each path saves:

- **A model call**: one tool schema fewer in every request that offered
  `note`, and no pinned note item in the context prefix.
- **The window state query**: one join fewer and two columns fewer per
  row.
- **A recorded call**: no note write at tool finish and no note field on
  the event.
- **The minimum context check**: no note bytes to add.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main 987a276 against head cc89866, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 28.362 | 28.154 | -0.7% |
| admission | burst submit p99, ms | 2.916 | 2.931 | +0.5% |
| completion | release to terminal p99, ms | 8.191 | 8.035 | -1.9% |
| footprint | idle RSS, MiB | 15.891 | 15.807 | -0.5% |
| footprint | per idle bot, KiB | 1.816 | 1.816 | +0.0% |
| footprint | RSS after a turn each, MiB | 29.48 | 27.754 | -5.9% |
| footprint | CPU per turn, ms | 0.727 | 0.719 | -1.1% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 12.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 5.0 | 4.375 | -12.5% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.125 | 3.94 | -4.5% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 4.56 | 4.69 | +2.9% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 3094.5 | 2660.5 | -14.0% |
| sonny | lookout note p95 at 100x10, ms | 2689.0 | 3185.0 | +18.4% |
| sonny | quiet window CPU, ms/s | 0.79 | 0.96 | +21.5% |
| sonny | quiet window reads, KiB/s | 0.25 | 0.25 | +0.0% |
| sonny | quiet window requests, /s | 0.71 | 0.695 | -2.1% |
| sonny | quiet window RSS, MiB | 24.2 | 24.05 | -0.6% |
| sonny | sky replay CPU per 1k lines, ms | 9.69 | 9.855 | +1.7% |
| sonny | sky replay RSS, MiB | 75.95 | 82.3 | +8.4% |
| lifecycle | CPU, s | 0.38 | 0.37 | -2.6% |
| lifecycle | p95 turn, ms | 698.841 | 654.826 | -6.3% |
| lifecycle | peak RSS, MiB | 24.256 | 24.639 | +1.6% |

Store work per turn is the same on both sides, and every daemon row is
level or lower on head. The gate warned on two Sonny rows the change does
not touch: Sonny's only change is one label in the transcript's match on
tool names. The same lookout note p95 fell 14% at the other size in the
same run, and quiet window CPU has swung by 16% and 33% on earlier screens
with no Sonny change (above), so both are the runner's spread.

## No look for ready work after every end

The service loop looked for a ready message (`next_ready`, a query on the
store's writer) after every turn that ended and every slot that opened,
and waited for the answer, though almost every end leaves nothing ready.
At a thousand bots or more that wait was most of the loop's time, and
every request queued behind it. Now the end's own store job says whether
it promoted the bot's next message (one indexed lookup in a job it already
runs), and the loop looks only then. A slot opening needs no look: the
hint is cleared only when a look finds nothing, and stays set while a full
daemon keeps ready work waiting.

`bench.scale_screen` (new), 2,048 bots streaming back to back, 2.3 s calls
with lengths spread by half either way, one firehose follower, 20 s
windows, 4-CPU Linux cloud box, base main afe098f against head, three
alternating rounds each:

| Measure | Base | Head |
| --- | ---: | ---: |
| turns a second (ideal 890) | 826, 863, 870 | 881, 883, 886 |
| `submit` answer p50, ms | 176.9, 24.0, 32.2 | 3.3, 3.5, 3.5 |
| `submit` answer p95, ms | 396.8, 294.9, 299.6 | 26.2, 16.4, 11.8 |
| turn p50, ms (ideal 2,300) | 2,475, 2,359, 2,345 | 2,319, 2,319, 2,308 |
| daemon CPU per turn, ms | 1.48, 1.37, 1.38 | 1.35, 1.36, 1.36 |
| store jobs per turn | 7.99, 8.11, 8.06 | 7.63, 7.55, 7.56 |
| `next_ready` looks in the window | 7,104, 8,081, 7,856 | 0, 0, 0 |
| loop time waiting on `next_ready` | 80%, 74%, 76% | 0% |

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main afe098f against head 109e113, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 27.708 | 28.121 | +1.5% |
| admission | burst submit p99, ms | 2.844 | 2.971 | +4.5% |
| completion | release to terminal p99, ms | 7.919 | 8.522 | +7.6% |
| footprint | idle RSS, MiB | 16.002 | 16.07 | +0.4% |
| footprint | per idle bot, KiB | 1.874 | 1.802 | -3.8% |
| footprint | RSS after a turn each, MiB | 30.041 | 39.121 | +30.2% |
| footprint | CPU per turn, ms | 0.726 | 0.722 | -0.5% |
| lifecycle | CPU, s | 0.395 | 0.385 | -2.5% |
| lifecycle | p95 turn, ms | 577.713 | 612.176 | +6.0% |
| lifecycle | peak RSS, MiB | 24.385 | 24.736 | +1.4% |

Store work per turn falls on head: `bench.footprint` counts 7.00 jobs a
turn against 7.36 to 7.39, and half the commits (0.26 to 0.35 a turn
against 0.51 to 0.60), since an end no longer queues a look behind it. The
gate warned on no row. The RSS after a turn each is the allocator's
high-water mark from 1,000 turns at once, and moves by whole MiB between
runs: three alternating `bench.footprint --repeat 2` rounds on a 4-CPU
Linux cloud box gave 29.3 to 32.9 MiB on base and 28.9 to 36.0 on head,
both with a median of 31.3. The Sonny rows are untouched by the change.

The next ceiling is the store's single writer (#900).

## A steer lets a quick answered call finish (protocol 70)

A steer lifts a call its client answers only when the tool is declared
with `lift` or a step of the call waits on a gate. What each path does now:

- **A quick answered call under a steer** (Sonny's margin, memory, react):
  no lift commit, no `processes` row, no handle and no later `wait` round;
  the answer is taken in the same hold, and the steer joins at the next
  boundary.
- **A call that will lift**: held live until its 250 ms grace ends rather
  than parked at the 250 ms answer hold and resumed by the steer, which
  saves a park commit and a resume.
- **A parked answer wait woken by a steer**: `wake` reads one more column
  of the call's `answers` row, and the bot's record only when the call's
  step is not waiting on a gate.
- **A step that starts waiting on a gate**: one `joining_steer` read, only
  when it is the first step to pause its call.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main c5fa712 against head 0cd7d50, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.791 | 38.332 | +1.4% |
| admission | burst submit p99, ms | 4.269 | 4.285 | +0.4% |
| completion | release to terminal p99, ms | 12.032 | 11.556 | -4.0% |
| footprint | idle RSS, MiB | 15.893 | 16.066 | +1.1% |
| footprint | per idle bot, KiB | 1.838 | 1.704 | -7.3% |
| footprint | RSS after a turn each, MiB | 29.014 | 30.045 | +3.6% |
| footprint | CPU per turn, ms | 1.029 | 1.065 | +3.5% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 18.75 | +50.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 6.25 | 5.625 | -10.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.435 | 5.56 | +2.3% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 6.12 | 6.44 | +5.2% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2340.0 | 2408.5 | +2.9% |
| sonny | lookout note p95 at 100x10, ms | 2396.0 | 2513.5 | +4.9% |
| sonny | quiet window CPU, ms/s | 0.96 | 1.17 | +21.9% |
| sonny | quiet window reads, KiB/s | 0.25 | 0.26 | +4.0% |
| sonny | quiet window requests, /s | 0.695 | 0.74 | +6.5% |
| sonny | quiet window RSS, MiB | 24.05 | 24.15 | +0.4% |
| sonny | sky replay CPU per 1k lines, ms | 14.48 | 13.765 | -4.9% |
| sonny | sky replay RSS, MiB | 72.85 | 69.1 | -5.1% |
| lifecycle | CPU, s | 0.575 | 0.565 | -1.7% |
| lifecycle | p95 turn, ms | 590.401 | 580.248 | -1.7% |
| lifecycle | peak RSS, MiB | 24.396 | 24.34 | -0.2% |

Store work per turn is the same on both sides; the screen's turns run no
answered call, so the paths above do not show in it. Every daemon row is
inside the run-to-run spread of earlier screens, and lifecycle is lower on
head for CPU and latency. The gate warned on quiet window CPU, which has
swung by 16% to 33% on earlier screens with no Sonny change; Sonny's only
change is three fields in the tools it declares. The 10x1 lookout row is
one timer tick of 6.25 ms over a thousand deltas, and the same measure fell
10% at 10x10 in the same run.

## Background commands: no default timeout, a bot's share pruned (#896, #901)

#896: a background command given no `timeout_ms` runs until it exits, so it
arms no timer; one with a `timeout_ms` is unchanged. #901: each bot keeps at
most the process bound's number of background commands, and starting one
past them kills the one it started or waited on least recently, as Codex
prunes a session's processes. What each path costs:

- **A background start**: one lock of the running-command map and one scan
  of it, which holds at most the process bound plus its line (128 by
  default): no allocation, no store work, no timer.
- **A wait on proc handles**: one use counter set per handle under the same
  lock, after the ownership check it already made; nothing for a wait on
  messages alone.
- **Per running background command**: an owner and a use counter, 16 bytes.

None of the screened benches start background commands, so every row below
measures paths the change leaves alone; store work per turn is the same on
both sides in both screens.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, alternating rounds. #896, base main 4e17d3b against head 9c31bb5:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 36.354 | 35.366 | -2.7% |
| admission | burst submit p99, ms | 4.403 | 4.217 | -4.2% |
| completion | release to terminal p99, ms | 11.561 | 11.321 | -2.1% |
| footprint | idle RSS, MiB | 15.92 | 15.852 | -0.4% |
| footprint | per idle bot, KiB | 1.712 | 1.81 | +5.7% |
| footprint | RSS after a turn each, MiB | 29.295 | 27.496 | -6.1% |
| footprint | CPU per turn, ms | 1.036 | 0.999 | -3.6% |
| lifecycle | CPU, s | 0.54 | 0.535 | -0.9% |
| lifecycle | p95 turn, ms | 580.476 | 578.868 | -0.3% |
| lifecycle | peak RSS, MiB | 24.199 | 24.053 | -0.6% |

#901, base main 20de562 (with #896) against head d90db68:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 35.123 | 34.547 | -1.6% |
| admission | burst submit p99, ms | 3.805 | 3.777 | -0.7% |
| completion | release to terminal p99, ms | 9.753 | 10.226 | +4.8% |
| footprint | idle RSS, MiB | 16.0 | 16.156 | +1.0% |
| footprint | per idle bot, KiB | 1.852 | 1.75 | -5.5% |
| footprint | RSS after a turn each, MiB | 29.312 | 29.797 | +1.7% |
| footprint | CPU per turn, ms | 0.926 | 0.929 | +0.3% |
| lifecycle | CPU, s | 0.48 | 0.48 | -0.0% |
| lifecycle | p95 turn, ms | 706.6 | 578.011 | -18.2% |
| lifecycle | peak RSS, MiB | 24.594 | 24.496 | -0.4% |

No row rose past the gate's 15% warning, and the one move that size is the
lifecycle p95 falling. The two moves past 5% otherwise go opposite ways for the same per-idle-bot figure across
the two screens (+5.7%, -5.5%), and completion p99 at +4.8% is 0.47 ms on a
path neither change touches. Sonny's rows are left out: neither PR changes
Sonny.

## No web tool for a sandbox off the network

A bot whose sandbox keeps it off the network (`read-only`, or
`workspace-write` without `network`) is neither offered nor runs
`web_fetch` or `web_search`. What each path pays:

- **A model call**: one bool check for the hosted search, and the tool
  list borrowed as before. Only an offline bot that has a web tool builds
  a filtered copy of its tool names, which the encoding cache keys as it
  keys any selection.
- **A tool call**: the "may it call this" check reads the same list, plus
  one bool and a name match for an offline bot.
- **The store**: nothing new.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main c5fa712 against head 2b40ff0, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 36.892 | 37.18 | +0.8% |
| admission | burst submit p99, ms | 4.296 | 4.295 | -0.0% |
| completion | release to terminal p99, ms | 11.706 | 11.487 | -1.9% |
| footprint | idle RSS, MiB | 15.799 | 15.973 | +1.1% |
| footprint | per idle bot, KiB | 1.862 | 1.778 | -4.5% |
| footprint | RSS after a turn each, MiB | 30.268 | 29.131 | -3.8% |
| footprint | CPU per turn, ms | 1.02 | 1.027 | +0.7% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 18.75 | +50.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 5.625 | 5.625 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.315 | 5.25 | -1.2% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.56 | 5.625 | +1.2% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2448.0 | 2456.0 | +0.3% |
| sonny | lookout note p95 at 100x10, ms | 2492.0 | 2458.0 | -1.4% |
| sonny | quiet window CPU, ms/s | 0.95 | 1.325 | +39.5% |
| sonny | quiet window reads, KiB/s | 0.24 | 0.24 | +0.0% |
| sonny | quiet window requests, /s | 0.685 | 0.68 | -0.7% |
| sonny | quiet window RSS, MiB | 24.0 | 23.95 | -0.2% |
| sonny | sky replay CPU per 1k lines, ms | 13.135 | 13.29 | +1.2% |
| sonny | sky replay RSS, MiB | 75.75 | 77.3 | +2.0% |
| lifecycle | CPU, s | 0.54 | 0.525 | -2.8% |
| lifecycle | p95 turn, ms | 585.158 | 577.885 | -1.2% |
| lifecycle | peak RSS, MiB | 24.209 | 24.643 | +1.8% |

Store work per turn is the same on both sides, and every daemon row is
within 2%, or lower, on head (none of these benches runs an offline bot
with a web tool, so they measure the check every bot pays). The two Sonny
rows that moved belong to code this change doesn't touch: no Sonny source
changed. The lookout's 10x1 row counts a handful of 6 ms ticks, so one
tick is the 50%, and quiet window CPU has swung by 16% to 33% on earlier
screens with no Sonny change. Both are the runner's spread.

## Stats: waits for the loop, the loop's own work, runtime, hub and pacer counts

`stats` now says where a busy daemon's time goes without a profiler: how
long each request waited for the service loop before dispatch, how long
each of the loop's own chores held it, how busy the async runtime was, what
the event hub carried and dropped, and what each provider pool did to its
calls (admitted, waited, parked, closed, overloads). What each path pays:

- **A request**: the line's read time travels with it (one `Instant`
  read); at dispatch, one subtraction and two adds into the op's entry.
- **A loop chore**: one `Instant` read either side and an update of its
  entry in a map the loop alone touches.
- **An event**: two relaxed atomic adds (published, delivered) per
  follower queue.
- **A paced call**: three integer adds under the pool lock it already holds.
- **`stats`**: tokio's own runtime counters, read with a few loads.

`bench.scale_screen`, 2,048 bots streaming back to back, 2.3 s calls spread
by half, 20 s windows, 4-CPU Linux cloud box, base (the next_ready fix)
against head, alternating rounds:

| Measure | Base | Head |
| --- | ---: | ---: |
| turns a second (ideal 890) | 886, 890 | 884, 888 |
| `submit` answer p50, ms | 3.4, 3.0 | 3.3, 2.8 |
| daemon CPU per turn, ms | 1.35, 1.33 | 1.35, 1.33 |
| runtime thread CPU, % | 48.6, 47.6 | 48.4, 47.8 |

No store job, statement or allocation per call is added.

Daemon screen (`bench.perf_gate`'s benches), same 4-CPU box, base main
a4febaf against head, two alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 26.513 | 30.798 | +16.2% |
| admission | burst submit p99, ms | 4.022 | 4.232 | +5.2% |
| completion | release to terminal p99, ms | 9.571 | 9.432 | -1.5% |
| footprint | idle RSS, MiB | 16.207 | 15.947 | -1.6% |
| footprint | per idle bot, KiB | 1.788 | 1.788 | +0.0% |
| footprint | RSS after a turn each, MiB | 31.719 | 30.82 | -2.8% |
| footprint | CPU per turn, ms | 0.811 | 0.755 | -6.9% |
| lifecycle | CPU, s | 0.455 | 0.42 | -7.7% |
| lifecycle | p95 turn, ms | 582.53 | 578.291 | -0.7% |
| lifecycle | peak RSS, MiB | 24.92 | 24.482 | -1.8% |

Store work per turn is the same (`bench.footprint` 7.001 jobs a turn on
both). The gate warned on no row: each side's runs overlap the other's.
The lone submit row moved most, so three more alternating admission
rounds ran: over all 25 runs a side, the 32 lone submits took a median of
26.4 ms of daemon CPU on base (23.9 to 33.2) and 29.9 on head (24.1 to
34.6), burst submits 12.0 against 13.0, and burst creates 5.3 against 5.7.
Nothing the change adds runs long enough for that: a request pays one
clock read on this box's vDSO `tsc` clock and three adds, and the measures
of whole turns, which pay the same per request, fall on head (footprint
CPU per turn, lifecycle CPU, and `bench.scale_screen` above). The
difference most likely comes from the two builds' code layout, not the
counting; this was not proven further.

## Person's words in the reviewer (protocol 71)

The `prompts` read takes a second budget, `persons`, for the person's own
earlier words (`persons_each` bounds each message). The reviewer asks for
it once a round, and once more for each agent that delegated the work.
The listing reads ids and byte lengths through the partial index
`messages_persons`, looks at most 256 rows, and loads a body only when it
fits, so a read is bounded however long the conversation grows. Nothing on
the turn path changes: a turn, a submit, and an end run the same store
jobs as before.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main a6dd08c against head 77fa056, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.855 | 36.942 | -2.4% |
| admission | burst submit p99, ms | 4.294 | 4.364 | +1.6% |
| completion | release to terminal p99, ms | 12.048 | 11.725 | -2.7% |
| footprint | idle RSS, MiB | 15.992 | 16.154 | +1.0% |
| footprint | per idle bot, KiB | 1.736 | 1.914 | +10.3% |
| footprint | RSS after a turn each, MiB | 34.824 | 36.354 | +4.4% |
| footprint | CPU per turn, ms | 1.019 | 1.032 | +1.2% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 18.75 | 12.5 | -33.3% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 5.625 | 5.0 | -11.1% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.94 | 5.0 | +1.2% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.685 | 5.56 | -2.2% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2405.5 | 2438.5 | +1.4% |
| sonny | lookout note p95 at 100x10, ms | 2442.5 | 2433.0 | -0.4% |
| sonny | quiet window CPU, ms/s | 0.99 | 0.98 | -1.0% |
| sonny | quiet window reads, KiB/s | 0.25 | 0.25 | +0.0% |
| sonny | quiet window requests, /s | 0.71 | 0.705 | -0.7% |
| sonny | quiet window RSS, MiB | 23.8 | 23.35 | -1.9% |
| sonny | sky replay CPU per 1k lines, ms | 13.535 | 13.66 | +0.9% |
| sonny | sky replay RSS, MiB | 78.9 | 74.25 | -5.9% |
| lifecycle | CPU, s | 0.525 | 0.55 | +4.8% |
| lifecycle | p95 turn, ms | 605.557 | 577.208 | -4.7% |
| lifecycle | peak RSS, MiB | 24.525 | 23.994 | -2.2% |

The gate passed with no warning, so store work per turn did not rise. The
per idle bot row is a 0.18 KiB move on a 2 KiB figure, inside the 1.60 to
2.04 KiB this row has shown on earlier screens (above); the change adds
nothing to an idle bot. The index is partial: only a message the person
wrote enters it, when its turn takes it, beside the message indexes that
write already updates.

## A terminal's reads redacted as one stream (#937)

A terminal (`write_stdin`) now runs its reads through the same exact
streaming redactor a retained output's file uses, instead of a hold scan
plus a re-redaction of what the last read showed. What each path pays:

- **A terminal read**: one linear pass over what was read (line ends,
  credentials, PEM blocks, secret fields), holding only what may still be
  redacted. Before, each read scanned for a hold, then redacted the text
  together with the field opening shown before it.
- **A terminal's state**: one `Credentials` handle (an `Arc`) and the
  redactor's hold buffers, which are empty between values.
- **The store**: nothing new.

The terminal read path itself, 4,000 reads of 1 to 4 KiB of shell output
(a directory listing and an `export` of a secret field), two credentials
and four secret fields, release build, best of 7 on one machine:

| Side | Time for 4,000 reads |
| --- | ---: |
| main (362029d) | 103.7 ms |
| head | 44.8 ms |

The Perf workflow's screen on 9e075d2, base against head:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 28.258 | 28.406 | +0.5% |
| admission | burst submit p99, ms | 2.851 | 2.875 | +0.9% |
| completion | release to terminal p99, ms | 8.039 | 8.564 | +6.5% |
| footprint | idle RSS, MiB | 16.225 | 16.256 | +0.2% |
| footprint | per idle bot, KiB | 1.966 | 1.924 | -2.1% |
| footprint | RSS after a turn each, MiB | 34.078 | 36.199 | +6.2% |
| footprint | CPU per turn, ms | 0.731 | 0.721 | -1.4% |
| lifecycle | CPU, s | 0.385 | 0.385 | +0.0% |
| lifecycle | p95 turn, ms | 662.753 | 615.985 | -7.1% |
| lifecycle | peak RSS, MiB | 25.406 | 24.727 | -2.7% |

Store work per turn is the same on both sides, and the gate passed. None
of these benches opens a terminal, so none runs the changed path; the two
rows past 5% (completion p99 at 0.5 ms, RSS after a turn each) are within
the runner's spread on earlier screens, and lifecycle moves the other way.
Sonny's rows are left out: no Sonny source changed.

## Tracked detached commands (protocol 72, schema 97)

A detached command is a `proc:N` handle now, recorded with its pid and its
leader's start so a later daemon finds it again, and `processes` lists what
runs. What each path costs:

- **A background command or terminal start**: the same one `process_start`
  job, which now also writes the kind, the command's first 512 bytes and
  the start time into the row it already wrote. No new job, no new index.
- **A foreground command**: a copy of at most 512 bytes of its command,
  kept for the row a steer would make; nothing else.
- **A detached command**: two store jobs (its row before it starts, its
  pid and start after), on a path no screen runs; the one watcher task it
  had, which now also listens for a stop on its handle.
- **A call a message lifted that runs**: one store job beside its start,
  recording its kind and start time.
- **Daemon start**: one read of the running rows' partial index for
  detached rows, and per row a `/proc` stat read and a group probe off the
  runtime thread. A command found again is then watched by its leader's
  start, one stat file a second, as the one this daemon started waits on
  its child: the walk of every process for what is left of its group
  comes only after its leader has gone.
- **`processes`**: a read through `processes_bot_running`, the partial
  index of running rows, a page of at most 128 at a time, so it costs
  what runs, not the history. Sonny's `/ps` reads it every two seconds
  only while it is open.
- **An idle bot**: nothing.

Daemon and Sonny screen (`bench.perf_gate`), the Perf workflow's Linux
runner, base main c5fa712 against head d52771e, alternating rounds:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 28.769 | 28.693 | -0.3% |
| admission | burst submit p99, ms | 3.036 | 2.899 | -4.5% |
| completion | release to terminal p99, ms | 8.654 | 8.577 | -0.9% |
| footprint | idle RSS, MiB | 16.008 | 16.037 | +0.2% |
| footprint | per idle bot, KiB | 1.818 | 1.898 | +4.4% |
| footprint | RSS after a turn each, MiB | 31.895 | 30.1 | -5.6% |
| footprint | CPU per turn, ms | 0.763 | 0.755 | -1.0% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 12.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 4.375 | 5.0 | +14.3% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.06 | 4.12 | +1.5% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 4.685 | 4.625 | -1.3% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.15 | +50.0% |
| sonny | lookout note p95 at 10x100, ms | 2690.0 | 2812.0 | +4.5% |
| sonny | lookout note p95 at 100x10, ms | 3122.5 | 3066.5 | -1.8% |
| sonny | quiet window CPU, ms/s | 1.165 | 0.975 | -16.3% |
| sonny | quiet window reads, KiB/s | 0.245 | 0.265 | +8.2% |
| sonny | quiet window requests, /s | 0.695 | 0.74 | +6.5% |
| sonny | quiet window RSS, MiB | 24.15 | 24.1 | -0.2% |
| sonny | sky replay CPU per 1k lines, ms | 10.25 | 10.065 | -1.8% |
| sonny | sky replay RSS, MiB | 77.15 | 82.25 | +6.6% |
| lifecycle | CPU, s | 0.395 | 0.395 | +0.0% |
| lifecycle | p95 turn, ms | 596.408 | 775.272 | +30.0% |
| lifecycle | peak RSS, MiB | 25.062 | 25.043 | -0.1% |

Store work per turn is the same on both sides, and the gate warned on
nothing: every row past 15% overlaps the base's runs. Lifecycle's p95
turn is the one wide daemon move, in a bench that runs no command, so no
path this change touches; its CPU is level, and the same row read 698
against 654 ms on the screen above with no lifecycle change, so it is the
runner's spread. The Sonny rows move both ways at the size of earlier
screens, and `/ps` costs nothing while closed.

## A pool that knows no allowance ramps back after a refusal

A provider that sends no rate limit headers left the pacer blind: a 429
closed the pool for its delay, then every parked call went at once, most
were refused again, and each refusal cost the daemon a park, a resume and
their store work. The pool now keeps a window of calls in flight after a
refusal when it knows no allowance: one call, one more for each answered,
halved by a refusal while open, and growing by one a round past the half.
It ends once the window passes 1,024. A 429 that names
`ramp_limit_exceeded` (Anthropic's documented ramp limit) ramps a pool
even when it knows its allowance. A pool that reads headers paces by them,
as before.

`bench.scale_screen` with `bench.streaming_model --tpm 300000
--no-headers`, 2.3 s calls, 45 s windows, 4-CPU Linux cloud box, before
against after:

| Bots | Measure | Before | After |
| ---: | --- | ---: | ---: |
| 64 | turns a second | 5.60 | 5.62 |
| 64 | calls refused (429) | 3,136 | 20 |
| 64 | daemon CPU per turn, ms | 22.4 | 1.5 |
| 64 | store jobs per turn | 280.5 | 8.5 |
| 64 | turn p50 / p95, s | 2.4 / 26.8 | 4.5 / 20.7 |
| 256 | turns a second | 6.26 | 6.29 |
| 256 | calls refused (429) | 18,320 | 51 |
| 256 | daemon CPU per turn, ms | 15.5 | 2.2 |
| 256 | store jobs per turn | 149.1 | 10.8 |
| 256 | turn p50 / p95, s | 19.4 / 47.7 | 27.4 / 37.2 |

The allowance, not the daemon, sets the rate in both. Before, the bots
that won the retry race finished fast and the rest waited (a low p50, a
high p95); now they take turns, so the median rises and the tail falls.
With headers (64 bots, 30 s), both refuse no call and match: 6.5 turns a
second, 2.9 and 3.0 ms of CPU a turn, 15.0 and 14.7 store jobs a turn.

Daemon screen (`bench.perf_gate`'s benches), same box, base main 3b46309
against head, two alternating rounds. The benches' model sends headers, so
this checks the paths every call takes:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.256 | 29.098 | -0.5% |
| admission | burst submit p99, ms | 3.858 | 3.843 | -0.4% |
| completion | release to terminal p99, ms | 10.158 | 10.159 | +0.0% |
| footprint | idle RSS, MiB | 16.221 | 16.281 | +0.4% |
| footprint | per idle bot, KiB | 1.916 | 1.808 | -5.6% |
| footprint | RSS after a turn each, MiB | 32.59 | 30.873 | -5.3% |
| footprint | CPU per turn, ms | 0.806 | 0.787 | -2.3% |
| lifecycle | CPU, s | 0.44 | 0.46 | +4.5% |
| lifecycle | p95 turn, ms | 579.977 | 578.672 | -0.2% |
| lifecycle | peak RSS, MiB | 24.686 | 25.066 | +1.5% |

Store work per turn is the same (7.001 jobs a turn on both), and the gate
warned on no row.

A caller that finds the window full waits in the gate for one of the
ramp's calls to settle, as a call waiting on a refund from calls in flight
does. Parking it instead was measured and lost on both counts, 45 s
windows, same box and settings:

| Bots | How a full window waits | Turns a second | CPU per turn, ms | Store jobs per turn |
| ---: | --- | ---: | ---: | ---: |
| 64 | before (no ramp) | 9.40 | 11.7 | 143.1 |
| 64 | in the gate | 9.33 | 1.7 | 11.0 |
| 64 | parked for its calls' time | 8.73 | 4.0 | 40.9 |
| 64 | parked in a queue, a share apart | 8.68 | 2.2 | 14.4 |
| 256 | before (no ramp) | 7.46 | 11.2 | 105.3 |
| 256 | in the gate | 7.46 | 2.0 | 10.2 |
| 256 | parked for its calls' time | 5.62 | 17.9 | 229.3 |
| 256 | parked in a queue, a share apart | 4.40 | 4.7 | 31.3 |

A parked caller cannot be woken by a settle, so it comes back on a guess:
too soon and it parks again (the store work), too late and the window sits
idle (the lost turns). Waiting in the gate holds the bot's active slot
while it waits, as a refund wait does (#940 follows that up).

## A finished call wakes a turn parked on a full ramp (#940)

A turn that finds its pool's ramp full now parks, holding no task and no
active slot. When one of the ramp's calls settles, or an answer widens the
window, the pool wakes the oldest parked turn, and the window keeps that
place for it for up to 5 s; then the run loop calls the pool back, and a
place its turn never came back for goes to the next parked turn. The
daemon resumes the turn at once; one woken while its park is still
landing resumes as soon as the park lands.
A turn that is never woken comes back after 30 s, and the end of the ramp
wakes every turn still parked on it. A call that is not a turn's own (a
search) cannot park: it takes its place in the same line and waits
outside the gate, so the turns woken ahead of it come back through the
gate for their places. A summary beside a turn's own call gives up on a
full ramp, as on a closed pool, rather than wait behind its own turn.

`bench.scale_screen` with `bench.streaming_model --tpm 300000
--no-headers`, 45 s windows, 4-CPU Linux cloud box, waiting in the gate
(#938) against parked and woken:

| Bots | Measure | In the gate | Parked, woken |
| ---: | --- | ---: | ---: |
| 64 | turns a second | 9.31 | 9.31 |
| 64 | daemon CPU per turn, ms | 1.8 | 2.1 |
| 64 | store jobs per turn | 9.7 | 11.3 |
| 256 | turns a second | 7.46 | 7.04 |
| 256 | daemon CPU per turn, ms | 2.2 | 3.7 |
| 256 | store jobs per turn | 10.1 | 21.4 |
| 256 | turns holding a slot at the end | 256 | 12 |
| 256 | turns parked at the end | 0 | 244 |

Before the ramp, the same 256 bots ran 7.46 turns a second at 11.2 ms of
CPU and 105 store jobs a turn. A woken turn's place sits idle while it
resumes (a store round trip and its context read), which costs the 6% at
256 bots; each park and resume is the added store work.

The matched hot-path screen against main (the Perf workflow's four
benches, base and head alternately, two rounds, same box) shows no store
work added and every change inside run-to-run noise. Store jobs per turn
in `bench.footprint` are 7.001 on both:

| Bench | Measure | Main | Parked, woken | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 33.224 | 30.877 | -7.1% |
| admission | burst submit p99, ms | 4.164 | 3.952 | -5.1% |
| completion | release to terminal p99, ms | 10.771 | 11.56 | +7.3% |
| footprint | idle RSS, MiB | 15.6 | 16.088 | +3.1% |
| footprint | per idle bot, KiB | 1.934 | 1.93 | -0.2% |
| footprint | RSS after a turn each, MiB | 30.855 | 31.262 | +1.3% |
| footprint | CPU per turn, ms | 0.862 | 0.81 | -6.0% |
| lifecycle | CPU, s | 0.475 | 0.485 | +2.1% |
| lifecycle | p95 turn, ms | 576.866 | 578.123 | +0.2% |
| lifecycle | peak RSS, MiB | 24.811 | 25.33 | +2.1% |

## Each turn's tool calls and their time (protocol 73, schema 98)

A turn keeps how many of its calls ran to their end and their time, calls
that ran together once, so `usage` can say where a finished turn's time went.
What each path does now:

- **A call that ends**: one more update of its turn's row by key, reading its
  audit row's start by key, in the commit that already ends the call. No new
  store job.
- **`usage`**: one more grouped statement over the window's finished turns,
  in the same snapshot, on a reader connection.
- **A model call billed**: the update of its turn's row that already adds its
  tokens adds its timings too, for the turn's own rounds.
- **Opening a schema 97 store**: one pass over the audit trail from the first
  timed turn's start (found by a binary search on ids), and one update per
  turn that ran calls.

The Perf workflow's matched screen, main (65c288c) against this change with
the clock on every call's end (6bc7491), on the same runner. Every daemon
measure is within its run-to-run spread; the call-end path is
`completion`'s release to terminal, +0.5%.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.677 | 35.174 | +1.4% |
| admission | burst submit p99, ms | 4.049 | 4.005 | -1.1% |
| completion | release to terminal p99, ms | 10.633 | 10.683 | +0.5% |
| footprint | idle RSS, MiB | 16.162 | 16.445 | +1.8% |
| footprint | per idle bot, KiB | 1.842 | 1.774 | -3.7% |
| footprint | RSS after a turn each, MiB | 34.654 | 32.951 | -4.9% |
| footprint | CPU per turn, ms | 0.898 | 0.893 | -0.6% |
| lifecycle | CPU, s | 0.485 | 0.49 | +1.0% |
| lifecycle | p95 turn, ms | 573.529 | 577.316 | +0.7% |
| lifecycle | peak RSS, MiB | 24.502 | 24.596 | +0.4% |

## Turn-startup metadata in one storage job

Measured 2026-11-13 on macOS arm64, M1 Max, external power, Python 3.12.9
and psutil 7.2.2. Base is main `c5fa7120`; head is that revision plus the
metadata-read change. Both were built locally with the same locked dependencies,
release optimization, `CARGO_PROFILE_RELEASE_DEBUG=1` and
`CARGO_PROFILE_RELEASE_STRIP=none`. Binary SHA-256:

- Base: `771d9634d97c5276c1a9955253fa9b408cfe90fb779fb95bdfdefc846bf7aad6`.
- Head: `36bd01e57f50ee33bc0259bf6e80e67fa26e1fa194902eedab83a3a4c38f8a80`.

Turn startup formerly awaited an `inspect` job, then a `context` job that
looked up and inspected the same bot again. It now reads the bot and its
turn overrides in one `context` job, validates that the turn is still running
on that bot, and reuses that bot snapshot. The turn-metadata statement is
cached. This removes one storage job, one duplicate bot inspection and the
turn-to-bot lookup from each task's startup, including a parked task's restart.
Tool rounds within the same task already reused this metadata.

The history-window read stays after resumed tools have settled, so it sees
their newly appended results. SQLite work still runs on the storage worker
and joins group commit; the runtime thread does no database work. There are
no new per-bot fields, retained history copies, tasks or timers. The schema,
sync policy, transcript writes, terminal writes and publication-after-commit
boundaries are unchanged.

### Required matched screen

The existing four daemon benches ran sequentially in base/head/head/base
order. Each invocation has its usual excluded warmup. Admission and completion
use 32 bots and five measured repeats per invocation; footprint uses 1,000
bots and two; lifecycle uses 32 bots, socket transport, echo mode, all five
registered tool schemas and one. Lifecycle retains its three turns, 4 KiB
new input and 500 ms of scripted response streaming. Thus there are ten
measured admission/completion runs, four footprint runs and two lifecycle
runs per binary. Provider and observer are outside the measured target.

Medians over measured runs:

| Screen | Measure | Main | Candidate |
| --- | --- | ---: | ---: |
| Admission | Store jobs for 32 lone submissions | 128 | 96 |
| Admission | Store jobs for 32 burst submissions | 128 | 96 |
| Admission | Lone-submission phase CPU, ms | 27.654 | 26.148 |
| Admission | Burst reply p99, ms | 2.540 | 2.363 |
| Completion | Release-to-terminal p99, ms | 5.631 | 5.417 |
| Footprint | `inspect` jobs over 1,000 turns | 1,000 | 0 |
| Footprint | CPU per turn, ms | 0.593 | 0.495 |
| Footprint | Idle RSS, MiB | 13.195 | 13.000 |
| Footprint | Per idle bot, KiB | 2.432 | 2.472 |
| Footprint | RSS after turns, MiB | 35.805 | 35.414 |
| Lifecycle | Observed target CPU, s | 0.363 | 0.373 |
| Lifecycle | Turn p95, ms | 624.895 | 608.663 |
| Lifecycle | Sampled peak daemon RSS, MiB | 25.992 | 26.250 |

`bench.perf_gate` passed with no count failures or timing warnings. Every
lifecycle run, warmups included, reached 32 provider requests in flight and
passed history/tool-result validation, kill/reopen, exact resume, replay/item
reads, duplicate submission, historical forks and follower/replay equality,
with no quality warnings.

The footprint CPU median is 16.5% lower, but its ranges overlap:
0.535–0.606 ms/turn on main, 0.487–0.549 on head. Lifecycle CPU ranges also
overlap (0.346–0.381 versus 0.369–0.376 s). Admission has one candidate
reply-tail outlier: its p99 range is 2.179–26.227 ms versus main's
2.017–3.693. These small samples do not establish a general latency win.

### Zero intentional provider delay

A separate matched probe repeats the investigation's Responses/SSE workload:
32 bots, eight turns each, 5 KiB output in twenty frames, zero scripted delay,
and either 4 or 64 KiB of new input per turn. Both builds use fresh stores.
One excluded warmup and five measured runs per build and case alternate order.
Every request's full history and every output byte are validated.

CPU below is target user+system time from ready to the last completed turn,
divided by 256 turns, excluding provider, observer, startup and shutdown.
Latency includes local transport, fixture validation/serialization and observer
delivery. A zero-delay fixture response does not yield, so its peak active
requests is one despite 32 in-flight target turns; this is not a sustained
provider-stream capacity test. Values are medians of per-run measurements,
with their full five-run ranges.

| New input | Measure | Main, median (range) | Candidate, median (range) |
| --- | --- | ---: | ---: |
| 4 KiB | CPU/turn, ms | 1.227 (1.143–1.304) | 1.195 (1.107–1.221) |
| 4 KiB | Turn p50, ms | 33.768 (32.411–38.932) | 33.478 (30.637–34.794) |
| 4 KiB | Turn p99, ms | 44.071 (41.031–55.175) | 46.762 (43.840–52.650) |
| 64 KiB | CPU/turn, ms | 2.032 (1.981–2.049) | 2.046 (1.960–2.085) |
| 64 KiB | Turn p50, ms | 54.577 (52.851–64.215) | 55.778 (52.074–83.034) |
| 64 KiB | Turn p99, ms | 86.425 (83.584–137.165) | 97.600 (85.955–193.723) |

All ranges overlap. The deterministic saving is one storage job per turn:
each baseline run counted 256 `inspect` and 256 `context` jobs; each candidate
counted zero and 256. No broad CPU or latency improvement is established by
this zero-delay screen, and its higher candidate tail samples remain visible.

Validation: 680 Rust tests, strict package-wide Clippy, formatting and 12
process-level regressions passed. The added job-budget regression failed on
main and passed on head, including a restart and historical fork continuation.
The store regression checks default bot settings against per-turn model,
effort, budget and schema overrides, plus wrong-owner and stale-turn rejection.
Existing process tests cover crash recovery, parked waits/rate limits, pause
across restart, compaction/replay/forks and Anthropic thinking preservation.

Captures in the optimization worktree's ignored `.local/bench/`:
`metadata-screen-20261113/` (commands and all four screens),
`metadata-zero-delay-20261113/` (probe results), and the two local scripts
`run_metadata_screen.py` and `run_metadata_zero_delay.py`. Build/test logs and
preserved binaries are in the parent checkout's ignored
`.local/bench/metadata-reads-20261113/`.


## Metadata read rescreen on 0.9.5 main

2026-11-13, same M1 Max/macOS host as the earlier metadata screen, after
rebasing onto main `3c73fcdf86e402e23ccf697c6df44706e9018faf` (0.9.5).
The implementation is `95a7fac3`; this rescreen uses main's pinned Rust
1.100.0 and the same symbolized release profile on both sides. Binaries are
identified by SHA-256:

- Main: `9377db521ef740755f3dfd38fb3f675a4eb5bb484ce74923b5f92373f7299a0e`.
- Metadata: `f46a0b53d8fb99957d281150c036b235a36c32f5254a649d31ec72c8f5e16d6b`.

All 718 Rust tests, strict Clippy, formatting and 12 release-process checks
passed, including the storage-job budget across restart and a historical
fork. The four native screens ran sequentially in main/head then head/main
order: admission/completion at five repeats, footprint at two (1,000 bots),
and lifecycle at one (32 bots, socket echo, five tool schemas), each with
its runner's excluded warmup. `bench.perf_gate` reports no failures or
warnings. The change removes one storage job per task startup; these timings
do not establish a CPU or latency speedup. Store writes, sync settings,
fork/resume semantics, queue fairness and per-bot live state are unchanged.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | burst_submit jobs (count) | 128 | 96 |  |
| admission | lone_submit jobs (count) | 128 | 96 |  |
| admission | lone submit CPU, ms | 29.195 | 32.282 | +10.6% |
| admission | burst submit p99, ms | 2.443 | 2.517 | +3.1% |
| completion | release to terminal p99, ms | 5.269 | 5.424 | +2.9% |
| footprint | inspect (count) | 1000 | 0 |  |
| footprint | idle RSS, MiB | 13.219 | 13.195 | -0.2% |
| footprint | per idle bot, KiB | 2.568 | 2.472 | -3.7% |
| footprint | RSS after a turn each, MiB | 38.195 | 37.359 | -2.2% |
| footprint | CPU per turn, ms | 0.529 | 0.538 | +1.7% |
| lifecycle | CPU, s | 0.404 | 0.421 | +4.1% |
| lifecycle | p95 turn, ms | 614.746 | 607.808 | -1.1% |
| lifecycle | peak RSS, MiB | 26.711 | 26.805 | +0.4% |

The guaranteed gain is the storage work count: 128 to 96 jobs for 32
submissions, and 1,000 to zero turn-start `inspect` jobs in footprint.
The capture is this worktree's ignored `.local/bench/publish-screen-20261113/`.
The parent checkout's `.local/bench/publish-20261113/` keeps binary hashes,
compiler/test/process logs, gate output and the sequential screen runner.
No paid providers or release artifacts were used.

## Per-bot trailer: the time after each message (protocol 75, schema 99)

2026-11-14, a 4-core x86_64 Linux cloud host, release builds of main
`9556455` (base) against the trailer branch. `after_words`, which runs when a
turn takes in its message and for each steer it absorbs, now reads the
message's `sent_ms` in the same cached row read and, for a bot whose
`trailer` names `time`, appends its local time to the line (one
`localtime_r` and one format, stored with the prompt's node, so the cache
keeps it). The line is built in one allocation, as the sender's line alone
was. Binaries by SHA-256:

- Base: `42af1d65ffd82d5e5b1e58f2d2cfa63dffaedb5b07c88a873f3e90360d2bd9a3`.
- Head: `21d004a710a48aa58dba41ad23fc856cb1dc2406660f2828d72e5412f60067ff`
  (first build), `a0643238f5ac01bb9c8400731913050c93b8d940535992ad3ad4bf1f35f7c5aa`
  (one-allocation line, the steering rescreen).
- Time on: the head built with `["sender", "time"]` as the default, so every
  bot of the screens pays for the time:
  `f102808feb28dbd7b9491a1926b1d80a8127244011048f98707a519d85b37079`.

The four native screens, two alternating rounds (admission and completion
at three repeats, footprint at two, lifecycle at one, 32 bots, socket echo,
five tool schemas); completion got six more rounds of five, three of them in
reversed order, since its p99 moves most. `bench.perf_gate` reports no
failures or warnings for either side, and store work per turn is unchanged.

| Bench | Measure | Base | Head | Time on |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.413 | 27.995 | 30.952 |
| admission | burst submit p99, ms | 3.503 | 3.42 | 3.767 |
| completion | release to terminal p99, ms (median of 36 runs) | 10.05 | 10.41 | 10.67 |
| footprint | idle RSS, MiB | 16.281 | 16.506 | 16.4 |
| footprint | per idle bot, KiB | 1.952 | 1.902 | 1.836 |
| footprint | RSS after a turn each, MiB | 35.104 | 31.582 | 31.865 |
| footprint | CPU per turn, ms | 0.778 | 0.748 | 0.81 |
| lifecycle | CPU, s | 0.455 | 0.485 | n/a |
| lifecycle | p95 turn, ms | 576.83 | 582.691 | n/a |
| lifecycle | peak RSS, MiB | 24.564 | 24.977 | n/a |

Completion's p99 ranges overlap on every side (base 7.91–13.10 ms, head
8.31–15.53, time on 8.26–13.87); in the reversed-order rounds base was the
slowest (11.11 ms against 10.53 head and 10.15 time on). The time is
written at turn start, before completion's timer. Lifecycle and
`active_steering` check every request's history against the one they
expect, so a time line fails them by design; they ran on the head, whose
bots name the sender alone, as before.

At the high end, `fleet_screen` with 512 bots, 64 active and 64 parked, two
rounds each:

| Measure | Base | Head | Time on |
| --- | --- | --- | --- |
| creates per second | 1371, 1274 | 1524, 1261 | 1381, 1248 |
| turns per second at the bound | 122.2, 122.0 | 123.8, 123.4 | 121.4, 122.2 |
| burst p95, ms | 510, 510 | 507, 508 | 509, 510 |
| RSS parked, MiB | 25.41, 24.73 | 25.27, 24.44 | 25.41, 25.00 |
| restart ready, s | 0.040, 0.041 | 0.035, 0.036 | 0.036, 0.044 |

`active_steering` (20 rounds of 40 steers per bot, the absorb path), six
invocations at 32 bots, half with base first and half with head first,
pooled (24 runs per side per shape), and two at 8 bots:

| Bots | Output items | Measure | Base | Head | Change | Mann-Whitney z |
| ---: | ---: | --- | ---: | ---: | ---: | ---: |
| 32 | 1 | daemon CPU, s (mean) | 10.65 | 11.04 | +3.7% | 1.44 |
| 32 | 1 | boundary p95, ms | 213.1 | 219.8 | +3.1% | 1.34 |
| 32 | 1 | peak RSS, MiB | 34.53 | 34.34 | -0.6% | -2.04 |
| 32 | 48 | daemon CPU, s (mean) | 13.48 | 13.58 | +0.8% | 0.62 |
| 32 | 48 | boundary p95, ms | 368.0 | 373.6 | +1.5% | 0.31 |
| 8 | 1 | daemon CPU, s (median) | 2.72 | 2.70 | -0.7% | |
| 8 | 48 | daemon CPU, s (median) | 3.40 | 3.51 | +3.2% | |

No CPU or latency difference is significant (|z| < 1.96); request bytes
and the stored histories are identical on both sides. The 32-bot runs
absorb 25,600 steers, so the 0.39 s mean CPU gap would be 15 µs per steer,
against one more column in a row read already made and the same string
built once: the gap is the runner's spread (one shape's runs span
8.8–13.8 s on either side).

On GitHub's runner the Perf workflow's screen of the branch reported no
failures or warnings (admission -1.2% and -2.9%, completion +0.1%,
lifecycle CPU -0.9% and p95 -2.9%, footprint CPU per turn -2.9%).

## A bot that never asks, and made bots held to their maker (#983)

2026-11-14, Linux 6.18 cloud VM, 4 CPUs, Python 3 and the bench venv.
Base is main `9556455`; head is this pull request with the second review
round applied. Both are local release builds with the same locked
dependencies. Binary SHA-256:

- Base: `42af1d65ffd82d5e5b1e58f2d2cfa63dffaedb5b07c88a873f3e90360d2bd9a3`.
- Head: `2c89990d3857991aac6524a289b23c75743e9e01d6bff1e24fd4275466bb97d0`.

On the tool-execution path, each call adds one comparison
(`approval_policy` is `never`), which short-circuits for every bot that
doesn't set it. A bot that sets it gets a refused call as one storage job,
the same job a gate's denial uses. On `create`, the made-bot checks
(`Settings::beyond`, and a name lookup for a create asking for no gate)
read only the creator's row the store already reads. There are no new
per-bot fields beyond the one setting, and no new tasks or timers. The
schema, sync policy and publication-after-commit boundaries are unchanged.

### Required matched screen

The four daemon screens ran in base/head/head/base order, with the Perf
workflow's settings. Admission and completion use five measured repeats,
footprint uses two (1,000 bots), and lifecycle uses one (32 bots, socket
echo, five tool schemas). Each invocation has its usual excluded warmup.
Footprint and lifecycle then ran three more times on each side, in
head/base/base/head/head/base order, because the first two lifecycle runs
on this shared VM were 0.37 to 0.47 s. The table gives the medians over
every measured run.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 25.984 | 25.428 | -2.1% |
| admission | burst submit p99, ms | 3.477 | 3.340 | -3.9% |
| completion | release to terminal p99, ms | 8.473 | 9.281 | +9.5% |
| footprint | idle RSS, MiB | 16.43 | 16.586 | +1.0% |
| footprint | per idle bot, KiB | 2.096 | 2.074 | -1.0% |
| footprint | RSS after a turn each, MiB | 34.096 | 32.846 | -3.7% |
| footprint | CPU per turn, ms | 0.699 | 0.733 | +4.9% |
| lifecycle | CPU, s | 0.42 | 0.42 | +0.0% |
| lifecycle | p95 turn, ms | 575.052 | 575.298 | +0.0% |
| lifecycle | peak RSS, MiB | 24.797 | 25.363 | +2.3% |

`bench.perf_gate` reports no count failures and no warnings: store work
per turn is the same. The timing moves fall inside each other's ranges:

- Footprint CPU per turn: base 0.595 to 0.743 ms, head 0.672 to 0.741 ms.
- Lifecycle CPU: base 0.40 to 0.44 s, head 0.39 to 0.44 s.

### Approval overhead at 1 and 400 bots

`bench.approval_overhead`, on the same binaries before the review round,
in alternating runs. The low end is 1 bot × 200 turns × 3 rounds; the high
end is 400 bots × 8 turns × 5 rounds. Arms are `ungated`, and `held` (one
gated `shell` call per turn, allowed within the hold).

| Scale | Arm | CPU ms/turn, base → head | p50 ms | Store B/turn | Jobs/turn |
| --- | --- | --- | --- | --- | --- |
| 1 | ungated | 4.80 → 4.65 | 7.8 → 8.2 | 4772 → 4772 | 31.52 → 31.52 |
| 1 | held | 5.40 → 5.00 | 9.1 → 8.7 | 5120 → 5120 | 33.52 → 33.52 |
| 400 | ungated | 1.488 → 1.497 | 498 → 504 | 3269 → 3268 | 11.333 → 11.336 |
| 400 | held | 2.141 → 2.197 | 770 → 767 | 3596 → 3594 | 13.266 → 13.267 |

Ranges overlap at 400 held: base 2.11 to 2.25, head 2.14 to 2.29.

## Unreadable folders (deny_read) screen

Screens the change that hides `~/.agent/keys` (and any `--unreadable`
folder) from sandboxed commands and the read tool. Base is main at
`9556455`, head is `a8ddd2a`, both built with the release profile on one
Linux host with 4 CPUs and run alternately, two rounds of base then head:
admission and completion at five repeats, footprint at two, lifecycle at
one (32 bots, socket echo, five tool schemas). Binaries by SHA-256:

- Base: `42af1d65…a9d3`.
- Head: `c18b179a…913e`.

`bench.perf_gate` reports no failures or warnings.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.738 | 36.206 | +4.2% |
| admission | burst submit p99, ms | 4.316 | 4.239 | -1.8% |
| completion | release to terminal p99, ms | 10.334 | 10.031 | -2.9% |
| footprint | idle RSS, MiB | 16.266 | 16.176 | -0.6% |
| footprint | per idle bot, KiB | 1.924 | 1.992 | +3.5% |
| footprint | RSS after a turn each, MiB | 30.648 | 34.66 | +13.1% |
| footprint | CPU per turn, ms | 0.783 | 0.812 | +3.7% |
| lifecycle | CPU, s | 0.54 | 0.53 | -1.9% |
| lifecycle | p95 turn, ms | 582.213 | 581.903 | -0.1% |
| lifecycle | peak RSS, MiB | 24.787 | 24.926 | +0.6% |

The footprint "RSS after a turn" row is noise: two more rounds gave base
32.7, 33.6, 33.3, 39.3 MiB and head 31.6, 39.5, 30.8, 30.1 MiB, so across
all eight runs each side spans about 30 to 39 MiB with medians of 32.1
(base) and 32.7 (head). Footprint and lifecycle run unsandboxed, so they
do not reach the new code. What the change adds is bounded: one
`readlink` of `/proc/self/fd` (or `F_GETPATH` on macOS) per read-tool call,
only for a sandboxed bot with hidden folders, and one `is_dir` stat per
hidden folder inside the `spawn_blocking` that `sandbox::hold` already runs
before each command. Nothing new runs on the runtime thread. No paid
providers were used.

## A key's own lines hidden, and only them (#978)

Block redaction (`--redact-block`, which Sonny always sets to
`PRIVATE KEY`) runs over every tool output, so it is on the hot path for
every Sonny-run daemon. What each path pays now:

- **Text with no block start**: the same one search for `-----BEGIN ` as
  before.
- **A header**: its closing dashes are found by a dash search, and the
  header must end its line (or, as JSON holds a key, end in an escaped
  line end).
- **A secret block's body**: one search for its END within 256 KiB of its
  header, stopping at another block's BEGIN that starts a line. With no
  END, its lines are read one at a time and only a key's own lines are
  hidden.
- **A key that JSON holds**: its line is searched for its END, then the
  text before that END for a line's end, an unescaped quote and another
  block's BEGIN at an escaped line's start. Each search goes on from where
  the last header's stopped, so a line of many headers is read once.
- **Memory**: a stream holds at most 256 KiB of a secret block's body
  while it looks for its END, and at most 64 KiB of an escaped one's.
- **The store**: nothing new.

The redaction path itself, `Credentials::redact` over 64 KiB pieces
(whole) and `Redacting` fed 8 KiB pieces (stream), `PRIVATE KEY` as the
block, release builds, best of 25, three alternating rounds, minimum
over the rounds. 2026-11-14, Linux 6.18 cloud VM, 4 CPUs. Base is main
`a5312f0`; head is `30ea8f6`.

| Text | Path | Base ms | Head ms | Change |
| --- | --- | ---: | ---: | ---: |
| code, 4 MiB, no block | whole | 1.38 | 1.41 | +2% |
| code, 4 MiB, no block | stream | 0.57 | 0.58 | +2% |
| code with a key every 4 KiB, 4 MiB | whole | 1.90 | 1.56 | -18% |
| code with a key every 4 KiB, 4 MiB | stream | 0.80 | 0.81 | +1% |
| rules, tables and certificates, 4 MiB | whole | 4.36 | 4.45 | +2% |
| rules, tables and certificates, 4 MiB | stream | 3.74 | 4.04 | +8% |
| rules and tables, 4 MiB | whole | 3.55 | 3.81 | +7% |
| rules and tables, 4 MiB | stream | 2.86 | 2.91 | +2% |
| certificates only, 3.9 MiB | whole | 5.25 | 5.33 | +2% |
| certificates only, 3.9 MiB | stream | 4.94 | 5.64 | +14% |
| keys JSON holds, one per line, 3 MiB | whole | 6.91 | 3.21 | -54% |
| keys JSON holds, one per line, 3 MiB | stream | 1.99 | 3.02 | +52% |

What moves: a stream of certificates pays about 10 ns more per header
that names no secret block (the header's line end is now checked, and the
escaped form tried), and a stream of keys that JSON holds about 70 ns more
per key, for the searches that tell a key from a pattern (its END, then a
line's end, the string's end or another BEGIN before it). The whole text
of those keys reads in half the time. Code with no block, code with keys
in it, and rules stay within the run-to-run spread (rules whole moved
between -4% and +7% over rounds of the same builds).

### Required matched screen

The four daemon screens never set `--redact-block`, so they don't reach
the changed code; they check that nothing else moved. The Perf workflow
ran them on this pull request's head `9c5c844` (its last change is to a
test only), merged onto main `04d9a55`, against base `a5312f0`, in two
alternating rounds on one runner. Admission and completion use five
measured repeats, footprint two (1,000 bots), lifecycle one (32 bots,
socket echo, five tool schemas).

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 23.222 | 22.763 | -2.0% |
| admission | burst submit p99, ms | 2.281 | 2.327 | +2.0% |
| completion | release to terminal p99, ms | 6.304 | 6.425 | +1.9% |
| footprint | idle RSS, MiB | 16.4 | 16.398 | 0.0% |
| footprint | per idle bot, KiB | 1.976 | 1.808 | -8.5% |
| footprint | RSS after a turn each, MiB | 57.572 | 63.117 | +9.6% |
| footprint | CPU per turn, ms | 0.592 | 0.609 | +2.9% |
| lifecycle | CPU, s | 0.31 | 0.28 | -9.7% |
| lifecycle | p95 turn, ms | 571.835 | 570.227 | -0.3% |
| lifecycle | peak RSS, MiB | 25.182 | 24.883 | -1.2% |

`bench.perf_gate` reports no count failures: store work per turn is the
same. Its one warning is the footprint's RSS after a turn each, the
high-water mark of 1,000 concurrent turns that redact no block: head's
four runs were 46.1 to 68.2 MiB and base's 54.2 to 60.4 MiB, so the
ranges overlap, and head's lowest run is below every base run.

## Agent tools: send_message, list_agents and pause_agents at 5, 700 and 5,000 bots (protocol 76, schema 100)

2026-11-14, a 4-core x86_64 Linux cloud host, release builds of main
`a5312f0` (base) against the agent tools branch with that main merged in.
Binaries by SHA-256:

- Base: `3932ff7dc523b365755e66e6895cf704057209cff10bf6f1f38d4bd6fb962ffc`.
- Head: `bd2ee0ce7e54d6334dd3c4b31c36988f90ac31ae88cb155bce5e342a3dc0b742`.

`bench.agent_tools_scale` drives the daemon over its socket, as an agent's
`agent` command reaches it, with 5, 700 or 5,000 stored bots named `p.*`.
Each call is one turn of a new bot that makes that one call and gets one
more model round for the answer, so no call's history carries another's
answer. Cases go round by round, 21 rounds, two alternating runs per side.
Times are from the submit to the turn's end, with the synthetic model's
answers sent without Nagle's delay (otherwise a call that follows the last
one closely waits about 40 ms on the model's connection, which hid every
difference here). A message case waits for the turn it starts on `p.b1`
to end before the next case.

Medians in ms, two runs each. A command runs in the shell's sandbox, so
it pays for a process:

| Call | 5 bots | 700 bots | 5,000 bots | Answer at 5,000 |
| --- | --- | --- | --- | --- |
| `send_message` (queue) | 11.7, 12.6 | 12.0, 12.1 | 12.2, 12.1 | 40 B |
| `agent run --detach` (shell) | 14.7, 15.4 | 15.8, 16.0 | 16.1, 15.9 | 259 B |
| `list_agents` `p.*`, first 50 | 9.6, 10.7 | 19.0, 18.6 | 20.5, 18.8 | 6,034 B |
| `agent ls --name 'p.*' --limit 50` (shell) | 19.3, 21.1 | 62.2, 70.5 | 73.6, 68.9 | 30,520 B |
| `list_agents`, 256 from the middle | 8.5, 8.6 | 61.5, 63.1 | 67.3, 62.8 | 30,214 B |
| `list_agents`, last page (60) | 9.4, 10.1 | 21.7, 20.4 | 21.2, 21.8 | 7,043 B |
| `list_agents` `*.lead` (1 of 5,000) | 8.2, 8.5 | 8.6, 9.5 | 9.8, 9.2 | 145 B |
| `agent ls --name '*.lead'` (shell) | 14.1, 15.1 | 14.8, 16.3 | 15.9, 15.2 | 677 B |
| `list_agents` running (none) | 8.1, 7.7 | 7.8, 8.4 | 9.1, 7.8 | 29 B |
| `agent ls --active` (shell) | 12.5, 12.2 | 13.1, 13.9 | 13.2, 12.2 | 75 B |
| `list_agents` approvals (none) | 8.0, 8.0 | 7.8, 7.9 | 8.4, 8.0 | 34 B |
| `agent approvals` (shell) | 11.9, 12.3 | 12.8, 13.1 | 12.1, 12.0 | 75 B |
| `pause_agents`, submit to `paused` | 4.4, 4.9 | 5.5, 5.2 | 5.3, 4.7 | |
| `agent pause` (shell), submit to `paused` | 7.4, 8.9 | 9.5, 9.3 | 9.0, 8.4 | |

Resume to the paused turn's end is 6.0 to 7.2 ms for both at every count.

What grows is the answer, not the count of stored bots: a page costs by
its rows, the same at 700 and at 5,000 (the last page, 60 rows, 21 ms at
both), and a filter that matches one bot of 5,000 costs what it does at
5. Most of a large page's time is the next model round reading it: the
tool's row is about 120 bytes against the command's 600 (it keeps only
the fields its description names), so a page of 50 is 6 KB
where `agent ls --limit 50` is 30 KB. Paging all 5,000 at 256 a page is
20 calls of about 30 KB each. Every tool call is faster than the command
it replaces at every count.

The commands themselves did not change. The same command cases, with the
same three tools (`echo,shell,wait`) on both sides, two alternating runs:

| Command | 5 bots, base | 5 bots, head | 5,000 bots, base | 5,000 bots, head |
| --- | --- | --- | --- | --- |
| `agent run --detach` | 18.6, 18.4 | 18.9, 18.2 | 26.1, 24.8 | 23.0, 23.0 |
| `agent ls --limit 50` | 21.3, 22.4 | 23.0, 23.2 | 70.0, 67.5 | 68.4, 69.4 |
| `agent ls '*.lead'` | 17.5, 16.6 | 18.3, 17.8 | 23.5, 25.0 | 25.7, 24.6 |
| `agent ls --active` | 17.9, 17.5 | 17.8, 17.0 | 22.6, 24.7 | 23.9, 22.6 |
| `agent approvals` | 15.8, 15.2 | 16.7, 15.5 | 22.7, 21.7 | 22.2, 20.4 |
| `agent pause`, to `paused` | 13.0, 12.9 | 12.3, 13.0 | 17.6, 17.6 | 17.3, 17.2 |

(These ran with one caller for every call, before the bench gave each call
its own, so they are higher than the table above; base and head ran alike.)

The cost a bot pays for having the tools: the three schemas add 2,798
bytes to each model request's `tools` (3,940 to 6,738 for
`echo,shell,wait` and the three), the same at every count, and cached
with the rest of the prefix where the provider caches. The bots that have `wait` and
`history` get them (schema 100); a bot made with its own tool list does
not.

The PR's first table (54 ms against 58 ms) is replaced by this one: that
bench ran the daemon on stdio only, so the commands failed at once for
want of a socket, and every call waited out the 40 ms above.

## Links followed in a write's path (#1003)

2026-11-14, Linux 6.18 cloud VM, 4 CPUs, Python 3 and the bench venv.
Base is main `f12b4ff`; head is this pull request at `ac5130d`. The later
review rounds read links from the path as given, keep what was read with
a call that parks, and keep one entry per path instead of every link on
the way, which makes judging cheaper; none of it runs on these screens. Both are local release builds (`--bin agent`) with
the same locked dependencies. Binary SHA-256:

- Base: `b43971e30e59a3d8bb8e03df8fa02a6f99c684ccfe20a96f995df6791f2ed965`.
- Head: `7c538a222d2d54064187ea5d7a5f95d209b715f91386e400d94eb1c00af9617c`.

What the change adds is per call, never per bot: for a bot in
`workspace-write` mode, each `write`, `edit` or `apply_patch` call has
the links in its paths read once, in `spawn_blocking`, before the round
judges it (an `lstat` and, for a link, a `readlink` per path part in a
folder the bot can't change, at most 40 links per path). Where each path
leads travels with the call, one entry per path it names, so judging is
one lookup per path and reads no file on the runtime thread. A call that
parks keeps it in the turn's stored `waiting` row; a call that reads
nothing stores nothing. Other modes, other tools and shell calls do
no new work, and nothing grows with the number of agents: no table, task
or timer is added. The protocol and schema are unchanged.

### Required matched screen

The four daemon screens ran in base/head order for two rounds, with the
Perf workflow's settings. Admission and completion use five measured
repeats, footprint uses two (1,000 bots), and lifecycle uses one (32
bots, socket echo, five tool schemas). Each invocation has its usual
excluded warmup. Medians over every measured run:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.519 | 39.187 | -5.6% |
| admission | burst submit p99, ms | 4.397 | 5.187 | +18.0% |
| completion | release to terminal p99, ms | 12.096 | 11.178 | -7.6% |
| footprint | idle RSS, MiB | 16.379 | 16.346 | -0.2% |
| footprint | per idle bot, KiB | 1.972 | 1.9 | -3.7% |
| footprint | RSS after a turn each, MiB | 34.689 | 36.908 | +6.4% |
| footprint | CPU per turn, ms | 0.927 | 1.059 | +14.2% |
| lifecycle | CPU, s | 0.625 | 0.65 | +4.0% |
| lifecycle | p95 turn, ms | 585.281 | 585.215 | -0.0% |
| lifecycle | peak RSS, MiB | 25.191 | 25.297 | +0.4% |

`bench.perf_gate` reports no count failures and no warnings: store work
per turn is the same on both sides. The two larger timing moves fall
inside each other's ranges, on screens that never reach the new code
(admission and footprint call no tools):

- Admission burst p99: base 4.23 to 7.47 ms, head 4.04 to 7.01 ms.
- Footprint CPU per turn: base 0.907 to 1.049 ms, head 0.999 to 1.065 ms.

## Reasoning a provider refuses, withheld for Responses bots

2026-11-14, Linux 6.18 cloud VM, 4 CPUs, Python 3 and the bench venv.
Base is main `f12b4ff`; head is this change on it. Both are local release
builds (`--bin agent`) with the same locked dependencies. Binary SHA-256:

- Base: `b43971e30e59a3d8bb8e03df8fa02a6f99c684ccfe20a96f995df6791f2ed965`.
- Head: `a064e8c6c033becd437e6b5c0cac88601530c19dda69647ce6624f65c7b374f6`.

A Responses bot whose reasoning no provider has refused does no new work
on a model call: no fingerprint is hashed, nothing is written, and no
reasoning item is read apart from the window. Only after a 400 on
replayed reasoning does a bot resend once without it, and from then on
it reads which of its items are reasoning, so it can leave them out. That
is per bot and per call, and nothing grows with the number of agents. The
protocol and schema are unchanged.

### Required matched screen

The four daemon screens ran in base/head order for two rounds, with the
Perf workflow's settings. Admission and completion use five measured
repeats, footprint uses two (1,000 bots), and lifecycle uses one (32
bots, socket echo, five tool schemas). Medians over every measured run:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.519 | 42.832 | +3.2% |
| admission | burst submit p99, ms | 4.397 | 5.376 | +22.3% |
| completion | release to terminal p99, ms | 12.096 | 12.58 | +4.0% |
| footprint | idle RSS, MiB | 16.379 | 16.334 | -0.3% |
| footprint | per idle bot, KiB | 1.972 | 2.112 | +7.1% |
| footprint | RSS after a turn each, MiB | 34.689 | 37.52 | +8.2% |
| footprint | CPU per turn, ms | 0.927 | 0.925 | -0.2% |
| lifecycle | CPU, s | 0.625 | 0.635 | +1.6% |
| lifecycle | p95 turn, ms | 585.281 | 599.275 | +2.4% |
| lifecycle | peak RSS, MiB | 25.191 | 25.688 | +2.0% |

`bench.perf_gate` reports no count failures and no warnings: store work
per turn is the same. The larger moves fall inside each other's ranges,
on screens that make no Responses model call (admission and footprint):

- Admission burst p99: base 4.23 to 7.47 ms, head 4.41 to 8.1 ms.
- Footprint per idle bot: base 1.852 to 2.064 KiB, head 1.932 to 2.248 KiB.
- Footprint RSS after a turn: base 33.0 to 41.9 MiB, head 32.2 to 43.5 MiB.

### Responses turns at 8 and 5,000 agents

At the low end, `bench.scale_screen --bots 8 --jitter 0.5 --seconds 20`,
with a streaming Responses model and back-to-back turns so the windows
grow, in alternating runs:

| Run | Turns | Daemon CPU ms/turn | Store jobs/turn | p50 ms | p95 ms | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| base 1 | 66 | 6.15 | 10.95 | 2449 | 3320 | 21.9 |
| base 2 | 72 | 5.76 | 11.03 | 2100 | 3322 | 21.8 |
| head 1 | 73 | 6.00 | 11.03 | 2354 | 3252 | 21.9 |
| head 2 | 67 | 6.16 | 10.96 | 2471 | 3342 | 21.9 |
| head 3 | 67 | 6.16 | 11.01 | 2423 | 3322 | 21.8 |

At 5,000 stored agents, `bench.fleet_screen --bots 5000 --max-active 64
--parked 1000 --delay-ms 100 --no-restart`:

| Run | Create/s | Turns/s | p50 ms | p95 ms | Max ms | Peak RSS MiB | Park s | Drain s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| base 1 | 757 | 473.3 | 109 | 113 | 122 | 26.35 | 1.96 | 1.58 |
| base 2 | 746 | 427.1 | 110 | 114 | 163 | 25.73 | 2.41 | 1.80 |
| head 1 | 776 | 478.7 | 109 | 113 | 125 | 26.10 | 1.95 | 1.57 |
| head 2 | 715 | 465.1 | 109 | 113 | 159 | 26.09 | 2.22 | 1.57 |

Store jobs per turn are the same on both sides at both scales, and the
timing moves fall within run-to-run spread.

## Background commands pruned from the agent holding the most (#1035)

Once the daemon's background commands are past its process bound, a new
one kills the least recently used command of the agent holding the most,
sparing its 8 most recent (the bound's number under a bound of 8), where
before each agent had a share the size of the whole bound. The check runs
as a background command starts or a steer lifts one: it counts the owned
commands in place, with no allocation, and groups them by agent only once
they are past the bound. That is at most the bound's number of entries,
64 by default, under the registry's lock.

### Required matched screen

The Perf workflow's screen of da440ac7 against its base 752e045b, in
base/head order for two rounds, with the workflow's settings. Admission and
completion use five measured repeats, footprint uses two (1,000 bots), and
lifecycle uses one (32 bots, socket echo, five tool schemas). Medians over
every measured run:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 33.576 | 33.544 | -0.1% |
| admission | burst submit p99, ms | 3.858 | 3.974 | +3.0% |
| completion | release to terminal p99, ms | 10.151 | 10.5 | +3.4% |
| footprint | idle RSS, MiB | 15.605 | 16.371 | +4.9% |
| footprint | per idle bot, KiB | 2.018 | 1.936 | -4.1% |
| footprint | RSS after a turn each, MiB | 38.006 | 43.227 | +13.7% |
| footprint | CPU per turn, ms | 0.871 | 0.881 | +1.2% |
| lifecycle | CPU, s | 0.475 | 0.48 | +1.1% |
| lifecycle | p95 turn, ms | 624.081 | 574.195 | -8.0% |
| lifecycle | peak RSS, MiB | 25.154 | 25.041 | -0.5% |

`bench.perf_gate` reports no count failures and no warnings: store work per
turn is the same. None of these workloads starts a background command, so
none runs the changed check; the moves are the runner's. The footprint's
RSS after a turn is the allocator's high-water mark from 1,000 turns of
model and history work, which this change does not touch, and stays under
the gate's 15%.

## A sandbox's placeholders go once it is gone (#1046)

2026-11-15, Linux 6.18 cloud VM, 4 CPUs, Python 3 and the bench venv.
Base is main `e021f96`; head is this pull request at `8303a77`. Both are
local release builds (`--bin agent`) with the same locked dependencies.
Binary SHA-256:

- Base: `4920211ccc6d574a5f1872d4da2b953ae32697593b40e217a24130a60531c8cd`.
- Head: `7dc20f04e8fb308059b00a525dfcfc03572d318ffda5e13d64cc32bdb80c27d2`.

What the change adds is per sandboxed command, never per bot: one pipe,
made as the command is, and passed to bubblewrap as `--sync-fd`. The
command's hold, whose cleanup already runs on a thread of its own after
the result, reads the pipe to its end before letting go. A hold over
many sandboxes, as a patch's over its writes, closes each pipe that has
already ended when the next is added, so it keeps only those still
running. A holder letting go now makes one more `fcntl`, letting its own
read lock go first. Unsandboxed commands, other tools and idle bots do no
new work. No table, task or timer is added, and the protocol and schema
are unchanged.

### Required matched screen

The four daemon screens ran in base/head order for two rounds, with the
Perf workflow's settings. Admission and completion use five measured
repeats, footprint uses two (1,000 bots), and lifecycle uses one (32
bots, socket echo, five tool schemas). Each invocation has its usual
excluded warmup. Medians over every measured run:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.01 | 36.828 | +8.3% |
| admission | burst submit p99, ms | 4.259 | 4.644 | +9.0% |
| completion | release to terminal p99, ms | 11.534 | 12.444 | +7.9% |
| footprint | idle RSS, MiB | 16.596 | 16.512 | -0.5% |
| footprint | per idle bot, KiB | 1.796 | 1.992 | +10.9% |
| footprint | RSS after a turn each, MiB | 33.031 | 34.385 | +4.1% |
| footprint | CPU per turn, ms | 0.836 | 0.941 | +12.7% |
| lifecycle | CPU, s | 0.6 | 0.585 | -2.5% |
| lifecycle | p95 turn, ms | 584.983 | 580.607 | -0.7% |
| lifecycle | peak RSS, MiB | 25.234 | 24.576 | -2.6% |

`bench.perf_gate` reports no count failures and no warnings: store work
per turn is the same on both sides. None of these screens runs a
sandboxed command, so none reaches the new code, and every move falls
inside the other side's range:

- Lone submit CPU: base 29.4 to 37.5 ms, head 32.6 to 41.8 ms.
- Burst submit p99: base 3.65 to 5.23 ms, head 4.17 to 5.98 ms.
- Release to terminal p99: base 9.89 to 12.67 ms, head 10.03 to 13.82 ms.
- Per idle bot: base 1.57 to 1.90 KiB, head 1.88 to 2.03 KiB.
- CPU per turn: base 0.80 to 0.98 ms, head 0.91 to 1.02 ms.

### The sandboxed command itself

300 alternating runs of bubblewrap with the daemon's namespaces around
`true`, plain and with `--sync-fd`, timed from the start to the
command's end and to the pipe's end. Medians:

| Measure | Plain | With `--sync-fd` |
| --- | ---: | ---: |
| command's end, ms | 4.54 | 4.49 |
| sandbox gone, the pipe at its end, ms | | 4.56 |

The hold's cleanup waits 68 µs past the command's end at the median and
276 µs at p99, on its own thread, after the result has gone out. No
result waits on it.

## Declared tool lists stored once, by digest, at 6, 424, 2,000 and 5,000 bots (protocol 77, schema 101)

2026-11-15, a 4-core x86_64 Linux cloud host, release builds of main
`df69529` (base) and the branch that stores each list of declared tools
once. Binaries by SHA-256:

- Base: `02e1b1d4012db631bf69aa0f4f52aa4e1b19d2eafe1b066988bfca593dbcd2f0`.
- Head: `39b0a4878fc242bbe77dce234d1560340ce61946fa57550402934e8408141c3e`.

`bench.tool_lists` speaks the socket protocol alone, with no Sonny in the
path. Each bot is made with a list of 20 tools, 32,210 bytes as sent, the
size of Sonny's lead's. The client then configures every bot to the list
it already holds, as a host does at each start, first by sending the list
and then (head only) by sending its digest; then it inspects every bot
and pages the `bots` listing. Times are per bot, from the request sent to
its answer read, two alternating runs per side.

| Per bot, ms | 6 base | 6 head | 424 base | 424 head | 2,000 base | 2,000 head | 5,000 base | 5,000 head |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `configure`, same list sent | 1.11, 0.92 | 0.85, 0.78 | 0.99, 0.79 | 0.47, 0.62 | 1.05, 0.94 | 0.63, 0.51 | 1.10, 0.94 | 0.60, 0.65 |
| `configure`, its digest sent | | 0.52, 0.53 | | 0.22, 0.24 | | 0.40, 0.39 | | 0.28, 0.34 |
| `configure`, instructions only | 0.99, 0.38 | 0.61, 0.30 | 0.41, 0.26 | 0.22, 0.23 | 0.31, 0.28 | 0.30, 0.31 | 0.32, 0.27 | 0.22, 0.25 |
| `inspect` (33.8 KB answer) | 1.05, 0.67 | 0.93, 1.03 | 0.85, 0.73 | 0.83, 0.80 | 0.96, 0.80 | 0.87, 0.86 | 0.93, 0.93 | 0.83, 0.72 |

Configuring 5,000 unchanged bots by digest takes 1.42 and 1.68 s, a
116-byte request each; with the list it took 5.5 and 4.7 s on main. Neither
side writes anything for an unchanged list: `set_declared` already wrote
only a list that differs, so the store growth an earlier Sonny-host run
showed came from its first start replacing a one-tool list, not from
repeated starts. What a bot's row keeps for its tools goes from 32,191
bytes to 64 (the digest), and the store keeps the list once
(`tool_lists`: one row of 32,191 bytes for all 5,000), so at 5,000 bots
the rows hold 0.3 MB of digests instead of 161 MB of copies. Daemon RSS
after the run is the same on both sides (23.3 to 24.0 MiB at 5,000).
`inspect` still answers the whole list, so it costs what it did; a client
that needs only to know a bot's tools are current reads `declared_digest`
from the `bots` listing (119 and 101 ms for all 5,000 at 256 a page).

In the daemon, a turn's tool encoding is now keyed by the list's digest
rather than by serializing the list at each turn's start or resumption,
and every bot, turn and fork that holds a list shares one parsed copy.

### Required matched screen

The Perf workflow's screen of this change against its base `df69529`
(GitHub Actions `ubuntu-24.04`, two alternating rounds each, 2026-11-15,
run 43741741543). Store work per turn is the same on both sides, so the
gate passes; no CPU, latency or memory measure moved past the 15% the gate
warns at, except Sonny's lookout CPU at 10 sources × 1 delta (31.25 to
37.5 ms per 1,000 deltas), a measure this change does not touch and which
moved the other way at 10 × 10.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.95 | 35.12 | +0.5% |
| admission | burst submit p99, ms | 4.309 | 4.436 | +2.9% |
| completion | release to terminal p99, ms | 11.68 | 11.75 | +0.6% |
| footprint | idle RSS, MiB | 16.36 | 16.56 | +1.2% |
| footprint | per idle bot, KiB | 1.954 | 2.002 | +2.5% |
| footprint | RSS after a turn each, MiB | 39.37 | 41.16 | +4.6% |
| footprint | CPU per turn, ms | 0.99 | 1.007 | +1.7% |
| lifecycle | CPU, s | 0.545 | 0.545 | +0.0% |
| lifecycle | p95 turn, ms | 579.7 | 579.3 | -0.1% |
| lifecycle | peak RSS, MiB | 25.06 | 24.78 | -1.1% |

## Daemon steps at 1,000 and 10,000 bots (protocol 78, schema 102)

`bench.steps_fleet` (new) speaks the socket protocol alone, with no Sonny
in the path. Each fleet bot's model calls a declared script tool (`exec`,
`steps: true`); once every call waits, the bench asks five `echo` steps
of each call with `run_step`, one after another per call and every call's
at once, then answers the calls. Beside the fleet, 32 other bots run plain
turns, five rounds of 32, first on the idle daemon and then while the
fleet steps. One step on its own (200 in a row on one call) is timed
before the fleet starts. Release build, synthetic model, 4-core Linux
container, store at `synchronous=FULL`, 2026-11-15.

| | 1,000 bots | 10,000 bots |
| --- | ---: | ---: |
| Steps finished / asked | 5,000 / 5,000 | 50,000 / 50,000 |
| Steps refused | 0 | 0 |
| Store jobs a step | 2.0 | 2.0 |
| Steps a second | 4,822 | 6,185 |
| One step alone, p50 / p99 | 1.10 / 3.10 ms | 0.93 / 2.39 ms |
| Every call stepping at once: step p50 / p99 | 189 / 271 ms | 1,510 / 1,707 ms |
| Other bots' turn p99, idle / while the fleet steps | 69 / 128 ms | 68 / 170 ms |
| Peak bytes the steps held | 282 KB | 2.82 MB (282 bytes a step) |
| Daemon RSS at the end (fleet's turns parked on their calls) | 84 MB | 268 MB |
| Processor share while stepping: runtime thread / store thread | 0.40 / 0.68 | 0.36 / 0.69 |

Against the design's slice 2 gates:

- **Met:** one step alone at most 1 ms p50 (0.93 ms at 10,000; 1.1 ms in
  the 1,000 run's sample, as noisy as the direct `echo` call it is gated
  against); at most two store jobs a step (2.0); a step held for its
  request and under 1 KiB more (282 bytes); every step of the fleet
  finishes, none refused or expired.
- **Missed: step p99 wait under 1 s** with all 10,000 calls stepping at
  once (1.71 s). Each step waits behind one step of every other call, so
  its wait is about the fleet's size over the daemon's step rate: 10,000
  over 6,185 a second.
- **Missed: other bots' turn p99 within 15%** of idle while that fleet
  steps (170 ms against 68 ms; 128 against 69 at 1,000).

The bound is the store's commit rate. A step is two durable store jobs;
the store thread is busy about 70% of the time, and its commits (one
`fsync` each, at most 32 jobs a commit) take 0.88 ms each, as long as the
jobs in them take to run (about 35 µs to decide a step and 30 µs to end
one). The runtime thread is at 36 to 40%.

What was tried, at 2,000 bots (10,000 steps):

| Change | Steps a second | Step p99 | Other bots' p99 (idle 68 to 90 ms) |
| --- | ---: | ---: | ---: |
| No bound on steps' store jobs | 5,267 | 517 ms | 417 ms |
| At most 64 steps' store jobs at once (kept) | 6,695 | 403 ms | 118 ms |
| At most 16 | 6,171 | 448 ms | 121 ms |
| 64, with commits of up to 128 jobs (not kept) | 7,921 | 340 ms | 133 ms |

Without a bound, 2,000 waiting steps filled the store's queue and every
other bot's store job waited behind them; the window of 64 keeps the
steps' jobs to a few commits' worth, which more than halved the other
bots' tail and raised the step rate. Commits of up to 128 jobs raise the
step rate a further 18%, but they change every store job's latency and
belong in a change of their own with the store's screens.

### Remeasured after review: a second process, measured memory, and a derived gate

Reviews of the run above asked for three fixes to the bench and one to the
gate, and this section reports them. The tables above stay as they were
measured.

- **Other bots run in their own process.** The 32 other bots now run from a
  forked process with their own socket, so the fleet client's work no
  longer lands in their times. Their idle p99 reads higher than before (75
  to 112 ms against 68), because it now includes that process's own
  scheduling on the same 4 cores.
- **Memory a waiting step holds is measured, not added up.** With every
  call waiting, one `sleep 3` shell step holds the only process slot
  (`--max-processes 1`) and up to 2,000 other calls each line a `true`
  shell step behind it. The daemon's RSS is read before and after, both
  after a second's settle and before any other step has run. The 282
  bytes reported above was the coordinator's own count of the request's
  bytes, not memory.
- **The fleet's steps are `echo`.** They measure the coordinator, its
  lines and the store: what a step costs the daemon apart from the work
  the tool does. A `shell` step's process is bounded by the process slots
  as a turn's command is, and the footprint phase above is the only place
  this bench runs one.

Two rounds of each arm, release build, the same 4-core container,
2026-11-15. The `32` arm is this change; `128` is the same build with
commits of up to 128 store jobs (`GROUP_JOBS`), which is not part of this
change.

| Bots | Arm | Steps a second | Step p50 / p99 | Bots ÷ rate | p99 ÷ (bots ÷ rate) | Other bots' p99, idle / while stepping |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 6 | 32 | 605 / 913 | 4 / 15, 3 / 13 ms | 10 / 7 ms | n/a | 77 / 77, 75 / 73 ms |
| 6 | 128 | 657 / 581 | 4 / 20, 3 / 19 ms | 9 / 10 ms | n/a | 72 / 83, 76 / 82 ms |
| 400 | 32 | 3,829 / 4,313 | 107 / 133, 77 / 116 ms | 104 / 93 ms | 1.28 / 1.24 | 90 / 125, 88 / 119 ms |
| 400 | 128 | 8,061 / 7,369 | 44 / 65, 48 / 68 ms | 50 / 54 ms | 1.30 / 1.25 | 79 / 97, 84 / 91 ms |
| 2,000 | 32 | 4,694 / 5,466 | 365 / 643, 337 / 502 ms | 426 / 366 ms | 1.51 / 1.37 | 89 / 147, 84 / 124 ms |
| 2,000 | 128 | 7,469 / 6,688 | 231 / 388, 257 / 426 ms | 268 / 299 ms | 1.45 / 1.42 | 98 / 125, 104 / 123 ms |
| 10,000 | 32 | 6,098 / 6,148 | 1,558 / 1,852, 1,560 / 1,841 ms | 1,640 / 1,627 ms | 1.13 / 1.13 | 94 / 143, 104 / 129 ms |
| 10,000 | 128 | 8,002 / 7,705 | 1,166 / 1,325, 1,253 / 1,403 ms | 1,250 / 1,298 ms | 1.06 / 1.08 | 112 / 137, 84 / 120 ms |

One step alone stayed at 0.86 to 1.43 ms p50 and 1.8 to 6.1 ms p99 in
every run of both arms (200 steps a run; the 1.43 and 6.1 ms are single
runs, each with a sub-millisecond run of the same arm beside it). Every
run finished every step, none refused, at 2.0 store jobs a step.

| Steps in line | Measured RSS a step | The coordinator's count |
| ---: | ---: | ---: |
| 399 (400 bots) | 1,735 to 1,950 bytes | 289 bytes |
| 1,999 (2,000 bots) | 2,848 to 2,998 bytes | 289 bytes |
| 2,000 (10,000 bots) | 950 to 1,128 bytes | 289 bytes |

At 10,000 bots the allocator reuses memory the fleet's calls freed on
the way to waiting, so the lower figure is the one the allocator can
hide; the 2,000-bot runs, read on a daemon that had freed less, are the
honest bound. A step in line costs about 3 KB, not 289 bytes: the parsed
request (a JSON tree, not its text), its key, its flight and its place in
the line. **The design's gate of the request and under 1 KiB more is
missed.** Holding the request's text and parsing it when the step starts
is the follow-up that would meet it.

**What the step p99 is.** A fleet whose every call steps at once waits in
one FIFO line, so a step waits about one pass of that line: the fleet's
size over the daemon's step rate. The p99 sits within 1.06 to 1.51 times
that pass in every run, highest at 2,000 bots, where the line's first
pass is still filling. The 1 s gate was a number written before any run;
it is met at 10,000 bots only by a step rate of 10,000 a second. What
replaces it, agreed with George the same day:

- **Fairness:** step p99 at most 1.6 times the fleet's size over its step
  rate, at 400, 2,000 and 10,000 bots. No step starves behind a line it
  did not join.
- **Rate:** steps a second at 10,000 bots no lower than main's on the same
  machine (6,098 to 6,148 here).

**Other bots beside the fleet.** Timed from their own process, the other
bots' p99 rises 24 to 65% with the `32` arm and 8 to 43% with `128`,
against the gate's 15%. Neither the bench client nor its interpreter is
in those times now. The daemon's runtime thread is 32 to 52% busy and its
store thread 63 to 69%; the other bots' turns are store jobs too, and
they wait behind the fleet's commits. Commits of up to 128 jobs raise the
step rate by a quarter at 10,000 bots and up to twice at 400, and leave
the other bots' tail no worse, but they
change every store job's latency and are their own change, screened on
their own.

**The rerouted planner, screened.** Every call, alone or together, now
goes through `Bot::plan`, the same planner a step uses. The Perf
workflow's screen finished on the change's earlier head, with that
planner in place and the same in this slice-2-only head; it passed every
gate:

| Bench | Measure | main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 23.52 | 23.84 | +1.4% |
| admission | burst submit p99, ms | 2.622 | 2.703 | +3.1% |
| completion | release to terminal p99, ms | 6.635 | 6.62 | -0.2% |
| footprint | idle RSS, MiB | 16.49 | 16.84 | +2.2% |
| footprint | per idle bot, KiB | 1.888 | 1.76 | -6.8% |
| footprint | RSS after a turn each, MiB | 55.90 | 56.56 | +1.2% |
| footprint | CPU per turn, ms | 0.671 | 0.672 | +0.2% |
| lifecycle | CPU, s | 0.315 | 0.33 | +4.8% |
| lifecycle | p95 turn, ms | 573.6 | 572.5 | -0.2% |
| lifecycle | peak RSS, MiB | 24.81 | 25.27 | +1.8% |

## Code mode against 0.9.5 and main, at 400, 2,000 and 10,000 bots

George's bar for code mode, 2026-11-15: it must beat the released 0.9.5
on memory, processor time and latency, and every later change is
measured against it the same way. `bench.code_mode_vs_direct` (new) runs
the same fleet work two ways, through the socket alone. Every fleet bot's
turn runs five `echo` tools:

- **Direct** (`MODE=direct`): the model calls `echo` once a round, five
  rounds, then answers: six model requests a turn. Any release since 0.9.5
  runs it.
- **Code mode** (`MODE=steps`): the model calls one script tool, the bench
  runs the five `echo` calls as daemon steps with `run_step`, answers the
  call, and the model answers: two model requests a turn.

Every fleet turn is submitted at once. 32 other bots run plain turns from
a process of their own, first on the idle daemon and then while the
fleet runs. Reported: each fleet turn's time from submit to its end; the
daemon's processor time a turn, every thread, with what the other bots'
turns cost taken off (measured on the idle daemon); its peak resident
memory while the fleet runs, read every 20 ms; and the other bots' p99.
Release builds of v0.9.5 (3c73fcd), main before code mode (21b9740) and
code mode (main with slices 2 and 3); 4-core Linux container; synthetic
model; 2026-11-15 and 16. Each cell is the range over the runs named.

| 400 bots | 0.9.5, direct (4 runs) | main, direct (3) | Code mode (3) |
| --- | ---: | ---: | ---: |
| Turn p50 | 2.47 to 2.83 s | 2.68 to 2.75 s | **1.39 to 1.54 s** |
| Turn p99 | 2.8 to 42 s | 4.9 to 40 s | **1.83 to 2.02 s** |
| Daemon processor time a turn | 5.5 to 7.9 ms | 7.5 to 8.0 ms | **4.05 to 4.18 ms** |
| Peak memory | 61 to 63 MB | 58 to 61 MB | **51 to 52 MB** |
| Other bots' p99, idle about 72 to 93 ms, while the fleet runs | 0.77 to 39.7 s | 0.72 to 1.43 s | **0.35 to 0.62 s** |

| 2,000 bots | 0.9.5, direct (4) | main, direct (3) | Code mode (3) |
| --- | ---: | ---: | ---: |
| Turn p50 | 13.0 to 14.8 s | 12.3 to 14.1 s | **6.7 to 7.3 s** |
| Turn p99 | 24 to 42 s | 17.7 to 32.4 s | **8.9 to 9.7 s** |
| Daemon processor time a turn | 8.2 to 9.0 ms | 7.2 to 8.9 ms | **4.27 to 4.53 ms** |
| Peak memory | 186 to 191 MB | 190 to 212 MB | **121 to 130 MB** |
| Other bots' p99 while the fleet runs | 5.0 to 14.7 s | 4.1 to 6.4 s | **0.70 to 1.60 s** |

| 10,000 bots | 0.9.5, direct (3) | main, direct (4) | Code mode (1) |
| --- | ---: | ---: | ---: |
| Turn p50 | 74 to 103 s | 73 to 106 s | **34 s** |
| Turn p99 | 91 to 123 s | 104 to 130 s | **50 s** |
| Daemon processor time a turn | 9.0 to 10.4 ms | 8.9 to 9.9 ms | **4.8 ms** |
| Peak memory | 599 to 701 MB | 612 to 776 MB | **337 MB** |
| Other bots' p99 while the fleet runs | 28 to 32 s | 15 to 48 s | **7.3 s** |

**Where code mode stands: ahead of 0.9.5 on every row at every size.**
Most of the time it saves is model rounds: two requests a turn instead of
six. The processor time and memory it saves are the daemon's own: a step
is two store jobs and no model round, and a turn waiting on its script
holds less than one carrying five rounds of calls.

**Main against 0.9.5 on direct calls: no regression found.** Processor
time a turn and peak memory overlap at every size. A first single run at
10,000 bots read main's whole fleet as about 30% slower; repeats put
both between 96 and 135 s, in either order. While the fleet runs, the
daemon's runtime thread is about 35% busy and its store thread about
45%, in one run of each: the synthetic model, not the daemon, sets the fleet's pace.

Caveats:

- **The synthetic model shares the 4 cores** and is one Python process.
  At 2,000 and 10,000 bots it is the bottleneck for direct calls, which
  make three times its requests; the turn times include its queue.
- **p99s of direct calls are noisy:** a run can stall on the synthetic
  model's queue, which reads as a p99 of about 40 s at 400 bots on either
  build. Ranges are given, not single numbers.
- **The daemon's processor time is the steadier comparison:** it does not
  count the model's time, and it moved under 10% run to run.
- Code mode's 10,000-bot column is one run.

    AGENT_TEST_RUNTIME=1 MODE=direct AGENTS=400,2000,10000 BINARY=PATH \
        python3 -m bench.code_mode_vs_direct
    AGENT_TEST_RUNTIME=1 MODE=steps AGENTS=400,2000,10000 \
        python3 -m bench.code_mode_vs_direct

### Follow-up: stop handling in one place (2026-11-16)

The store tells every answered call's end as the group that ended it
commits, and the run loop looks at those ends before each step it lets
start. Measured with `MODE=steps` against slice 3 (db09fa4), both built in
the same folder, two alternating rounds each (a build from another folder
read 1.4 MB more idle memory on either code, so the comparison keeps one
folder):

| Code mode | Slice 3, 400 bots | This change, 400 | Slice 3, 2,000 | This change, 2,000 |
| --- | ---: | ---: | ---: | ---: |
| Turn p50 | 1.42 to 1.47 s | 1.48 to 1.50 s | 6.8 to 8.3 s | 7.0 to 7.1 s |
| Daemon processor time a turn | 4.10 to 4.13 ms | 4.00 to 4.20 ms | 4.36 to 5.36 ms | 4.40 to 4.51 ms |
| Idle / peak memory | 26.0 to 26.2 / 53.6 to 54.5 MB | 26.3 / 54.3 to 54.8 MB | 31.9 to 32.0 / 124 to 132 MB | 31.7 to 31.8 / 126 to 133 MB |
| Other bots' p99 while the fleet runs | 0.44 to 0.57 s | 0.42 to 0.58 s | 1.60 to 1.69 s | 0.69 to 0.70 s |

No row moved past the runs' spread: still ahead of 0.9.5 on every row.
A turn whose calls took daemon steps no longer costs a store read at its
end (the lifted calls were read to spare them; the store now knows).

The daemon screens for ordinary work, bots that never ask for a step
included, from the pull request's perf screen (`bench.perf_gate`, main as
base and this change as head on the same runner, two alternating rounds):

| Bench | Measure | Main | This change |
| --- | --- | ---: | ---: |
| admission | lone submit processor time | 28.1 ms | 28.0 ms |
| admission | burst submit p99 | 3.37 ms | 3.01 ms |
| completion | release to terminal p99 | 8.52 ms | 8.40 ms |
| footprint | idle memory | 16.7 MiB | 17.0 MiB |
| footprint | each idle bot | 2.02 KiB | 1.90 KiB |
| footprint | memory after a turn each | 33.6 MiB | 32.5 MiB |
| footprint | processor time a turn | 0.70 ms | 0.69 ms |
| lifecycle | processor time | 0.385 s | 0.390 s |
| lifecycle | p95 turn | 783 ms | 700 ms |
| lifecycle | peak memory | 25.9 MiB | 26.0 MiB |

Every row is within 2% or better but idle memory (+0.3 MiB, under the
screen's spread between runs).

## A running command's newest output, kept for its page (protocol 80)

Every command and terminal now also feeds what it writes, as its
streaming redactor lets it through, into a ring of its newest 16 KiB, which
`process_output` reads. A foreground command feeds one too, so one a steer
moves to the background has its output; the ring goes when the command
ends. It is filled on the reader that already copies the output into the
command's result, so it adds a redaction pass, a lock and a copy per read,
whether or not a page is open; only the read itself waits for a page.

The Perf workflow's screen of this change against main (Linux runner, 16
Nov 2026), within every gate:

| Bench | Measure | main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.402 | 34.406 | +0.0% |
| admission | burst submit p99, ms | 4.278 | 4.343 | +1.5% |
| completion | release to terminal p99, ms | 11.513 | 11.066 | -3.9% |
| footprint | idle RSS, MiB | 16.58 | 16.773 | +1.2% |
| footprint | per idle bot, KiB | 2.096 | 1.834 | -12.5% |
| footprint | RSS after a turn each, MiB | 42.232 | 47.066 | +11.4% |
| footprint | CPU per turn, ms | 0.991 | 1.033 | +4.2% |
| lifecycle | CPU, s | 0.525 | 0.525 | +0.0% |
| lifecycle | p95 turn, ms | 577.501 | 577.108 | -0.1% |
| lifecycle | peak RSS, MiB | 25.271 | 25.502 | +0.9% |

These benches run no shell commands, so none of them reaches the new ring. The
largest move, RSS after a turn each, is inside its run-to-run spread: main
alone measured 55.90 MiB on the same bench in the previous section.

Where the ring is reached, measured locally (release build, a
`current_thread` runtime, eight known credentials, medians of five runs):

- A command writing 256 MiB as fast as it can (`yes | head -c 268435456`):
  8.75 s wall on both, bounded by the drain's pause, and 446 ms of CPU
  against main's 371 ms (+20%), the redactor and the ring's copy of every
  byte.
- 200 runs of `echo hi`: 0.203 ms a run against main's 0.240 ms, inside the
  noise.

The cost grows with the output a background command writes, not with bots,
turns or history, and only while that command runs.

## Code mode: tools kept for scripts (protocol 81)

A bot's `steps_only` leaves the daemon's step tools out of what its model
is shown, as Sonny's code mode will set it. Measured with
`bench.code_mode_vs_direct MODE=steps`, the same build with and without
`STEPS_ONLY=1`, two alternating rounds:

| Code mode | Tools shown, 400 bots | `steps_only`, 400 | Tools shown, 2,000 | `steps_only`, 2,000 |
| --- | ---: | ---: | ---: | ---: |
| Turn p50 | 1.52 to 1.55 s | 1.51 to 1.52 s | 6.6 to 7.0 s | 6.8 to 7.0 s |
| Daemon processor time a turn | 4.18 to 4.38 ms | 4.23 ms | 4.21 to 4.25 ms | 4.29 to 4.41 ms |
| Idle / peak memory | 25 / 53 to 54 MB | 24 to 25 / 52 to 53 MB | 29 to 30 / 122 to 129 MB | 30 / 129 to 133 MB |
| Other bots' p99 while the fleet runs | 0.43 to 0.48 s | 0.47 to 0.57 s | 0.67 to 1.86 s | 0.68 to 0.69 s |
| Model request a turn | 2.5 KiB | 2.0 KiB | 1.8 KiB | 1.4 KiB |

Each row is within the runs' spread but the model request, a fifth
smaller, since the model is shown the script tool alone. Code mode stays
ahead of 0.9.5 on every row (0.9.5 direct: turn p50 2.5 and 13.0 s,
processor time 5.5 and 8.2 ms a turn, peak memory 62 and 191 MB).

## Tool output redacts only the daemon's own credentials

Tool output no longer has values after secret-looking field names or the
bodies of `PRIVATE KEY` blocks redacted (`--redact-field` and
`--redact-block` are gone, and no client passes them); each credential the
daemon holds is still replaced. Every CLI- and Sonny-started daemon ran
both heuristic passes over every tool output, so this is the path every
command result took.

The redaction path itself, `Credentials::redact` over 64 KiB pieces
(whole) and `Redacting` fed 8 KiB pieces (stream), two provider keys held,
release builds, best of 15, three alternating rounds, minimum over the
rounds. 2026-11-17, Linux 6.18 cloud VM, 4 CPUs. Base is main `2872f1b`
with the CLI's twelve fields and `PRIVATE KEY`; head is this change.

| Text | Path | Base ms | Head ms | Change |
| --- | --- | ---: | ---: | ---: |
| code, 4 MiB | whole | 11.36 | 1.29 | -89% |
| code, 4 MiB | stream | 9.31 | 0.53 | -94% |
| log lines, 4 MiB | whole | 10.21 | 1.38 | -86% |
| log lines, 4 MiB | stream | 10.73 | 0.64 | -94% |
| rules and tables, 4 MiB | whole | 25.93 | 3.76 | -85% |
| rules and tables, 4 MiB | stream | 24.51 | 2.69 | -89% |
| certificates, 4 MiB | whole | 13.98 | 1.32 | -91% |
| certificates, 4 MiB | stream | 14.21 | 0.56 | -96% |
| env and config fields, 4 MiB | whole | 9.78 | 1.58 | -84% |
| env and config fields, 4 MiB | stream | 16.96 | 0.81 | -95% |

Head matches base run without the two passes (code 1.34 / 0.57 ms, rules
4.27 / 3.17 ms), so what is left is the credentials' own scan. Nothing here
grows with bots, turns or history: the fleet screens do not reach it, and
each daemon's credential set holds two fewer empty lists.

## Window reads beside a slow commit, at 6, 424, 2,000 and 5,000 bots

A commit a saturated disk holds for seconds froze every window: the service
loop awaited the storage writer for `approvals`, `inspect` and the identity a
bot's own requests are held to, and a `wait` or read waited for every
session's queued admissions. Measured with `bench.held_reads` on Linux
x86_64, 2026-11-17: a preloaded shim (`bench/held/slow_sync.c`) makes every
sync take 300 ms while 30 bots run turns back to back and 5 gated calls
wait; a window polls `approvals` (tag), `inspect` and a page of `bots` one
after another, and a new connection opens every second. 20 s a run, two
alternating rounds of main (45825a3) and this change; milliseconds, p50 /
most across both rounds.

| Bots | Side | Window cycles | `approvals` | `inspect` | `bots` | New connection's `ready` |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 6 | main | 22 to 24 | 560 to 587 / 889 | 2 to 301 / 908 | 2 to 304 / 909 | 262 to 264 / 795 |
| 6 | change | 277 | 0.9 to 1.0 / 2.1 | 0.6 / 3.1 | 0.6 / 3.2 | 0.6 / 1.7 |
| 424 | main | 22 to 24 | 577 / 1,485 | 305 / 1,522 | 4 to 154 / 317 | 526 to 572 / 1,481 |
| 424 | change | 271 | 1.2 / 8.1 | 0.7 / 2.7 | 1.7 to 1.8 / 4.9 | 0.6 / 1.1 |
| 2,000 | main | 20 to 21 | 575 to 576 / 1,200 | 305 / 2,730 | 303 to 304 / 908 | 571 to 572 / 2,626 |
| 2,000 | change | 272 | 1.1 to 1.2 / 3.8 | 0.7 / 1.3 | 1.7 / 4.8 | 0.6 to 0.7 / 14 |
| 5,000 | main | 20 to 22 | 565 to 577 / 2,006 | 305 / 1,521 | 6 to 154 / 311 | 277 to 425 / 1,406 |
| 5,000 | change | 270 to 271 | 1.2 / 4.2 | 0.7 / 8.7 | 1.7 to 1.8 / 4.3 | 0.6 / 8.1 |

On main the loop was held 6 to 8 s of every 20 by `approvals`, 3 to 4 s by
`inspect` and up to 1.9 s by `wait`; with the change, under 0.05 s in all.
The store reads themselves stay small: 270 `approvals` reads ran in 59 to
69 ms together at 424 and 5,000 bots. The busy bots finished 301 to 302
turns on both sides with no window polling; with it, 300 to 330 against
main's 330 to 360, in steps of one turn per bot over the run, while the
window read ten times as often. The WAL ended near 4 MiB on both, under the
16 MiB the writer now keeps after a checkpoint.

The hot-path screens, as the Perf workflow runs them (`bench/perf_gate.py`),
main (2872f1b) against this change (f109155), two alternating rounds on the
same Linux x86_64 host, 2026-11-17. Store work per turn is the same on both.

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 35.816 | 36.788 | +2.7% |
| admission | burst submit p99, ms | 4.554 | 4.718 | +3.6% |
| completion | release to terminal p99, ms | 10.762 | 12.275 | +14.1% |
| footprint | idle RSS, MiB | 16.848 | 16.773 | -0.4% |
| footprint | per idle bot, KiB | 1.788 | 1.74 | -2.7% |
| footprint | RSS after a turn each, MiB | 32.953 | 33.037 | +0.3% |
| footprint | CPU per turn, ms | 0.893 | 0.847 | -5.2% |
| lifecycle | CPU, s | 0.6 | 0.565 | -5.8% |
| lifecycle | p95 turn, ms | 596.605 | 581.321 | -2.6% |
| lifecycle | peak RSS, MiB | 25.301 | 25.354 | +0.2% |

The completion p99 overlapped across runs (main 9.4 to 14.8 ms, the change
9.8 to 15.1 ms); three more alternating rounds of it alone put the change
below main: median p99 11.3 ms against 11.9 ms (ranges 9.6 to 14.9 and 10.4
to 14.3). A completion holds no verdicts and changes no bot's identity
columns, so neither the shared verdict copy nor the identity trigger runs
in it.

## A running command step stops its call's clock (#1115)

A command step now pauses its `exec` call's expiry while it runs, and
the step's close resumes it: one keyed `UPDATE` inside the transaction
`step_close` already opens, so store jobs a step stay at 2.0.
`bench.steps_fleet` at 10,000 bots, 5 steps each (50,000 steps), main
(2872f1b) against the head, three alternating runs each, release build,
synthetic model, 4-core Linux container, 2026-11-17. Ranges are the three
runs; the median is in parentheses.

| | Main | Head |
| --- | ---: | ---: |
| Steps finished / refused | 50,000 / 0 | 50,000 / 0 |
| Store jobs a step | 2.0 | 2.0 |
| One step alone, p50 | 0.93 to 1.07 ms (1.06) | 0.88 to 1.34 ms (1.21) |
| One step alone, p99 | 2.09 to 2.53 ms (2.35) | 1.66 to 5.34 ms (3.59) |
| Every call stepping at once, step p99 | 1,688 to 1,808 ms (1,782) | 1,705 to 1,810 ms (1,783) |
| Other bots' turn p99 while the fleet steps | 131 to 148 ms (136) | 132 to 137 ms (136) |
| Daemon RSS at the end | 242 to 345 MB (294) | 307 to 411 MB (308) |

The fleet numbers are the same within the runs' spread. The step alone
moves by more than the runs agree with each other (one head run at 0.88 ms
p50 was the fastest of all six), so no change shows above the noise, and
memory spreads 100 MB run to run on both sides.

CI's matched screen (`perf` workflow, run 44009613119, base main against
this head, GitHub's Linux runner, 2026-11-17), the daemon rows:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 27.871 | 27.770 | -0.4% |
| admission | burst submit p99, ms | 2.989 | 3.142 | +5.1% |
| completion | release to terminal p99, ms | 8.286 | 8.230 | -0.7% |
| footprint | idle RSS, MiB | 16.98 | 16.89 | -0.5% |
| footprint | per idle bot, KiB | 1.786 | 1.948 | +9.1% |
| footprint | RSS after a turn each, MiB | 40.40 | 41.82 | +3.5% |
| footprint | CPU per turn, ms | 0.701 | 0.741 | +5.8% |
| lifecycle | CPU, s | 0.39 | 0.40 | +2.6% |
| lifecycle | p95 turn, ms | 854.7 | 582.9 | -31.8% |
| lifecycle | peak RSS, MiB | 26.25 | 25.79 | -1.8% |

The change adds nothing to an idle bot or a turn that runs no step: the
pause is one statement in a step's own commit. The footprint and burst
rows move within what one run against another moves on that runner (the
same rows move by as much between base runs of other pull requests), and
lifecycle's p95 is faster, which the change cannot cause either.

## Requests and slow operations by program (`stats`)

2026-11-17, Linux x86_64 cloud VM, 4 CPUs, Python 3 and the bench venv.
Main is `d329db7`; the change adds `hello`, the `programs` split and the
`slow` list. Both are local release builds with the same locked
dependencies. The hot-path screens, as the Perf workflow runs them
(`bench/perf_gate.py`), two alternating rounds:

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 33.759 | 33.93 | +0.5% |
| admission | burst submit p99, ms | 4.407 | 4.41 | +0.1% |
| completion | release to terminal p99, ms | 11.287 | 10.736 | -4.9% |
| footprint | idle RSS, MiB | 16.693 | 16.82 | +0.8% |
| footprint | per idle bot, KiB | 1.778 | 1.884 | +6.0% |
| footprint | RSS after a turn each, MiB | 32.303 | 36.783 | +13.9% |
| footprint | CPU per turn, ms | 0.838 | 0.853 | +1.8% |
| lifecycle | CPU, s | 0.575 | 0.555 | -3.5% |
| lifecycle | p95 turn, ms | 595.637 | 581.01 | -2.5% |
| lifecycle | peak RSS, MiB | 25.85 | 24.85 | -3.9% |

Store work per turn is the same on both. Per request the loop adds three
additions to a fixed array; per delivered event, one relaxed atomic
increment; per store job, one comparison against a second. Nothing is
allocated per turn or per request, and the slow list stays empty in these
runs. The footprint's RSS after a turn is the allocator's high-water mark
from 1,000 concurrent turns, and it moved the most, so three more
alternating rounds of the footprint alone were run. Over all ten measured
runs of each, main ranged 30.2 to 40.5 MiB (median 32.7) and the change 31.5 to
40.7 MiB (median 38.6): the ranges overlap whole, but the medians differ by
more than the change could hold, as it keeps nothing per turn;
idle RSS was the same (15.0 to 17.0 MiB on both) and per idle bot 1.61 to
1.88 KiB on main against 1.71 to 2.16 KiB on the change, which adds one
16-byte shared program slot per session, not per bot.

## A client yields a running call (code mode slice Y)

`yield_call` lifts a waiting call of a `lift` tool with its output so far,
and a yielded call has no deadline. Nothing it adds runs while no call is
yielded but one more column read on rows already read by key, so the
fleet that never yields should not move. `bench.steps_fleet` at 10,000
bots, 5 steps each (50,000 steps), main (5239406) against the head, four
alternating runs each, release build, synthetic model, 4-core Linux
container, 2026-11-17. Ranges are the four runs; the median is in
parentheses.

| | Main | Head |
| --- | ---: | ---: |
| Steps finished / refused | 50,000 / 0 | 50,000 / 0 |
| Store jobs a step | 2.0 | 2.0 |
| One step alone, p50 | 0.62 to 0.70 ms (0.68) | 0.66 to 0.72 ms (0.68) |
| One step alone, p99 | 1.51 to 2.88 ms (1.55) | 1.36 to 2.47 ms (1.78) |
| Every call stepping at once, steps a second | 7,480 to 8,025 (7,931) | 7,093 to 7,927 (7,514) |
| Every call stepping at once, step p99 | 1,318 to 1,425 ms (1,386) | 1,328 to 1,519 ms (1,434) |
| Other bots' turn p99 while the fleet steps | 101 to 114 ms (111) | 110 to 121 ms (117) |
| 10,000 turns to their waiting calls | 16.1 to 23.2 s (17.5) | 18.1 to 36.8 s (20.1) |
| Daemon RSS, every call waiting | 356 to 414 MB (386) | 377 to 402 MB (385) |
| Daemon RSS at the end | 387 to 444 MB (414) | 407 to 431 MB (415) |

The head's medians sit a few percent behind on the fleet rows, inside the
spread of main's own runs, and memory is the same. The head's slowest
start (36.8 s) was its first run, straight after a build; its other three
were 18.1 to 20.7 s.

With `YIELD=1` the same fleet's client then yields all 10,000 calls at
once, in batches of 2,000, each with its output so far, and every turn
goes on and ends while its call waits on its answer:

| | Head |
| --- | ---: |
| Yields replied / refused | 10,000 / 0 |
| Store jobs a yield | 1.0 |
| Sent to reply, p50 / p99 | 3,632 / 5,661 ms |
| Daemon RSS, every call yielded and waiting | 401 MB |
| Daemon RSS once every call is answered | 401 MB |

A yield is one commit, and a yielded call that waits holds nothing a
reader can measure beside one that was answered. The reply times are a
burst's: 10,000 yields queue behind each other and behind the 10,000
turns they start again; a script yields once every 30 s at most.

## ssh in a sandbox from a copy of the person's config that makes no control socket

What a turn pays, on each path:

- **A sandboxed command, from a daemon started with `--own-copy-file`** (the
  CLI's, on Linux, for `~/.ssh/config`): `Policy::new`, which already runs off the runtime
  thread, resolves the config's real path and `stat`s it, and writes the
  copy again only when the file changed or the copy is gone, under a lock
  file beside it. One more read-only bind for bubblewrap.
- No store jobs, protocol or schema change, or state per bot.

Mean cost per policy, measured as root on a 4-CPU Linux cloud container,
release build, 20,000 checks a run against a 40-line config:

| Measure | Run 1 | Run 2 | Run 3 |
| --- | ---: | ---: | ---: |
| Copy check, config unchanged, µs | 1.84 | 0.97 | 0.99 |
| With the real path resolved, µs | 4.91 | 2.62 | 2.67 |

So a sandboxed command pays about 2.7 µs more before its sandbox starts,
the first run cold. The bubblewrap launch that follows takes about 12 ms.

The Perf workflow's matched screen on this change (GitHub runner, 4 CPUs,
base and head built and screened alternately):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.789 | 28.81 | -3.3% |
| admission | burst submit p99, ms | 3.184 | 3.074 | -3.4% |
| completion | release to terminal p99, ms | 8.368 | 8.615 | +2.9% |
| footprint | idle RSS, MiB | 17.148 | 17.223 | +0.4% |
| footprint | per idle bot, KiB | 1.828 | 1.842 | +0.8% |
| footprint | RSS after a turn each, MiB | 35.842 | 35.898 | +0.2% |
| footprint | CPU per turn, ms | 0.733 | 0.738 | +0.7% |
| lifecycle | CPU, s | 0.405 | 0.4 | -1.2% |
| lifecycle | p95 turn, ms | 732.785 | 629.097 | -14.1% |
| lifecycle | peak RSS, MiB | 26.113 | 26.504 | +1.5% |

Every daemon measure is within 3.4% of the base, or better, and the gate
passed. The screen's Sonny rows moved both ways (lookout CPU per 1k deltas
+25% at 10x1, -4.9% at 100x10; quiet window CPU -27%) on code this change
does not touch, which is run-to-run noise.

## Every steer joins its running turn (#1132)

A steer now joins the running turn whatever folder, model or effort it
names, and a steer that joins keeps its model and effort for the bot's
next turn in the same commit that queues it. A steer for the same folder
and settings runs the same statements as before; one that names another
model or effort writes one more column in its own commit. The server looks
at the store for a kept configuration only once the bot has no running
turn. Matched screen from the CI Perf job (`bench/perf_gate.py`), main
(8e295f3) against the head (dab188d), release build, synthetic model, the
CI runner, 2026-11-17:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 24.384 ms | 24.522 ms | +0.6% |
| `bench.admission_burst` | Burst submit p99 | 2.773 ms | 2.599 ms | -6.3% |
| `bench.completion_burst` | Release to terminal p99 | 6.947 ms | 6.619 ms | -4.7% |
| `bench.footprint` | Idle RSS | 16.803 MiB | 17.035 MiB | +1.4% |
| `bench.footprint` | Per idle bot | 1.810 KiB | 1.762 KiB | -2.7% |
| `bench.footprint` | RSS after a turn each | 57.510 MiB | 52.791 MiB | -8.2% |
| `bench.footprint` | CPU per turn | 0.700 ms | 0.695 ms | -0.8% |
| `bench.lifecycle` | Daemon CPU | 0.32 s | 0.35 s | +9.4% |
| `bench.lifecycle` | Turn p95 | 575.542 ms | 574.675 ms | -0.2% |
| `bench.lifecycle` | Peak RSS | 25.986 MiB | 25.664 MiB | -1.2% |

Store jobs a turn are unchanged on every screen: the gate fails on any
increase, and it passed. The lifecycle CPU row is 30 ms on a run of a few
hundred turns, inside the spread of the runner's own repeats, with the
turn p95 and memory unchanged.

## Release 0.10.1 against 0.10.0

This measures every change since 0.10.0 together: v0.10.0 (45825a3) against
the release tree. The release tree here is main with #1132 merged in, taken
before #1132's last fix. That fix only moves a sandbox root for daemon steps.

The benchmark is the Perf workflow's screen: admission and completion
bursts, footprint, lifecycle at 32 agents, and Sonny's screen. It ran
locally on Linux 6.18 with 4 cores and Rust 1.100.0, base and head
alternating, two rounds each.

The screen ran twice. The first run was against main at 17cf1e2, before
#1130, #1132 and #1133. The second was against the release tree.

| Bench | Measure | 0.10.0 | 0.10.1 (1st) | 0.10.1 (2nd) |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.7 / 38.8 | 36.0 (+3.9%) | 41.5 (+6.9%) |
| admission | burst submit p99, ms | 4.17 / 4.88 | 4.42 (+5.9%) | 4.77 (-2.3%) |
| completion | release to terminal p99, ms | 10.7 / 11.0 | 11.2 (+4.7%) | 12.4 (+12.4%) |
| footprint | idle RSS, MiB | 16.7 / 16.8 | 17.0 (+1.5%) | 17.2 (+2.5%) |
| footprint | per idle bot, KiB | 2.04 / 2.10 | 1.82 (-10.5%) | 1.93 (-8.1%) |
| footprint | RSS after a turn each, MiB | 31.3 / 33.9 | 32.0 (+2.4%) | 38.2 (+12.8%) |
| footprint | CPU per turn, ms | 0.83 / 0.96 | 0.89 (+7.4%) | 1.01 (+4.3%) |
| lifecycle | CPU, s | 0.56 / 0.63 | 0.57 (+1.8%) | 0.64 (+1.6%) |
| lifecycle | p95 turn, ms | 580 / 587 | 584 (+0.7%) | 587 (+0.1%) |
| lifecycle | peak RSS, MiB | 25.5 / 25.5 | 26.0 (+2.2%) | 26.3 (+3.1%) |
| sonny | quiet window CPU, ms/s | 1.36 / 1.57 | 1.16 (-14.8%) | 1.52 (-3.2%) |
| sonny | quiet window peak RSS, MiB | 25.2 / 25.3 | 31.6 (+25.4%) | 31.4 (+24.2%) |
| sonny | sky replay CPU per 1k lines, ms | 11.5 / 12.4 | 12.1 (+5.0%) | 12.0 (-3.6%) |
| sonny | sky replay RSS, MiB | 81.8 / 89.8 | 85.9 (+5.1%) | 76.7 (-14.6%) |
| sonny | lookout note p95 at 100x10, ms | 2405 / 2414 | 2318 (-3.6%) | 2291 (-5.1%) |

The 0.10.0 column gives that run's base for each run, and each change is
against its own run's base.

What the daemon rows say:

- **The daemon holds even.** Every daemon row's per-run values overlap
  between 0.10.0 and 0.10.1. Two examples from the second run:
  - Completion p99 ran 9.8 to 16.0 ms on 0.10.0 and 9.7 to 17.1 ms on 0.10.1.
  - RSS after a turn each ran 30.4 to 40.6 MiB on 0.10.0 and 32.8 to 44.9 MiB
    on 0.10.1. That row is the allocator's high-water mark, which #1124 also
    found wide.
- **No row moves the same way past the noise in both runs.** Store work per
  turn is unchanged at 6.0 jobs.
- **Idle bots cost less.** An idle bot costs about 8 to 10% less memory in
  both runs.

What the Sonny rows say:

- **A quiet window's peak memory is 6 MiB higher, once per store.** It went
  from 25 to 31 MiB in both runs. Bisecting put the change at #1119:
  - The window now runs the two one-time migrations that need a whole
    listing of the agents (`upgrade::from_listing`), which the lookout ran
    before.
  - The screen's store is new, so the window lists all 1,000 agents once.
  - The same tree with that one call left out measured 25.6 and 25.7 MiB.
  - Each migration records itself as done, so a store already upgraded by
    0.10.0's lookout pays nothing.
- **Lookout CPU at 10x1** read 37.5 against 50 ms per 1,000 deltas in the
  second run (equal in the first). That is 30 against 40 ms in total, one
  10 ms clock tick of the process's CPU time.

## Every tool a step unless Codex keeps it direct (#1135)

Detached and terminal commands and `write_stdin` now run as daemon steps,
and a step's terminal poll past the bot's hold parks on the handles'
schedule as a turn's does. No turn's path changes: a step that is none of
these runs as before, and the new ones take no process slot and no place in
the steps' line. Matched screen from the CI Perf job (`bench/perf_gate.py`),
main (1ea0ed5) against the head (1fbdd3d), release build, synthetic model,
the CI runner, 2026-11-17:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 23.605 ms | 23.249 ms | -1.5% |
| `bench.admission_burst` | Burst submit p99 | 2.366 ms | 2.372 ms | +0.2% |
| `bench.completion_burst` | Release to terminal p99 | 6.188 ms | 5.988 ms | -3.2% |
| `bench.footprint` | Idle RSS | 17.346 MiB | 17.139 MiB | -1.2% |
| `bench.footprint` | Per idle bot | 1.740 KiB | 1.774 KiB | +2.0% |
| `bench.footprint` | RSS after a turn each | 52.160 MiB | 53.393 MiB | +2.4% |
| `bench.footprint` | CPU per turn | 0.579 ms | 0.567 ms | -2.1% |
| `bench.lifecycle` | Daemon CPU | 0.31 s | 0.29 s | -6.5% |
| `bench.lifecycle` | Turn p95 | 575.042 ms | 573.371 ms | -0.3% |
| `bench.lifecycle` | Peak RSS | 26.131 MiB | 25.730 MiB | -1.5% |

Store jobs a turn are unchanged on every screen: the gate fails on any
increase, and it passed. Every row is within the runner's spread.

## Blank text left out of Anthropic requests (#1147)

Each Anthropic request now checks every stored item for a whitespace-only
text block after the thinking strip, and leaves such blocks out at the
length the store counted. Only items with `"text":"` followed by a quote,
backslash, space or non-ASCII byte are parsed; every other item is copied
as before. Item batches now carry the separator state from one batch to
the next. Matched screen from the CI Perf job (`bench/perf_gate.py`), main
(7860d0e) against the head (00670de), release build, synthetic model, the
CI runner, 2026-11-18:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 22.434 ms | 22.338 ms | -0.4% |
| `bench.admission_burst` | Burst submit p99 | 2.196 ms | 2.248 ms | +2.4% |
| `bench.completion_burst` | Release to terminal p99 | 5.943 ms | 5.775 ms | -2.8% |
| `bench.footprint` | Idle RSS | 17.012 MiB | 17.086 MiB | +0.4% |
| `bench.footprint` | Per idle bot | 1.832 KiB | 1.912 KiB | +4.4% |
| `bench.footprint` | RSS after a turn each | 59.490 MiB | 53.445 MiB | -10.2% |
| `bench.footprint` | CPU per turn | 0.566 ms | 0.540 ms | -4.4% |
| `bench.lifecycle` | Daemon CPU | 0.285 s | 0.315 s | +10.5% |
| `bench.lifecycle` | Turn p95 | 569.936 ms | 570.648 ms | +0.1% |
| `bench.lifecycle` | Peak RSS | 26.219 MiB | 25.854 MiB | -1.4% |

Store jobs a turn are unchanged on every screen: the gate fails on any
increase, and it passed. The lifecycle CPU row is 30 ms on a run of a few
hundred turns, inside the spread of the runner's own repeats (the same
row moved +9.4% on #1132's screen), with the turn p95 and memory
unchanged.

## A bot's instructions out of its row (schema 107)

Each bot's instructions and compaction instructions now live in
`bot_instructions`, keyed by bot id, instead of in its `bots` row. A lead's
store on 2026-11-17 held 1,639 bots whose instructions averaged 35 KB, so a
row spilled into overflow pages, and `bots` pages read columns stored after
the instructions (`closed_ms` among them, which the `open` filter reads), so
SQLite walked each row's overflow chain, closed bots included. Every write of
a bot's row, several per turn, rewrote the whole record with it. The row is
now a few hundred bytes. Release builds, main (7860d0e, `98d09e3a78f8`)
against the change (`5e5fcfab6ffb`), Linux x86_64, 4 CPUs, synthetic model,
2026-11-18.

`bench.bot_listing`: N bots with 35,000-byte instructions, different for each,
and 1 KB compaction instructions, every third closed; a full listing is every
page of 256 open bots, 20 times warm and once after a restart. Store time is
the store's own time for the listing's pages; the turn row is the store time
32 text turns spent, per turn.

| Bots (open) | Measure | Main | Change |
| ---: | --- | ---: | ---: |
| 10 (6) | full listing p50, ms | 0.26 | 0.55 |
| 1,000 (666) | full listing p50, ms | 20.92 | 12.84 |
| 1,000 | store time a listing, ms | 12.15 | 5.10 |
| 1,000 | store time a turn, ms | 1.688 | 0.875 |
| 5,000 (3,333) | full listing p50, ms | 107.26 | 60.84 |
| 5,000 | store time a listing, ms | 63.75 | 20.80 |
| 5,000 | listing after a restart, ms | 102.76 | 58.76 |
| 5,000 | store time a turn, ms | 1.375 | 0.688 |
| 10,000 (6,666) | full listing p50, ms | 212.86 | 134.16 |
| 10,000 | full listing p95, ms | 240.26 | 155.71 |
| 10,000 | store time a listing, ms | 128.80 | 51.65 |
| 10,000 | listing after a restart, ms | 219.29 | 130.83 |
| 10,000 | store time a turn, ms | 1.406 | 0.844 |

The 10-bot row is one page of six bots; three more alternating runs of 200
listings each read 0.32, 0.30, 0.29 ms on main and 0.29, 0.29, 0.37 ms on the
change, the same within the run's spread. Store jobs a turn are unchanged:
the turn is cheaper because each write of the row is smaller, not because it
does less.

The hot-path screen, two alternating rounds (`bench/perf_gate.py`), where
bots have short instructions and nothing should move:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 32.275 ms | 33.797 ms | +4.7% |
| `bench.admission_burst` | Burst submit p99 | 4.220 ms | 4.087 ms | -3.1% |
| `bench.completion_burst` | Release to terminal p99 | 10.132 ms | 10.532 ms | +4.0% |
| `bench.footprint` | Idle RSS | 17.205 MiB | 17.141 MiB | -0.4% |
| `bench.footprint` | Per idle bot | 1.866 KiB | 1.906 KiB | +2.1% |
| `bench.footprint` | RSS after a turn each | 32.115 MiB | 32.918 MiB | +2.5% |
| `bench.footprint` | CPU per turn | 0.836 ms | 0.838 ms | +0.2% |
| `bench.lifecycle` | Daemon CPU | 0.53 s | 0.515 s | -2.8% |
| `bench.lifecycle` | Turn p95 | 584.749 ms | 578.847 ms | -1.0% |
| `bench.lifecycle` | Peak RSS | 26.090 MiB | 26.207 MiB | +0.4% |

Store work a turn is unchanged on every screen and every row is within the
spread. `bench.query_plans` plans 488 statements with no table scan. The
migration of a store of 2,000 such bots (70 MB of instructions) from schema
106, its backup copy included, took 0.73 s at open.

## Workspace resolution before shared request dispatch

November 17, 2026. Matched offline release builds on macOS arm64 against `7860d0e5`. SHA-256 prefixes were `fa68990710aa` (base) and `746f97c33bc6` (candidate).

A second client issued `stats` while the first client's `create` checked a directory. A local test interposed a 150 ms delay on `stat` for that one directory and signaled the observer on entry. Both binaries ran with identical instrumentation for seven trials each. Median observer latency was 155.62 ms on the base (153.28 to 156.60) and 0.56 ms on the change (0.46 to 0.74). This isolates the explicit workspace lookup on an ordinary client socket. Bot authorization has separate checks.

In the uninstrumented footprint trials below the base used 6.001 store jobs per turn throughout. The candidate used 6.001 in three trials and 6.005 in one, with two extra pacing notes and two retry writes. A paired two-trial repeat gave 6.001 on both binaries in both trials. Resolution adds no store job. The unchanged admission and completion operations were also checked in each measured trial.

The table gives medians after warmup. The base ran first and last across two blocks. Each side contributed six 32-bot admission and completion trials, four 1,000-bot footprint trials, and two 32-bot socket echo lifecycle trials.

| Benchmark | Measure | Base | Candidate |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 22.584 | 24.801 |
| admission | burst submit p99, ms | 2.341 | 2.416 |
| completion | release to terminal p99, ms | 5.434 | 5.841 |
| footprint | idle RSS, MiB | 13.523 | 13.594 |
| footprint | per idle bot, KiB | 2.528 | 2.640 |
| footprint | RSS after a turn each, MiB | 37.289 | 39.703 |
| footprint | CPU per turn, ms | 0.429 | 0.431 |
| lifecycle | CPU, s | 0.373 | 0.348 |
| lifecycle | p95 turn, ms | 600.258 | 601.289 |
| lifecycle | peak RSS, MiB | 27.750 | 28.383 |

## jemalloc in the Linux builds, as Codex's

The Linux release is static musl, and musl's allocator takes one lock for
every thread. Under load the daemon's threads queued on it: the Nov 17
report had 41 to 43 of 50 threads waiting in a futex and 150,000 voluntary
context switches a second. Codex links tikv-jemallocator into exactly these
builds (Linux, musl, x86_64 and aarch64) with `narenas_ratio:0.25` baked in.
This change does the same for the daemon and Sonny. The Mac and glibc builds
keep the system allocator: `cargo tree --target aarch64-apple-darwin -i
tikv-jemallocator` prints nothing. A `heap-profile` build keeps dhat's
allocator.

Both sides were built the same way, as release.yml builds them
(`--target x86_64-unknown-linux-musl`, `CC=musl-gcc`, thin LTO, one
codegen unit), from main (7860d0e) with and without this change. They ran
on a 4-CPU Linux host, two alternating rounds each, 2026-11-18. Sonny
windows ran in 160x48 pseudo-terminals on one socket daemon and a synthetic
Responses model. A key alternated `x` and backspace in each window, and its
latency is the time to the end of the next frame the window drew. The rig
is a scratch copy kept outside the repo.

### Low end: one window, 10 agents

The window opens on one of the 10 agents. It sits idle for 60 s, then
takes a key every 50 ms for 30 s. Then 10 turns are sent from the window,
each timed from Enter to the reply on screen. A range gives both rounds.

| Measure | main | change |
| --- | ---: | ---: |
| Window open, ms | 64 to 78 | 62 to 63 |
| Idle daemon CPU, ms/s | 0.17 | 0.33 to 0.50 |
| Idle window CPU, ms/s | 1.83 to 2.33 | 1.50 to 1.83 |
| Idle daemon RSS, MiB | 16.3 | 17.9 to 18.0 |
| Idle window RSS, MiB | 22.8 | 24.4 |
| Key p50, ms | 0.77 to 0.95 | 0.83 to 0.84 |
| Key p99, ms | 1.80 to 1.95 | 1.64 to 2.09 |
| Worst key, ms | 2.8 to 4.2 | 2.3 to 25.9 |
| Turn p50, ms | 38.4 to 38.8 | 38.2 to 38.6 |
| Turn worst, ms | 40.6 | 39.0 to 39.9 |

Every timing is the same within the noise. Idle daemon CPU is one or two
10 ms clock ticks a minute on either side.

Memory is about 1.6 MiB higher in each process. 0.5 MiB of that is the
larger binary's code, file-backed and shared between windows. The other
1.0 MiB is anonymous memory, jemalloc's fixed cost: its arena, thread
caches and metadata. George took that cost for the high end's gains
(11-18). The shared low-end harness (`bench/ends.py`) agreed: daemon 16.3
to 16.5 MiB against 17.6 to 18.5, window 20.7 against 22.4 to 22.5, with
key and turn latency equal.

### High end: 10,000 agents, 32, 100 and 200 windows

The store holds 10,000 agents in 50 projects, 1,000 of them in project
`p0`, each with one finished turn. 30 agents run rich turns back to back
without pacing, and the first 30 windows watch them. "One busy project"
puts every window and the busy agents in `p0`. "Spread" puts each window
in its own project, round-robin over all 50.

Each window takes one key a second for 60 s. Beside them, one client lists
`p0` (1,000 agents, four pages of 256) every 250 ms. Window open is the
median time from launch to the agent's history on screen. CPU, voluntary
context switches and RSS are the daemon's, sampled each second. Window
RSS is the mean per window.

| Windows | Layout | Side | Key p99, ms | Worst key, ms | Window open, s | Project listing p99, ms | Daemon CPU, % | Daemon switches/s | Daemon RSS, MiB | Window RSS, MiB |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one busy project | main | 440 to 973 | 614 to 1541 | 5.5 to 7.3 | 858 to 1633 | 160 to 167 | 21250 to 23477 | 30 to 32 | 38.6 to 41.0 |
| 32 | one busy project | change | 289 to 291 | 403 to 462 | 1.4 to 1.5 | 482 to 496 | 141 to 143 | 15159 to 17595 | 36 | 42.6 to 42.8 |
| 32 | spread | main | 497 to 721 | 681 to 1070 | 5.9 to 6.9 | 845 to 1364 | 155 to 157 | 18670 to 18969 | 30 to 31 | 37.0 |
| 32 | spread | change | 284 to 386 | 477 to 538 | 1.4 | 486 to 762 | 136 to 140 | 12657 to 14434 | 36 to 38 | 39.2 to 39.3 |
| 100 | one busy project | main | 4791 to 5643 | 12211 to 15802 | 17.8 to 21.6 | 7201 to 8635 | 196 to 200 | 31841 to 33161 | 35 | 43.7 to 46.2 |
| 100 | one busy project | change | 535 to 537 | 831 to 973 | 3.7 to 4.7 | 1068 to 1311 | 141 to 147 | 14793 to 17346 | 37 to 38 | 33.3 to 33.4 |
| 100 | spread | main | 3484 to 3543 | 8316 to 8812 | 18.6 to 21.2 | 5128 to 5367 | 184 to 188 | 27084 to 28912 | 34 to 35 | 27.9 to 28.0 |
| 100 | spread | change | 586 to 647 | 814 to 1170 | 3.6 to 3.9 | 1134 to 1197 | 136 to 138 | 12494 to 12928 | 37 to 42 | 30.2 to 30.3 |
| 200 | one busy project | main | 9401 to 9809 | 35967 to 38510 | 34.1 to 39.8 | 13481 to 14729 | 180 to 182 | 25634 to 26334 | 37 | 57.3 to 58.8 |
| 200 | one busy project | change | 879 to 1164 | 1423 to 1931 | 8.1 to 8.4 | 1615 to 2276 | 132 to 135 | 9734 to 10976 | 44 to 52 | 31.2 |
| 200 | spread | main | 7322 to 7817 | 25299 to 27103 | 30.0 to 35.9 | 10170 to 10286 | 186 to 188 | 26484 to 27097 | 37 | 59.5 to 61.0 |
| 200 | spread | change | 673 to 741 | 1043 to 1215 | 6.2 to 7.7 | 1445 to 1881 | 130 to 132 | 11463 to 11682 | 38 to 47 | 27.7 |

- **Keys.** At 100 and 200 windows, main's p99 was 3.5 to 9.8 s, and its
  worst key waited 8 to 38 s. With jemalloc, p99 is 0.5 to 1.2 s and no
  key waited 2 s. At 32 windows, p99 fell from 0.44 to 0.97 s to 0.28 to
  0.39 s.
- **Opening and listing.** A window opens 4 to 5 times sooner. A
  1,000-agent listing's p99 is 2 to 9 times shorter.
- **Daemon CPU.** It is 10 to 30% lower, and voluntary context switches
  are about halved. The busy agents are not paced, so with jemalloc the
  daemon also served more of everything in the same minute: more listings
  (54 to 132 against 4 to 106) and keys answered in every window.
- **Memory.**
  - The daemon's peak is 2 to 15 MiB higher, since jemalloc keeps freed
    pages for 10 s before it returns them.
  - At 32 windows, each window is 2 to 4 MiB higher.
  - At 100 and 200 windows on main, the windows fell behind and buffered
    what they had not drawn: 44 to 61 MiB each against 27 to 33 MiB with
    jemalloc. The one spread case at 100 windows is the exception (28
    against 30).
- **What is left.** The 50 ms bar is not met on either side while 30
  agents saturate four CPUs. The window's own loop is the rest of the
  freeze work.

### Paced high end, from the shared harness

`bench/ends.py --end high --pace 0.5` runs the same agent work on both
sides: 30 busy agents and 8 running code-mode scripts. Two alternating
rounds, 2026-11-18.

| Windows | Layout | Side | Turns done | Key p99, ms | Worst key, ms | Window start p50, ms | Daemon CPU, % | Daemon RSS, MiB | Windows RSS (all), MiB |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 1410 | 3.7 to 6.7 | 5.0 to 10.5 | 3391 to 5594 | 151 to 155 | 25.6 to 26.2 | 742 to 744 |
| 32 | one | change | 1410 | 2.8 to 4.5 | 8.3 to 10.2 | 713 to 811 | 90 to 97 | 27.9 to 28.4 | 741 to 744 |
| 32 | spread | main | 1410 | 3.3 to 5.4 | 6.8 to 14.2 | 3780 to 4132 | 151 to 155 | 26.2 | 744 to 745 |
| 32 | spread | change | 1410 | 3.0 to 4.7 | 3.8 to 5.7 | 806 to 829 | 93 to 98 | 27.7 to 28.7 | 744 |
| 100 | one | main | 1440 | 5.1 to 5.4 | 7.4 to 10.2 | 10769 to 13476 | 204 to 215 | 28.9 to 30.5 | 4385 to 4986 |
| 100 | one | change | 1440 | 4.2 to 6.0 | 6.8 to 8.2 | 1772 to 2127 | 124 to 127 | 29.4 to 30.5 | 2336 to 2339 |
| 100 | spread | main | 1440 | 4.7 to 5.7 | 5.4 to 9.5 | 11524 to 11643 | 209 | 30.0 to 30.6 | 4723 to 4761 |
| 100 | spread | change | 1440 | 3.8 to 6.0 | 21.2 to 29.5 | 2024 to 2209 | 128 | 28.5 to 30.7 | 2335 to 2338 |

With the same 1,410 to 1,440 turns done:

- **Daemon CPU.** It is 37 to 40% lower.
- **Window start.** A window starts 4 to 6 times sooner.
- **Window memory.** The 100 windows together hold 2.3 GiB, against 4.4
  to 5.0 GiB on main.
- **Keys.** p99 is under 7 ms on both sides.

### The Perf workflow's screens

The screens ran on the same musl builds, base (main) and head
alternating, two rounds each (`bench/perf_gate.py`). Store work per turn
is unchanged.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.71 | 34.075 | -14.2% |
| admission | burst submit p99, ms | 6.352 | 5.185 | -18.4% |
| completion | release to terminal p99, ms | 13.673 | 11.004 | -19.5% |
| footprint | idle RSS, MiB | 12.789 | 14.053 | +9.9% |
| footprint | per idle bot, KiB | 1.694 | 2.27 | +34.0% |
| footprint | RSS after a turn each, MiB | 22.094 | 32.92 | +49.0% |
| footprint | CPU per turn, ms | 0.974 | 0.879 | -9.8% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 50.0 | 43.75 | -12.5% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 10.625 | 6.875 | -35.3% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.875 | 3.875 | -34.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 8.19 | 6.31 | -23.0% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2105.5 | 2093.5 | -0.6% |
| sonny | lookout note p95 at 100x10, ms | 2341.0 | 2199.5 | -6.0% |
| sonny | quiet window CPU, ms/s | 1.155 | 1.375 | +19.0% |
| sonny | quiet window reads, KiB/s | 0.225 | 0.24 | +6.7% |
| sonny | quiet window requests, /s | 0.655 | 0.71 | +8.4% |
| sonny | quiet window RSS, MiB | 20.75 | 26.45 | +27.5% |
| sonny | sky replay CPU per 1k lines, ms | 61.595 | 12.375 | -79.9% |
| sonny | sky replay RSS, MiB | 51.55 | 55.45 | +7.6% |
| lifecycle | CPU, s | 0.605 | 0.57 | -5.8% |
| lifecycle | p95 turn, ms | 586.243 | 585.467 | -0.1% |
| lifecycle | peak RSS, MiB | 22.27 | 25.494 | +14.5% |

- **CPU and latency.** Every row improves or holds except a quiet
  window's CPU, at 1.16 against 1.38 ms/s. The rig above measured that
  the other way (1.8 to 2.3 against 1.5 to 1.8 ms/s).
- **Memory.** The rows that measure memory after work rose: the daemon
  after a turn on each of 1,000 bots, the lifecycle peak, and a quiet
  window that has listed 1,000 agents. This is freed memory that jemalloc
  keeps for reuse.
  - jemalloc returns these pages after 10 s, but only while the process
    is still allocating. Codex starts no background thread, so a process
    that goes idle keeps them. (Corrected 11-19: an idle daemon does give
    them back. 15 s after the burst it holds less than with musl's
    allocator; see "Allocators compared in the static Linux build".)
  - With the pages returned at once (`dirty_decay_ms:0,muzzy_decay_ms:0`
    at run time), the footprint after turns read 23.1 MiB, about base,
    and the quiet window 21.9 MiB.
  - That setting cost the high end. At 100 and 200 windows the daemon
    used 8 to 10% more CPU, and 200-window key p99 was 1.7 to 1.8 s
    against 0.7 to 1.0 s.
  - Codex's settings are kept.

## Each open connection in `stats`, by its label

2026-11-18, Linux x86_64 cloud VM, 4 CPUs. Main is `8ae56e87` (#1145),
and head is the change merged onto it. The change adds the `label` to `hello`, the `connections`
list and the label on `slow` rows, and Sonny's window labels its
connections with the agent it shows. Both sides are local release builds
of the daemon and Sonny. `bench.ends` (from the step-writes change),
alternating main and head on the same machine with nothing else running.

The change costs the daemon one relaxed atomic add per delivered event
(the session's own count, beside its program's) and one hash map entry per
open session, which the loop touches once per request; nothing is
allocated per request. A window sends one more `hello` line, once, when it
knows its agent.

Low end: one window on a folder of 10 agents, three runs each. Ranges are
the runs; the median is in parentheses.

| Measure | Main | Head |
| --- | ---: | ---: |
| Window start, s | 0.039 to 0.047 (0.04) | 0.041 to 0.049 (0.04) |
| Idle daemon CPU, % | 0 to 0.05 (0) | 0 to 0.05 (0) |
| Idle daemon RSS, MiB | 20.7 to 21.1 (20.7) | 20.7 to 21.2 (20.9) |
| Idle window CPU, % | 0.1 to 0.15 (0.1) | 0.1 to 0.15 (0.15) |
| Idle window RSS, MiB | 25.6 to 26.0 (26.0) | 25.6 to 26.1 (25.8) |
| Key to character p50, ms | 0.35 to 0.39 (0.35) | 0.34 to 0.38 (0.35) |
| Key to character p99, ms | 0.87 to 0.99 (0.92) | 0.88 to 1.21 (0.90) |
| Key pauses over 100 ms | 0 | 0 |
| Turn p50, ms | 44.08 to 44.25 (44.11) | 43.98 to 44.18 (44.06) |
| Turn p99, ms | 47.69 to 49.98 (49.58) | 47.88 to 50.01 (48.10) |

High end: 10,000 stored agents, 30 agents running turns back to back and
8 running code-mode scripts, with every window in one busy project (`one`)
or each in its own folder (`spread`). Each cell lists the runs, two at 32
and 100 windows and four at 200.

| Windows | Layout | Side | Key p50, ms | Key p99, ms | Key max, ms | Pauses over 100 ms | Window start p50, s | Daemon CPU, % | Daemon RSS, MiB | Windows CPU, % | Windows RSS, MiB |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 0.88 / 0.93 | 4.86 / 4.90 | 5.93 / 11.16 | 0 / 0 | 0.70 / 0.75 | 138.5 / 135.6 | 40.1 / 39.4 | 25.4 / 26.3 | 2,154 / 2,212 |
| 32 | one | head | 0.87 / 0.92 | 4.88 / 5.60 | 19.73 / 11.22 | 0 / 0 | 0.68 / 0.78 | 138.0 / 136.6 | 39.5 / 41.5 | 25.1 / 26.2 | 2,161 / 2,192 |
| 32 | spread | main | 0.87 / 0.90 | 4.35 / 4.10 | 9.85 / 7.76 | 0 / 0 | 0.66 / 0.77 | 137.4 / 137.1 | 39.8 / 39.9 | 25.6 / 26.3 | 2,120 / 2,154 |
| 32 | spread | head | 0.90 / 0.93 | 4.23 / 4.98 | 6.43 / 6.77 | 0 / 0 | 0.71 / 0.80 | 138.6 / 135.4 | 39.3 / 40.8 | 25.6 / 26.4 | 2,123 / 2,174 |
| 100 | one | main | 1.28 / 1.42 | 6.84 / 6.25 | 11.11 / 8.73 | 0 / 0 | 1.83 / 1.88 | 142.6 / 143.0 | 42.0 / 42.6 | 35.9 / 36.1 | 6,063 / 6,034 |
| 100 | one | head | 1.35 / 1.37 | 6.78 / 6.00 | 10.58 / 9.01 | 0 / 0 | 1.84 / 1.79 | 142.5 / 144.8 | 41.9 / 42.4 | 35.2 / 35.5 | 6,179 / 6,079 |
| 100 | spread | main | 1.20 / 1.22 | 7.03 / 7.62 | 10.56 / 10.33 | 0 / 0 | 1.83 / 1.75 | 142.6 / 143.8 | 43.8 / 42.9 | 34.0 / 37.1 | 5,962 / 6,097 |
| 100 | spread | head | 1.34 / 1.29 | 7.17 / 6.71 | 11.18 / 15.32 | 0 / 0 | 1.83 / 1.69 | 144.1 / 143.7 | 41.5 / 41.8 | 35.3 / 37.0 | 5,995 / 6,128 |
| 200 | one | main | 1.54 / 1.52 / 1.60 / 1.62 | 8.86 / 6.38 / 8.63 / 7.35 | 107 / 11 / 15 / 84 | 1 / 0 / 0 / 0 | 3.73 / 3.46 / 3.34 / 3.67 | 177.1 / 176.7 / 176.9 / 178.0 | 43.9 / 43.7 / 43.2 / 43.2 | 60.1 / 59.0 / 59.8 / 59.7 | 11,894 / 12,130 / 11,880 / 11,878 |
| 200 | one | head | 1.48 / 1.98 / 1.53 / 1.62 | 7.11 / 8.21 / 10.18 / 9.04 | 10 / 185 / 230 / 218 | 0 / 1 / 1 / 1 | 3.58 / 3.50 / 3.26 / 3.41 | 176.2 / 180.4 / 177.1 / 176.6 | 45.0 / 43.6 / 44.4 / 44.4 | 58.9 / 60.1 / 59.8 / 59.7 | 11,929 / 11,797 / 12,014 / 11,921 |
| 200 | spread | main | 1.37 / 1.33 / 1.44 / 1.47 | 5.49 / 7.27 / 11.40 / 6.98 | 6 / 156 / 131 / 102 | 0 / 1 / 2 / 1 | 3.50 / 3.75 / 3.73 / 3.56 | 177.7 / 178.2 / 178.8 / 178.8 | 45.0 / 43.8 / 43.0 / 44.4 | 58.9 / 62.6 / 58.2 / 59.2 | 11,934 / 11,952 / 12,129 / 12,035 |
| 200 | spread | head | 1.54 / 1.70 / 1.66 / 1.37 | 7.82 / 9.78 / 7.60 / 7.83 | 100 / 317 / 11 / 8 | 1 / 1 / 0 / 0 | 3.60 / 3.53 / 3.47 / 3.31 | 177.7 / 177.9 / 178.0 / 177.9 | 44.7 / 44.3 / 44.1 / 43.9 | 60.4 / 60.5 / 60.0 / 58.7 | 12,062 / 11,931 / 11,946 / 12,069 |

Key to character p99 stays under 12 ms everywhere on both sides, against
the 50 ms bar. At 32 and 100 windows neither side pauses over 100 ms. At
200 windows both sides do, now and then, five times in eight runs each
(each pause one probe out of 300). The daemon there runs at about 178% and
the windows at about 60% of a 4-CPU machine that also runs the model and
the harness, so the machine is full on both sides. Head's two longest
pauses (230 and 317 ms) are longer than main's longest (156 ms). The
change adds nothing to a window after its start but the one `hello` line,
and nothing to the daemon per key, so these are the full machine's, as
main's are. Daemon CPU and RSS, window CPU and RSS, and window start move
within run-to-run spread. The Mac was not measured.

## One selector for `messages` and `follow` (#1161)

`messages` and `follow` take one selector: a bot's name or a GLOB pattern,
`since_ms`/`until_ms`, `from` sender kinds (`person`, `bot`, `client`), and
the cursor, limit and order they had. Sonny's `memory said` was a `bots`
listing, then `turns`, `history_nodes` and `history_items` for every agent;
it is now one paged `messages {bot: "*", from: ["person"], since_ms}` read,
plus history reads only for agents with a reaction or an answer to an ask
among the person's messages. The person's messages are found through a
partial index, `messages_people` (`ON messages(id) WHERE from_bot IS NULL
AND origin IS NULL`), created at open with no schema change, and `sent_ms`
is kept monotone with `id` so a time bound is an id range.

`bench/said_scale.py` seeds a store over stdio, then times `memory said`
with each build and checks that both print the same words (release builds
of the workspace on both sides, one 4-CPU Linux box):

| Agents | Window | `main` | Head |
| --- | --- | ---: | ---: |
| 1,000 | since the last cleanup | 544 ms | 47 ms |
| 1,000 | a day | 533 ms | 48 ms |
| 10,000 | since the last cleanup | 6,752 ms | 326 ms |
| 10,000 | a day | 6,405 ms | 334 ms |

The output is identical on both sides in every row.

### Low end and high end

`bench/ends.py` (the freeze-5 harness), both sides built with `cargo build
--release --workspace --bins`, `main` at d88d3ae against the head at
bc7c4cc, one 4-CPU Linux box. High-end runs are paced (`--pace 0.5`) so both
sides do the same agent work.

Low end, one window and 10 agents (`main` → head):

| Measure | `main` | Head |
| --- | ---: | ---: |
| Window start, s | 0.043 | 0.060 |
| Idle daemon CPU, % / RSS, MiB | 0.05 / 21.2 | 0.0 / 21.2 |
| Idle window CPU, % / RSS, MiB | 0.2 / 25.6 | 0.15 / 25.8 |
| Key to character p50 / p99, ms | 0.46 / 1.18 | 0.41 / 1.09 |
| Turn p50 / p99, ms | 48.2 / 54.1 | 48.0 / 48.5 |

High end, 10,000 stored agents, 30 busy and 8 running code-mode scripts,
windows all in one busy project (`one`) or one folder each (`spread`):

| Windows, layout | Window start p50, ms | Key to character p99, ms | Pauses over 100 ms | Daemon CPU, % | Daemon RSS, MiB | Turns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 32, one | 1002 → 1105 | 5.88 → 5.17 | 0 → 0 | 134.3 → 134.5 | 39.4 → 39.1 | 1410 → 1410 |
| 32, spread | 1133 → 1061 | 3.05 → 2.79 | 0 → 0 | 133.2 → 131.7 | 39.6 → 39.2 | 1410 → 1410 |
| 100, one | 2960 → 3162 | 9.12 → 51.56 | 0 → 1 | 132.9 → 130.5 | 41.9 → 40.8 | 1500 → 1470 |
| 100, spread | 3655 → 3191 | 69.64 → 60.26 | 1 → 2 | 132.9 → 131.0 | 40.2 → 40.4 | 1500 → 1500 |
| 200, one | 6514 → 7268 | 27.12 → 26.15 | 0 → 0 | 153.2 → 154.8 | 46.0 → 46.5 | 1770 → 1770 |
| 200, spread | 5880 → 5933 | 12.86 → 19.55 | 0 → 0 | 154.2 → 154.4 | 44.9 → 43.4 | 1650 → 1710 |

Window start in the `one` layout read slower on the head in the first
runs, so 32 windows in one project ran three more alternating pairs: p50
998 to 1142 ms on `main` and 1051 to 1254 ms on the head, the head faster
in the third pair. The two sides overlap, and nothing a window does at
start changed: its requests are the same on both sides (32 `messages`, 34
`follow`, about 1,800 `bots`), and the exact-bot `messages` query is the
one `main` runs. At 100 windows the 4 CPUs are past full on both sides
(key p99 over 50 ms and pauses over 100 ms on `main` too), so those rows say
more about the box than the change.

A follow of a pattern costs the publisher a GLOB check per pattern that
some session follows, and nothing when none does: the set is empty and the
exact-name and `*` lookups are the ones `main` makes. ASCII names match
byte by byte with no allocation.

The Perf workflow's matched screen (`bench.perf_gate`, GitHub runner, head
15eec87 against main 7de072a): store work per turn is the same and the
gate gave no warnings.

| Measure | Base | Head | Change |
| --- | ---: | ---: | ---: |
| Lone submit CPU, ms | 23.332 | 22.987 | -1.5% |
| Burst submit p99, ms | 2.542 | 2.687 | +5.7% |
| Release to terminal p99, ms | 6.774 | 6.938 | +2.4% |
| Idle RSS, MiB | 17.344 | 17.02 | -1.9% |
| Per idle bot, KiB | 1.826 | 1.684 | -7.8% |
| RSS after a turn each, MiB | 59.596 | 54.242 | -9.0% |
| Daemon CPU per turn, ms | 0.69 | 0.674 | -2.3% |
| Lifecycle CPU, s | 0.34 | 0.315 | -7.4% |
| Lifecycle p95 turn, ms | 573.633 | 576.577 | +0.5% |
| Lifecycle peak RSS, MiB | 26.148 | 26.244 | +0.4% |
| Quiet window CPU, ms/s | 0.77 | 0.765 | -0.6% |

### A sparse pattern's replay

`python -m bench.pattern_replay` seeds 100 projects of 2 agents each
(`p0.a0`, `p0.a1`, ...) with a 200,000-event backlog spread evenly across
them, so each project is 1% of it, then follows from cursor 0 on a fresh
daemon each time while turns run on one agent of each project: one agent
by name, one project (`p0.*`), the 100 projects at once (one connection
each, as 100 windows coming back together), and those 100 narrowed to
`turn_finished`. Rows passed over per event delivered are the store's own
counts: a name's follow reads its bot's rows by index; a pattern's every
row past the cursor (or every row of its kinds). An unrelated agent's
`history_nodes` is read back to back throughout. Release builds, one
4-CPU Linux box.

First the head as measured before this fix: a pattern's pages were every
bot's events, decoded, with the other bots' passed by in the hub.

| Follow | To `follow_live`, s | Rows passed over per event | Daemon CPU, s | Unrelated read p99 / max, ms |
|---|---:|---:|---:|---:|
| one agent by name | 0.02 | 1 | 0.4 | 2.0 / 3.3 |
| one project | 1.34 | 100 | 2.4 | 2.6 / 3.4 |
| 100 projects | 69.3 | 100 | 164.8 | 103.8 / 124.1 |
| 100 projects, one kind | 6.24 | 100 | 15.9 | 84.3 / 119.4 |

A pattern's page is now matched in the store (`bot GLOB` as the page reads
the cursor's range; stable plans keep it a rowid range, never the
`events_bot_cursor` prefix range, which sorts every matching entry for
each page and grows with the square of a large pattern's backlog). The
other bots' rows are still passed over, once, but in SQLite, without being
decoded. Each page also ends at the newest event when it began, and a
short page moves the cursor there, so the switch to live (on the writer)
reads only the events written since, never a pattern's sparse tail:

| Follow | To `follow_live`, s | Rows passed over per event | Daemon CPU, s | Unrelated read p99 / max, ms |
|---|---:|---:|---:|---:|
| one agent by name | 0.02 | 1 | 0.4 | 2.1 / 4.1 |
| one project | 0.05 | 100 | 0.4 | 1.1 / 4.6 |
| 100 projects | 1.58 | 100 | 4.4 | 2.9 / 220.9 |
| 100 projects, one kind | 1.01 | 100 | 3.4 | 1.6 / 212.7 |

Every follower, in every row, received exactly the store's events for its
selector after cursor 0, in order, none missing and none twice, across the
hand-off from replay to live. The single slowest unrelated read waits for
a reader behind the replays' pages; the p99 stays near an idle daemon's.

## Code-mode step writes beside the run loop

A code-mode script's steps froze every window on a slow disk: the service
loop awaited the storage writer for `take_call`, `approve_step`,
`step_result`, `tool_result`, `yield_call` and a client's `answer`, and
listed the calls waiting on a client (`tool_calls`) on the writer's
connection too. Now the loop hands each write to the writer and answers it
when its commit lands, and the connection that sent it reads nothing else
until then, so each connection's order is kept; the write's line keeps its
input credit until then too. Writes are answered in the order they were
sent, whichever connection sent them. `tool_calls` reads on the readers, past the
answers the writer held at its last commit. An `interrupt`, `close`,
`delete`, `pause`, `shutdown` or `stop_process` waits for the writes on their way before it
is taken up, as it did when each was awaited in turn, so no call taken or
step allowed starts after it. `configure`, `interrupt` and a `submit` at
the active limit still write from the loop: each is several steps that
later requests depend on.

All on Linux x86_64 (4 CPUs), 2026-11-18, with release builds made the same
way (`cargo build --release --workspace --bins`): main (ae1bf65) against
the change at 82b1c7f, which is main merged in plus every commit above.
The slow-disk screen ran on `bench/held_reads.py` as committed here, and
the low and high end on `bench/ends.py` at 0920334. The later commits to
either only make a run fail when a worker's request is refused or its
turn does not end completed. `bench/ends.py` scans the process table once
per sample for all windows together and divides CPU by the time actually
measured. It also reads summed PSS beside summed RSS, after
the CPU window, so a window's shared binary pages count once. The Mac was
not measured.

### Slow disk, with scripts running

`bench.held_reads` with `slow_sync.c` (every sync 300 ms), 424 bots, 30
running turns back to back and 8 running code-mode scripts (`--scripts`:
submit, list the call, take it, three steps put to the gates and recorded,
answer), 20 s. Milliseconds, p50 / most.

| Side | `approvals` | `inspect` | `bots` | New connection's `ready` | Turns | Scripts | Loop held |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 2,643 / 3,268 | 2,714 / 3,342 | 2,737 / 3,946 | 2,778 / 3,549 | 146 | 8 | 31.4 s |
| change | 1.3 / 2,411 | 0.8 / 605 | 2.3 / 301 | 0.7 / 2,022 | 262 | 16 | 7.6 s |

On main, `step_result`, `approve_step`, `take_call` and `tool_calls`
alone held the loop for 21.1 s of it. With the change, what still
holds the loop is `resume` (6.4 s: a paused turn going on awaits its claim
inline), `submit` and `settle`; those are left for a later change.

### Low end and high end

Sonny's windows here run with `--no-layout`, so no lead follows the fleet
(`Fleet::start`). These screens measure the daemon's write lane and what
windows see of it. They do not measure how routing scales to many real
lead windows, which is a separate screen.

#### Low end

`bench.ends --end low`: one Sonny window on a folder of 10 agents, three
alternating runs each. Each key's p99 is its worst of 40.

| Side | Window start, ms | Daemon idle CPU % | Daemon RSS / PSS, MiB | Window idle CPU % | Window RSS / PSS, MiB | Key p50 / p99, ms | Turn p50 / p99, ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 54 to 62 | 0 to 0.05 | 20.1 to 21.6 / 18.1 to 19.7 | 0.15 to 0.20 | 25.7 to 26.1 / 15.4 to 15.5 | 0.48 to 0.59 / 1.32 to 2.43 | 48.2 to 49.4 / 51.4 to 57.2 |
| change | 53 to 74 | 0 to 0.05 | 20.9 to 21.7 / 18.9 to 19.7 | 0.20 to 0.25 | 25.4 to 26.0 / 15.1 to 15.6 | 0.44 to 0.58 / 1.47 to 4.83 | 48.1 to 48.2 / 51.7 to 56.5 |

Every key on both sides was under 5 ms, and nothing else moved past
run-to-run spread.

#### High end

`bench.ends --end high --pace 0.5`: 10,000 stored agents, 30 agents
running turns and 8 running scripts, each at most one every 0.5 s so both
sides do the same work. Both sides finished 1,410 turns and 368 to 376
scripts in every run. N windows were open on one busy project (`one`) or
each on its own folder (`spread`), and 300 keys were typed across them.
CPU, requests and loop time are all counted over the same 20 s. CPU is
percent of one core. The windows' RSS and PSS are summed over all of them.

| Windows | Layout | Side | Window start p50, ms | Key p50 / p99 / most, ms | Daemon CPU % | Daemon RSS / PSS, MiB | Windows CPU % | Windows RSS / PSS, GiB | Requests in the 20 s | Daemon CPU % per 1,000 requests | Step writes held the loop, ms |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 1,016 | 1.31 / 3.34 / 9.91 | 131.0 | 39.5 / 37.4 | 108.6 | 2.30 / 1.64 | 168,143 | 0.779 | 1,785 |
| 32 | one | change | 1,110 | 1.33 / 3.55 / 4.69 | 134.4 | 39.7 / 37.6 | 116.6 | 2.19 / 1.53 | 179,892 | 0.747 | 11 |
| 32 | spread | main | 1,047 | 1.24 / 3.29 / 7.47 | 129.2 | 39.5 / 37.4 | 109.4 | 2.18 / 1.53 | 164,392 | 0.786 | 1,823 |
| 32 | spread | change | 1,049 | 1.40 / 3.33 / 4.12 | 134.7 | 40.3 / 38.2 | 116.9 | 2.13 / 1.47 | 181,057 | 0.744 | 11 |
| 100 | one | main | 2,611 | 1.75 / 19.62 / 21.48 | 124.7 | 43.0 / 40.9 | 128.3 | 5.77 / 3.69 | 146,306 | 0.852 | 2,113 |
| 100 | one | change | 2,778 | 1.87 / 8.24 / 24.85 | 129.6 | 42.2 / 40.0 | 132.7 | 6.02 / 3.93 | 148,418 | 0.873 | 12 |
| 100 | spread | main | 2,905 | 1.63 / 8.20 / 50.92 | 124.5 | 41.9 / 40.4 | 125.8 | 6.00 / 3.90 | 136,197 | 0.914 | 2,247 |
| 100 | spread | change | 3,017 | 1.93 / 5.37 / 59.67 | 128.8 | 42.0 / 39.8 | 133.6 | 5.98 / 3.89 | 146,185 | 0.881 | 12 |
| 200 | one | main | 5,561 | 1.88 / 10.98 / 12.09 | 137.4 | 44.5 / 42.3 | 107.9 | 11.54 / 7.33 | 36,610 | 3.753 | 4,029 |
| 200 | one | change | 5,276 | 1.96 / 7.06 / 35.37 | 143.0 | 45.2 / 43.0 | 106.7 | 11.58 / 7.37 | 37,509 | 3.813 | 28 |
| 200 | spread | main | 5,595 | 1.77 / 9.89 / 11.19 | 138.9 | 45.0 / 42.8 | 105.2 | 11.62 / 7.42 | 36,970 | 3.757 | 4,274 |
| 200 | spread | change | 5,342 | 1.94 / 7.75 / 8.91 | 143.7 | 45.4 / 43.2 | 103.0 | 11.68 / 7.47 | 38,639 | 3.719 | 23 |

Every row is under 50 ms at p99, and no key went over 100 ms. The step
writes held the loop for 1.8 to 4.3 s of the 20 on main and 11 to 28 ms
with the change.

The daemon used 3.4 to 5.6 points more of a core and served 1 to 10% more
requests. The windows' reads no longer wait behind a step write, so the
windows ask again sooner. Their own CPU rose 4.4 to 8.0 points up to 100
windows and fell 1 to 2 at 200. Per request served, the change ranged from
5.3% below main to 2.5% above. With no windows, the same paced scripts and
turns cost the change less: 20.5, 21.2 and 19.8% of a core against main's
21.6, 22.2 and 21.9 (three alternating 20 s runs on a0f574f). Window start
moved by up to 9% in either direction. Memory is the same: summed window
PSS is about two thirds of summed RSS on both sides, roughly 37 MiB a
window at 200.

Build both sides the same way: a daemon built with `--bin agent` alone
links different features than one built with `--workspace --bins`, and its
CPU is not comparable.

### Hot-path screens

The CI Perf job (`bench/perf_gate.py`, Ubuntu 24.04 runner, 2026-11-18)
on 15b6c0e against its base, both screened alternately. Store jobs per
turn are 6.001 on both sides in every footprint run, and the gate passed.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 0.35 | 0.345 | -1.4% |
| lifecycle | p95 turn, ms | 575.481 | 575.395 | -0.0% |
| lifecycle | peak RSS, MiB | 26.281 | 26.346 | +0.2% |
| completion | release to terminal p99, ms | 6.602 | 7.004 | +6.1% |
| admission | lone submit CPU, ms | 24.769 | 24.608 | -0.6% |
| admission | burst submit p99, ms | 2.61 | 2.739 | +5.0% |
| footprint | idle RSS, MiB | 17.205 | 17.293 | +0.5% |
| footprint | per idle bot, KiB | 1.89 | 1.628 | -13.9% |
| footprint | RSS after a turn each, MiB | 57.826 | 57.41 | -0.7% |
| footprint | CPU per turn, ms | 0.729 | 0.725 | -0.5% |

The two p99 rises are under the gate's 15% warning line. None of these
screens sends the client writes this change moves.

## A live event encoded once for all its followers

Before, the hub cloned a live event's JSON value for each session that
followed its bot and encoded it again for each one, and the firehose sent
another copy of each. Now the event is encoded when its first follower
takes it, and every later follower queues the same bytes, each charged
their cost against its own 2 MiB budget, so a follower that falls behind
is still closed as before. An event nobody follows is never encoded. On
the client, the reader reads only a line's `id` to route it and builds a
notification once, when the window takes it, where it built it twice.

`bench/fan_out.py`: one bot takes streaming turns back to back against
`bench.streaming_model` (200 tokens, each its own `text_delta`, as fast as
the model sends them), and N socket sessions follow that bot and read
everything. `--slow` adds one more follower that never reads. Each count
gets its own daemon; 2 s warm-up, 10 s measured, two runs a side, 4-CPU
Linux, release builds of main `ae1bf65` and the change. "Run loop" is the
daemon's CPU outside its store threads, per event published.

| Followers | Side | Turns/s | Events/s | Run loop µs/event | Run loop % | Each follower, lines/s |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 0 | main | 86.1 / 87.1 | 17,561 / 17,788 | 14.75 / 15.07 | 25.9 / 26.8 | — |
| 0 | head | 86.4 / 88.9 | 17,625 / 18,135 | 14.81 / 14.61 | 26.1 / 26.5 | — |
| 1 | main | 94.0 / 94.0 | 19,175 / 19,174 | 14.29 / 14.24 | 27.4 / 27.3 | 19,175 / 19,174 |
| 1 | head | 94.8 / 94.0 | 19,359 / 19,175 | 14.00 / 14.45 | 27.1 / 27.7 | 19,359 / 19,172 |
| 32 | main | 53.4 / 52.5 | 10,875 / 10,710 | 67.39 / 68.44 | 73.3 / 73.3 | 10,873 / 10,710 |
| 32 | head | 61.7 / 62.7 | 12,599 / 12,800 | 52.94 / 52.42 | 66.7 / 67.1 | 12,593 / 12,795 |
| 200 | main | 12.4 / 12.1 | 2,514 / 2,470 | 381.0 / 389.4 | 95.8 / 96.2 | 2,513 / 2,469 |
| 200 | head | 16.0 / 16.2 | 3,256 / 3,305 | 289.6 / 284.1 | 94.3 / 93.9 | 3,255 / 3,304 |
| 32 + slow | main | 57.9 / 57.7 | 11,809 / 11,778 | 60.29 / 60.11 | 71.2 / 70.8 | 11,806 / 11,775 |
| 32 + slow | head | 70.5 / 64.6 | 14,396 / 13,178 | 43.00 / 49.77 | 61.9 / 65.6 | 14,391 / 13,177 |

With no follower and with one, nothing moves beyond run-to-run spread:
the one encoding a single follower costs is the one it cost before. At
32 followers the run loop spends 22% less per event and the bot streams
18% faster; at 200, 25% less and 31% faster. The run loop is the
bottleneck there on both sides (94 to 96%), so the saving goes into
throughput. What is left per follower, about 1.4 µs, is its own queue,
the wake of its writer and the write to its socket. In every run with a
slow follower the daemon closed it and every fast follower received every
event (minimum and maximum lines per follower agree).

`bench/ends.py` (from #1163), with Sonny built from each side, since the
client's reader changed too. Low end: one window on 10 agents, five runs a
side. High end: 10,000 stored agents, 30 busy and 8 running scripts, one
run a side at each size.

| Low end | main | head |
| --- | ---: | ---: |
| Window start, ms | 42 / 52 | 46 / 74 |
| Idle window CPU, % | 0.1 to 0.2 | 0.1 to 0.15 |
| Idle window RSS, MiB | 25.4 to 25.8 | 25.3 to 25.9 |
| Key to character p99, ms | 0.88 to 1.16 | 0.79 to 1.11 |
| Turn p50, ms | 47.7 to 48.1 | 48.0 to 48.1 |

| Windows | Layout | Side | Key p50, ms | Key p99, ms | Key max, ms | Window start p50, ms | Daemon CPU, % | Daemon RSS, MiB | Windows CPU, % | Windows RSS, MiB | Turns |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 1.14 | 5.43 | 21.4 | 800 | 136.4 | 38.7 | 27.3 | 2,180 | 8,601 |
| 32 | one | head | 1.14 | 11.25 | 22.7 | 699 | 132.6 | 40.2 | 28.6 | 2,173 | 8,343 |
| 32 | spread | main | 1.04 | 5.39 | 5.7 | 754 | 134.5 | 39.4 | 26.1 | 2,189 | 8,682 |
| 32 | spread | head | 1.09 | 6.38 | 7.9 | 815 | 134.6 | 39.5 | 27.4 | 2,184 | 8,437 |
| 100 | one | main | 1.79 | 11.83 | 21.3 | 2,088 | 141.7 | 40.2 | 39.4 | 6,123 | 8,879 |
| 100 | one | head | 1.61 | 10.46 | 19.0 | 2,091 | 141.6 | 41.9 | 38.6 | 6,153 | 9,142 |

No pause over 100 ms on either side. Key to character stays far under the
50 ms bar, and every other column moves within run-to-run spread. Head's
11.25 ms p99 at 32 windows in one folder did not come back: two more runs
a side there read 6.27 and 6.14 ms on head, 7.20 and 9.01 ms on main. These
windows follow many agents, each with few followers, so the encoding saved
here is small; the fan-out table above is where it shows. The idle daemon
read about 2 MiB more on head in every low-end run (18.4 to 19.6 against
20.6 to 21.9 MiB). That is the binary's file pages, not memory the daemon
holds: an idle daemon's anonymous memory is 2,052 KiB on both, and a fresh
copy of main's binary reads the same RSS as head's (17.5 to 17.7 MiB idle,
no window), as the binary just copied has more of itself in the page
cache. The Mac was not measured.

The Perf workflow's screens (`bench/perf_gate.py`), run here the way it
runs them, on the same builds: admission and completion six rounds a side
(three with main first, three with head first), footprint two, lifecycle
and Sonny's screen three. Store work per turn is the same on both sides:
no count moved.

| Bench | Measure | main | head |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 31.4 | 33.5 |
| admission | burst submit p99, ms | 4.49 | 4.48 |
| completion | release to terminal p99, ms | 10.32 | 10.80 |
| footprint | idle RSS, MiB | 17.11 | 17.07 |
| footprint | per idle bot, KiB | 1.59 | 1.77 |
| footprint | RSS after a turn each, MiB | 35.03 | 33.35 |
| footprint | CPU per turn, ms | 0.817 | 0.813 |
| lifecycle | CPU, s | 0.52 | 0.54 |
| lifecycle | p95 turn, ms | 582.7 | 581.6 |
| lifecycle | peak RSS, MiB | 26.02 | 25.98 |
| sonny | lookout CPU per 1k deltas at 10x10 / 10x100 / 100x10, ms | 7.5 / 4.12 / 6.38 | 6.25 / 4.12 / 6.5 |
| sonny | quiet window CPU, ms/s | 1.16 | 1.55 |
| sonny | sky replay CPU per 1k lines, ms | 9.9 | 9.9 |

The gate warns on none of them: every head range overlaps main's. Order
moves the burst and completion numbers more than the change does. With
main run first, head's burst p99 and completion p99 read 13% and 12%
higher; with head first, 10% lower and 2% lower. Lone submit CPU varies
from 30.2 to 36.9 ms between main's own rounds, and head's six round
medians (31.1 to 35.9 ms) fall inside that. The quiet window's CPU is one
10 ms clock tick over its 26 s: 30 ms in each of main's three runs, 30 ms
in one of head's and 40 ms in two.

## A ramp's line indexed, and retained streams packed before the writer (#1168)

2026-11-18, Linux x86_64 cloud VM, 4 CPUs. Main is `ae1bf65` (#1149) and
head is this change on it, both local release builds of the daemon (Sonny
is the same build for both). Main and head alternate on the same machine
with nothing else running.

**The ramp's line.** A provider ramp's parked turns and kept places were a
`VecDeque` and a `Vec` searched end to end on every join, return, admission
and give-up, so a 429 storm parking N turns cost N² comparisons under the
pool's lock. They are now a `Line`: the order turns came in and an index by
turn id. The operations themselves, release, best of 7: N turns park, each
comes back once before it is woken, then places free one at a time and each
woken turn is admitted.

| Turns parked | Main | Head |
| ---: | ---: | ---: |
| 10 | 0.93 µs | 1.41 µs |
| 200 | 84 µs | 23 µs |
| 2,000 | 7.2 ms | 0.24 ms |
| 10,000 | 256 ms | 1.27 ms |

At 10 turns the index costs about half a microsecond for the whole storm,
once per refusal. A pool that never ramps runs none of this.

**Packing before the writer.** `artifact::put` compressed each retained
stream (up to 1 MiB of LZ4) on the store's one writer. Now each outcome is
packed on a blocking thread before it is submitted, and `put` only inserts.
A store-level screen (a scratch test, not committed: `Store::open`, then 196
rounds of N 1 MiB build-log streams finishing as `process_finish`, each
round with one small write, a `process_start`, submitted just after them,
as another bot's turn would be; head packs as the daemon now does):

| 1 MiB streams queued | Main small write p50 / p90 | Head small write p50 / p90 |
| ---: | ---: | ---: |
| 0 | 0.47 / 0.62 ms | 0.40 / 0.65 ms |
| 1 | 2.49 / 3.01 ms | 0.40 / 0.66 ms |
| 2 | 4.51 / 15.94 ms | 0.67 / 0.94 ms |
| 4 | 8.40 / 20.01 ms | 4.50 / 15.20 ms |
| 8 | 15.70 / 31.86 ms | 8.00 / 20.04 ms |

With up to two streams finishing at once, the small write no longer waits
on their compression. From four, the packing threads fill the 4-CPU machine
and the writer and runtime wait for CPU instead; with the eight streams
packed beforehand (no packing at all during the round) the small write's
p50 is still 7.05 ms, which is inserting them, not compressing them.

`bench/storage_artifacts.py` (8 shell bots writing 1 MiB beside 8 ordinary
bots, four pairs per fixture) moved within its spread: varied-text ordinary
turn p99 67.7 to 72.3 ms on main against 64.9 to 69.2 ms on head, the
entropy fixture (which does not compress, so neither side packs it)
unchanged, and daemon CPU 1.41 to 1.64 s a run on both. Its transcript check needs `wall_time_ms` left out of the
hash now that shell results carry it; that was done locally for this run.

**Low end and high end** (`bench.ends`, from the step-writes change). The
synthetic model refuses nothing and these turns retain no stream, so the
changed code does not run; these check that nothing else moved.

Low end: one window on a folder of 10 agents, three runs each. Ranges are
the runs; the median is in parentheses.

| Measure | Main | Head |
| --- | ---: | ---: |
| Window start, s | 0.052 to 0.075 (0.053) | 0.047 to 0.072 (0.057) |
| Idle daemon CPU, % | 0.0 to 0.05 (0.0) | 0.0 to 0.0 (0.0) |
| Idle daemon RSS, MiB | 21.1 to 21.8 (21.5) | 20.5 to 21.8 (21.8) |
| Idle window CPU, % | 0.2 to 0.25 (0.2) | 0.2 to 0.2 (0.2) |
| Idle window RSS, MiB | 25.5 to 26.2 (25.7) | 25.5 to 25.9 (25.8) |
| Key to character p50, ms | 0.46 to 0.61 (0.48) | 0.4 to 0.8 (0.41) |
| Key to character p99, ms | 1.43 to 3.36 (2.56) | 1.12 to 1.46 (1.29) |
| Key pauses over 100 ms | 0 to 0 (0) | 0 to 0 (0) |
| Turn p50, ms | 48.0 to 48.43 (48.28) | 47.95 to 48.11 (48.01) |
| Turn p99, ms | 51.14 to 56.05 (55.87) | 50.95 to 52.94 (51.64) |

High end: 10,000 stored agents, 30 agents running turns back to back and 8
running code-mode scripts. Each cell lists the runs. At 100 windows a third
row runs main again in place of head, for the spread of main against itself.

| Windows | Layout | Side | Key p50, ms | Key p99, ms | Key max, ms | Pauses over 100 ms | Window start p50, s | Daemon CPU, % | Daemon RSS, MiB | Windows CPU, % | Windows RSS, MiB |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 1.31 / 1.26 | 9.4 / 6.46 | 13 / 8 | 0 / 0 | 0.89 / 0.93 | 132.6 / 132.9 | 40.1 / 40.9 | 27.6 / 27.2 | 2,282 / 2,274 |
| 32 | one | head | 1.28 / 1.17 | 8.37 / 7.92 | 12 / 12 | 0 / 0 | 1.03 / 1.0 | 132.4 / 132.7 | 40.7 / 40.6 | 27.6 / 26.9 | 2,272 / 2,248 |
| 100 | spread | main | 1.56 / 1.72 / 1.77 / 1.71 | 25.63 / 11.34 / 16.4 / 13.03 | 63 / 110 / 83 / 99 | 0 / 1 / 0 / 0 | 2.36 / 2.65 / 2.27 / 2.41 | 130.5 / 131.4 / 132.5 / 132.3 | 42.5 / 42.2 / 42.2 / 43.4 | 39.7 / 40.0 / 38.6 / 39.7 | 6,174 / 6,262 / 6,037 / 6,183 |
| 100 | spread | head | 1.66 / 1.68 / 1.58 / 2.27 | 47.09 / 13.59 / 23.1 / 22.56 | 127 / 76 / 117 / 105 | 1 / 0 / 1 / 1 | 2.84 / 2.6 / 2.33 / 2.38 | 131.3 / 131.9 / 132.0 / 130.9 | 42.4 / 41.2 / 42.2 / 42.2 | 40.3 / 39.3 / 38.3 / 39.7 | 6,168 / 6,033 / 6,142 / 6,052 |
| 100 | spread | main, again | 1.81 / 1.71 / 1.58 / 1.38 | 14.79 / 9.04 / 44.98 / 13.56 | 55 / 142 / 60 / 18 | 0 / 1 / 0 / 0 | 2.35 / 2.31 / 2.43 / 2.28 | 131.7 / 131.4 / 137.1 / 133.0 | 42.1 / 43.1 / 42.6 / 40.7 | 39.4 / 38.9 / 42.3 / 41.0 | 5,967 / 6,149 / 6,326 / 5,592 |
| 200 | spread | main | 1.6 / 1.9 | 140.37 / 8.27 | 319 / 9 | 3 / 0 | 4.53 / 4.85 | 146.9 / 144.2 | 45.6 / 45.6 | 57.6 / 61.2 | 11,802 / 11,879 |
| 200 | spread | head | 1.75 / 1.96 | 14.46 / 11.57 | 21 / 18 | 0 / 0 | 4.72 / 4.64 | 144.0 / 144.6 | 46.2 / 45.5 | 62.0 / 61.6 | 11,849 / 12,050 |

Key p99 at 100 windows runs 13.6 to 47.1 ms on head and 9.0 to 45.0 ms on
main against itself; the pauses (one probe in 300) come on both, on a
machine the daemon (about 131%) and the windows fill. Daemon CPU and RSS,
window CPU and RSS, and window start move within run-to-run spread. The
Mac was not measured.

Matched screen from the CI Perf job (`bench/perf_gate.py`), main against
head `6e286b0`, release build, synthetic model, the CI runner:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 24.238 ms | 24.577 ms | +1.4% |
| `bench.admission_burst` | Burst submit p99 | 2.583 ms | 2.717 ms | +5.2% |
| `bench.completion_burst` | Release to terminal p99 | 6.811 ms | 6.883 ms | +1.1% |
| `bench.footprint` | Idle RSS | 17.154 MiB | 17.207 MiB | +0.3% |
| `bench.footprint` | Per idle bot | 1.732 KiB | 1.82 KiB | +5.1% |
| `bench.footprint` | RSS after a turn each | 54.342 MiB | 55.338 MiB | +1.8% |
| `bench.footprint` | CPU per turn | 0.711 ms | 0.71 ms | -0.2% |
| `bench.lifecycle` | Daemon CPU | 0.34 s | 0.345 s | +1.5% |
| `bench.lifecycle` | Turn p95 | 575.077 ms | 574.706 ms | -0.1% |
| `bench.lifecycle` | Peak RSS | 26.461 MiB | 26.258 MiB | -0.8% |

Store jobs a turn are unchanged on every screen (the gate fails on any
increase, and it passed); the rest is within the runner's spread. The
per-idle-bot row is 0.09 KiB; an idle bot holds nothing this change adds.

## Sonny's keys never wait on the daemon (freeze cause 3)

Sonny's window loop awaited the daemon: the reads an event needed before it
was drawn, a submit, an answer, an older page, and the reads it repeats every
few seconds. While the daemon was slow, a key waited for all of it. Now those
run beside the loop and come back to it in order, as Codex's TUI sends ops and
hears back as events.

The acceptance test, `sonny/src/key_loop_test.rs`, holds every daemon answer
5 s while an agent streams, then types a known string with a backspace and a
wheel notch every few keys, sends it, and types on. It times each key to the
first frame whose composer shows it.

| Build | p50 | p99 |
| --- | ---: | ---: |
| main | 9.25 s | 9.8 s |
| this change (debug build) | 1.3 ms | 6.7 ms |

The message shows within 100 ms of Enter, the older page and the reply land
in order once the daemon answers, and the submit carries what was typed.

Both ends against main at ef34245, `bench/ends.py` from the step-writes
change, one daemon binary for both sides (Sonny's change bumps no protocol):

Low end: one window on a folder of 10 agents, 4-CPU Linux.

| Build | Window start | Idle window CPU | Idle window RSS | Idle daemon CPU | Idle daemon RSS | Key p50 | Key p99 | Turn p50 | Turn p99 |
|---|---|---|---|---|---|---|---|---|---|
| main | 47 ms | 0.15% | 22.2 MiB | 0.00% | 19.8 MiB | 0.41 ms | 1.14 ms | 46.6 ms | 50.1 ms |
| this PR | 50 ms | 0.15% | 26.2 MiB | 0.00% | 19.1 MiB | 0.66 ms | 1.20 ms | 47.5 ms | 50.1 ms |

High end: 10,000 stored agents, 30 agents running turns back to back and 8 running code-mode scripts, 4-CPU Linux.

| Windows | Layout | Build | Key p50 | Key p99 | Key max | Pauses over 100 ms | Window start p50 | Daemon CPU | Windows CPU | Windows RSS | Turns done in 20 s |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 32 | one project | main | 1.1 ms | 5.8 ms | 11.2 ms | 0 | 1.06 s | 139% | 27% | 2,292 MiB | 8,453 |
| 32 | one project | this PR | 0.9 ms | 9.6 ms | 10.0 ms | 0 | 0.82 s | 138% | 26% | 2,184 MiB | 8,809 |
| 32 | spread | main | 1.1 ms | 6.9 ms | 9.1 ms | 0 | 0.94 s | 137% | 26% | 2,247 MiB | 8,402 |
| 32 | spread | this PR | 0.9 ms | 4.4 ms | 5.5 ms | 0 | 0.84 s | 139% | 25% | 2,198 MiB | 8,874 |
| 100 | one project | main | 1.6 ms | 21.2 ms | 62.7 ms | 0 | 2.49 s | 144% | 37% | 6,090 MiB | 9,060 |
| 100 | one project | this PR | 1.2 ms | 5.7 ms | 8.3 ms | 0 | 1.98 s | 146% | 36% | 6,082 MiB | 9,363 |
| 100 | spread | main | 1.3 ms | 7.4 ms | 30.4 ms | 0 | 2.42 s | 144% | 36% | 5,885 MiB | 9,060 |
| 100 | spread | this PR | 1.2 ms | 6.0 ms | 6.4 ms | 0 | 2.23 s | 144% | 37% | 6,058 MiB | 9,174 |
| 200 | one project | main | 1.5 ms | 10.4 ms | 22.6 ms | 0 | 4.69 s | 173% | 60% | 12,522 MiB | 8,839 |
| 200 | one project | this PR | 1.4 ms | 14.9 ms | 18.4 ms | 0 | 4.18 s | 170% | 61% | 11,909 MiB | 8,606 |
| 200 | spread | main | 1.7 ms | 13.6 ms | 108.5 ms | 1 | 4.64 s | 183% | 59% | 11,243 MiB | 9,119 |
| 200 | spread | this PR | 1.4 ms | 6.7 ms | 13.3 ms | 0 | 4.16 s | 181% | 59% | 11,681 MiB | 9,060 |

At idle the window's own memory is the same: anonymous 4.4 to 4.6 MiB on main
and 4.5 to 4.7 MiB here (`smaps_rollup`, two runs each). The rest of the RSS
above is the binary's clean pages, 18.2 to 18.6 MiB mapped on main against
22.2 MiB here, which every window of the same build shares. Over nine idle
runs the window's RSS was 22.2 to 25.9 MiB on main and 23.9 to 26.3 MiB here,
and its CPU 0.15 to 0.18% on main and 0.15 to 0.20% here. Before the change
that let a read changing nothing wait for the next look round, a count of the
background reads woke an idle window every 10 s: 0.24% against 0.16%.

At the high end the windows' total RSS moved within main's own spread between
runs (11,243 to 12,522 MiB at 200 windows); window CPU and turns done are the
same. Main had one key over 100 ms at 200 windows spread here and three
(p99 150 ms) at 200 in one project in an earlier round; this change had none
in any round.

Still read before showing: a card's first read when it opens (`/status`,
`/usage`, `/audit`, `/context`), `/switch`, `/new` and a side chat, listing
agents, a fold opened on items not yet read, a react click on a reply too old
to be kept, and a reconnect's catching up.

## Close by a selector (#1181)

`close` takes a pattern or up to 256 names and closes them in one store
job; every close stops the turn its bot runs. Main is 3cb71ec, and the
change is the same base with bulk close on it, both built with
`--workspace --bins` on the 4-CPU Linux container.

### Closing 1,000 agents

A copy of the 10,000-agent store, a fresh daemon each run, 1,000 idle
agents closed. One at a time (`close {bot}`), the per-close time is the
store write either way. By `names`, four requests close all of them:

| Side | How | 1,000 closes, ms (two runs) |
| --- | --- | ---: |
| main | one `close` a name | 886, 569 |
| change | one `close` a name | 741, 809 |
| change | `close {names}`, 256 a request | 12, 15 |

### Low end and high end

`bench.ends`, as in the step writes section above. Neither end calls
`close`; these rows check that nothing else moved.

#### Low end

One window on a folder of 10 agents, three alternating runs each:

| Side | Window start, ms | Daemon idle CPU % | Daemon RSS / PSS, MiB | Window idle CPU % | Window RSS / PSS, MiB | Key p50 / p99, ms | Turn p50 / p99, ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 61 to 96 | 0 to 0.05 | 20.1 / 18.0 to 18.1 | 0.15 to 0.20 | 22.4 to 22.7 / 14.5 to 14.6 | 0.45 to 0.65 / 0.93 to 2.42 | 48.1 to 48.2 / 51.4 to 54.9 |
| change | 71 to 421 | 0 to 0.05 | 19.1 to 20.6 / 17.0 to 18.6 | 0.15 to 0.25 | 21.7 to 22.8 / 14.1 to 14.4 | 0.32 to 0.53 / 1.19 to 6.97 | 48.3 to 48.7 / 51.8 to 68.0 |

The change's two slow figures, a 421 ms start and a 68 ms turn, came in its
first run, which was the first after a build, and they did not come again.
Every key on both sides was under 10 ms.

#### High end

10,000 stored agents, 30 running turns and 8 running scripts at most one
every 0.5 s, N windows on one busy project. Both sides finished 1,410
turns and 369 to 376 scripts. The figures are over 20 s, with CPU as a
percent of one core and the windows summed:

| Windows | Side | Window start p50, ms | Key p50 / p99 / most, ms | Daemon CPU % | Daemon RSS / PSS, MiB | Windows CPU % | Windows RSS / PSS, GiB | Requests |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | main | 3,168 | 1.46 / 18.0 / 76.0 | 133.9 | 40.7 / 38.7 | 121.4 | 5.58 / 3.79 | 145,160 |
| 100 | change | 3,344 | 1.48 / 9.0 / 50.9 | 133.0 | 39.6 / 37.6 | 122.1 | 5.69 / 3.92 | 148,292 |
| 200 | main | 5,549 | 1.78 / 9.5 / 27.4 | 138.5 | 44.8 / 42.6 | 111.7 | 10.95 / 7.36 | 33,577 |
| 200 | change | 5,968 | 1.93 / 12.5 / 15.7 | 138.5 | 44.8 / 42.5 | 112.4 | 11.15 / 7.59 | 33,563 |

Daemon and window CPU are within 1 point at both sizes, and memory is
within 2%. Window start runs 6 to 8% slower on the change and key p99
moves both ways, all within the spread runs of main against itself show
in the sections above.

## A Sonny window waits for keys without waking

A window read keys on a thread of its own that asked the terminal every 50 ms
whether a key had come, so that it could end with the window: 20 wakeups a
second in every window, idle or not, 4,000 a second for 200 windows. It now
reads as Codex's TUI does, through crossterm's event stream: its reader
blocks until the terminal says something, and the window letting go of it
wakes the read to end it.

Measured with `bench/ends.py` and its wakeups column (added here): the times any thread of the window's processes was put on a CPU
(the third field of each thread's `schedstat`), per second. One daemon
binary for every build, 4-CPU Linux. "Before" is the key-loop change (#1166)
this builds on; "current thread" is this change with the window's runtime on
one thread, tried and left out (below).

Low end: one idle window on a folder of 10 agents.

| Build | Window start | Idle window wakeups/s | Idle window CPU | Idle window RSS | Key p50 | Key p99 | Turn p50 |
|---|---:|---:|---:|---:|---:|---:|---:|
| before | 46 ms | 26.6 | 0.20% | 25.8 MiB | 0.49 ms | 0.97 ms | 45.1 ms |
| this change | 48 ms | 6.6 | 0.05% | 26.1 MiB | 0.35 ms | 1.14 ms | 47.8 ms |
| this change, again | 41 ms | 6.7 | 0.05% | 26.1 MiB | 0.41 ms | 1.20 ms | 47.6 ms |
| current thread | 45 ms | 4.0 | 0.05% | 25.5 MiB | 0.37 ms | 1.21 ms | 44.6 ms |

Again against the key-loop change at 15e5b6d (main merged in, its 3 s
reads applied at the look round rather than waking the window), with
`bench/ends.py`'s own wakeups column, each build twice:

| Build | Idle window wakeups/s | Idle window CPU | Idle window RSS | Key p99 | Turn p50 |
|---|---:|---:|---:|---:|---:|
| before | 26.6, 26.5 | 0.15%, 0.15% | 26.1 MiB | 1.08, 3.53 ms | 47.8, 46.0 ms |
| this change | 6.6, 6.7 | 0.05%, 0.05% | 25.7, 26.0 MiB | 1.58, 1.08 ms | 47.7, 47.5 ms |

And 200 windows in one project under the high end's load, against 15e5b6d:

| Build | Windows wakeups/s | Windows CPU | Windows RSS | Daemon CPU | Key p50 | Key p99 | Key max | Pauses over 100 ms | Turns in 20 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| before | 16,867 | 65.9% | 11,910 MiB | 174% | 1.46 ms | 6.5 ms | 7.4 ms | 0 | 7,636 |
| this change | 13,203 | 61.5% | 11,866 MiB | 177% | 1.52 ms | 6.6 ms | 8.0 ms | 0 | 7,792 |

What an idle window still wakes for, from `strace` over 10 s: its look
round once a second (its clocks, the reactions and config files it reads),
which wakes the runtime's timer twice (the timer wheel's coarse slot, then
the tick), a worker it hands a job to, and the reads it repeats every 3 s.

High end: 10,000 stored agents, every window in one project, 30 agents
running turns back to back and 8 running code-mode scripts, measured over
the same 20 s as the keys.

| Windows | Build | Windows wakeups/s | Windows CPU | Windows RSS | Daemon CPU | Key p50 | Key p99 | Key max | Pauses over 100 ms | Window start p50 | Turns in 20 s |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | before | 10,834 | 25.5% | 2,152 MiB | 139% | 1.01 ms | 6.3 ms | 8.5 ms | 0 | 0.70 s | 8,763 |
| 32 | this change | 10,343 | 25.2% | 2,123 MiB | 138% | 1.08 ms | 5.3 ms | 5.4 ms | 0 | 0.77 s | 8,792 |
| 32 | current thread | 8,200 | 21.9% | 2,198 MiB | 141% | 1.05 ms | 5.8 ms | 17.6 ms | 0 | 0.68 s | 8,799 |
| 100 | before | 14,467 | 35.7% | 6,144 MiB | 146% | 1.37 ms | 7.4 ms | 12.3 ms | 0 | 1.81 s | 9,313 |
| 100 | this change | 12,291 | 34.0% | 6,169 MiB | 145% | 1.52 ms | 7.5 ms | 18.6 ms | 0 | 1.92 s | 9,279 |
| 100 | current thread | 8,930 | 30.1% | 6,559 MiB | 145% | 1.34 ms | 7.3 ms | 30.7 ms | 0 | 1.70 s | 9,221 |
| 200 | before | 15,423 | 59.1% | 11,890 MiB | 180% | 1.81 ms | 8.5 ms | 19.6 ms | 0 | 3.56 s | 8,808 |
| 200 | this change | 10,763 | 53.9% | 12,006 MiB | 183% | 1.84 ms | 9.0 ms | 10.2 ms | 0 | 3.76 s | 8,864 |
| 200 | current thread | 6,693 | 54.3% | 13,090 MiB | 176% | 1.77 ms | 9.2 ms | 13.7 ms | 0 | 3.38 s | 8,605 |

200 windows spread, each its own project, the same load (the first two
runs of each were taken while the machine compiled, so run again; this
change twice):

| Build | Windows wakeups/s | Windows CPU | Windows RSS | Daemon CPU | Key p50 | Key p99 | Key max | Pauses over 100 ms | Window start p50 | Turns in 20 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| before | 15,423 | 59.4% | 11,971 MiB | 181% | 1.88 ms | 13.2 ms | 24.4 ms | 0 | 4.03 s | 8,847 |
| this change | 10,745 | 54.4% | 11,907 MiB | 178% | 1.83 ms | 9.0 ms | 15.8 ms | 0 | 3.50 s | 8,769 |
| this change, again | 10,916 | 54.0% | 11,872 MiB | 182% | 1.70 ms | 8.3 ms | 11.7 ms | 0 | 3.66 s | 8,857 |

Every key stays under 10 ms at p99 with this change and none pauses over
100 ms.

The window's runtime on one thread cuts its wakeups further (4.0 a second
idle, 38% fewer than two workers at 200 busy windows) and keeps keys as
fast, but each window grows: about 5.5 MiB more at 200 busy windows (13,090
against 12,006 MiB), 3.9 MiB at 100, while the window's own reads and the
connection's reader share the one thread with drawing. The windows stay on
two workers until what a window takes in has a bound of its own.

After the busy agents stop, the windows of a busy project keep reading: 30 s
later, 100 windows still sent the daemon about 11,500 `inspect` requests a
second (230,000 in 20 s, against 34,000 while the turns ran), with their
CPU at about 130%. Main at ae1bf65 does the same (220,000), so it is not the
key loop's; it is the repeated reads of the project's tasks, measured here
and left for that work.

## A parked turn's claim beside the run loop

A parked turn going on (store op `resume`: check the turn, claim it, drop
its lapse) no longer holds the run loop while the claim commits. The claim
goes to the store from its own task (`writes::Ordered`, as #1163's writes
do) and holds a slot meanwhile; its turn starts as the claim lands, in the
order claimed. A claim that landed starts its turn before the loop takes up
an admission, a turn's end or the next ready turn. Reads, recorded writes
and `wait` go on while claims are on their way; a request for one bot waits
only for that bot's claims; a request that ends or holds turns, one that
names no one bot, and the loop's timers wait for every claim on its way.

All on Linux x86_64 (4 CPUs), 2026-11-18, release builds made the same way
(`cargo build --release --workspace --bins`): main (a7a5e69) against the
change at bfcf0ba. Main commits merged in after it do not touch the claim
path. The Mac was not measured.

### Slow disk, with scripts running

`bench.held_reads` with `slow_sync.c` (every sync 300 ms), 424 bots, 30
running turns back to back and 8 running code-mode scripts, 20 s, three
alternating runs each. Milliseconds, p50 / most. `stats` now reports how
long each landed write and claim waited for the loop to take it up.

| Side | `approvals` | `inspect` | `bots` | New connection's `ready` | Turns | `resume` held the loop | Loop held in all | Claims landed / waited at most | Writes landed / waited at most |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 1.1 / 1,202 | 0.6 / 907 | 2.0 / 2,120 | 0.7 / 2,904 | 217 | 6.3 s | 7.0 s | not reported | not reported |
| main | 0.9 / 2,396 | 0.5 / 9.8 | 1.6 / 300 | 0.6 / 1,635 | 253 | 6.7 s | 7.9 s | not reported | not reported |
| main | 1.2 / 2,067 | 0.5 / 3.9 | 1.8 / 2.9 | 0.7 / 1,301 | 255 | 5.8 s | 6.3 s | not reported | not reported |
| change | 1.2 / 4.4 | 0.5 / 3.3 | 1.9 / 299 | 0.7 / 597 | 270 | 0 | 1.0 s | 16 / 2 ms | 128 / 3 ms |
| change | 1.1 / 301 | 0.5 / 3.1 | 1.7 / 3.0 | 0.7 / 597 | 264 | 0 | 1.0 s | 16 / 2 ms | 128 / 3 ms |
| change | 1.0 / 5.3 | 0.5 / 2.8 | 1.6 / 9.3 | 0.6 / 499 | 270 | 0 | 0.5 s | 16 / 1 ms | 128 / 2 ms |

Every script finished on both sides (16 per run). What still holds the loop
is `settle` (a request answering admissions queued before it), about 0.6 s.
A landed claim or write waited at most 3 ms behind an older one.

### Low end

`bench.ends --end low`: one Sonny window on a folder of 10 agents, three
alternating runs each.

| Side | Window start, ms | Daemon idle CPU % | Daemon RSS / PSS, MiB | Window idle CPU % | Window RSS / PSS, MiB | Key p50 / p99, ms | Turn p50 / p99, ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| main | 48 to 76 | 0 to 0.05 | 18.9 to 20.3 / 16.9 to 18.3 | 0.15 to 0.20 | 21.4 to 22.3 / 13.7 to 14.1 | 0.29 to 0.54 / 0.87 to 1.27 | 47.8 to 48.0 / 49.9 to 54.7 |
| change | 47 to 54 | 0 | 18.9 to 19.9 / 16.9 to 17.9 | 0.15 to 0.20 | 22.1 to 22.4 / 14.0 to 14.7 | 0.28 to 0.35 / 0.81 to 0.90 | 45.4 to 48.1 / 49.7 to 52.3 |

### High end

`bench.ends --end high --pace 0.5`: 10,000 stored agents, 30 agents
running turns and 8 running scripts, each at most one every 0.5 s. N
windows on one busy project (`one`) or each on its own folder (`spread`),
300 keys typed across them, CPU and requests over the same 20 s. The
windows open before the fleet starts (`--open idle`, as before) or while it
already runs (`--open busy`, new), so their start is measured under load;
turns and scripts count from the fleet's start, so busy-open rows count
more. In these screens turns park rarely: the claims landed are 0 with the
windows opened idle and up to 52 opened busy.

Windows opened on an idle fleet:

| Windows | Layout | Side | Window start p50, ms | Key p50 / p99 / most, ms | Daemon CPU % | Daemon RSS / PSS, MiB | Windows CPU % | Windows RSS / PSS, GiB | Requests in the 20 s | Daemon CPU % per 1,000 requests | Turns / scripts |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 756 | 0.88 / 3.11 / 3.42 | 132.3 | 38.8 / 36.7 | 110.0 | 1.92 / 1.37 | 213,808 | 0.619 | 1,410 / 375 |
| 32 | one | change | 851 | 0.88 / 3.44 / 21.38 | 127.9 | 40.0 / 37.9 | 104.0 | 1.87 / 1.32 | 213,496 | 0.599 | 1,410 / 371 |
| 32 | spread | main | 767 | 0.81 / 2.31 / 6.34 | 130.7 | 38.0 / 36.0 | 105.1 | 1.84 / 1.29 | 215,340 | 0.607 | 1,410 / 372 |
| 32 | spread | change | 825 | 0.87 / 5.27 / 17.61 | 127.2 | 38.5 / 36.4 | 101.6 | 1.86 / 1.32 | 206,310 | 0.616 | 1,410 / 368 |
| 100 | one | main | 1,888 | 1.16 / 5.20 / 8.73 | 133.4 | 40.7 / 39.0 | 126.3 | 5.52 / 3.77 | 220,827 | 0.604 | 1,410 / 375 |
| 100 | one | change | 1,947 | 1.16 / 4.49 / 19.20 | 136.7 | 41.7 / 39.7 | 122.6 | 5.58 / 3.83 | 212,638 | 0.643 | 1,410 / 376 |
| 100 | spread | main | 1,943 | 1.04 / 5.70 / 7.00 | 134.8 | 39.5 / 38.0 | 122.9 | 5.60 / 3.85 | 216,339 | 0.623 | 1,410 / 376 |
| 100 | spread | change | 1,843 | 1.12 / 5.15 / 8.26 | 135.2 | 40.6 / 38.5 | 123.5 | 5.47 / 3.72 | 207,503 | 0.651 | 1,410 / 375 |
| 200 | one | main | 3,321 | 1.19 / 9.91 / 185.86 | 147.8 | 42.9 / 40.7 | 91.7 | 10.88 / 7.36 | 50,687 | 2.915 | 1,410 / 376 |
| 200 | one | change | 3,582 | 1.10 / 3.44 / 10.94 | 147.3 | 42.5 / 40.3 | 92.6 | 11.01 / 7.49 | 53,726 | 2.742 | 1,410 / 376 |
| 200 | spread | main | 3,650 | 1.13 / 5.23 / 61.41 | 147.7 | 42.4 / 40.3 | 90.5 | 11.08 / 7.57 | 46,770 | 3.157 | 1,410 / 376 |
| 200 | spread | change | 3,720 | 1.23 / 7.22 / 15.84 | 146.6 | 43.4 / 41.1 | 91.3 | 11.03 / 7.51 | 46,183 | 3.174 | 1,410 / 376 |

Windows opened while the fleet runs:

| Windows | Layout | Side | Window start p50, ms | Key p50 / p99 / most, ms | Daemon CPU % | Daemon RSS / PSS, MiB | Windows CPU % | Windows RSS / PSS, GiB | Requests in the 20 s | Daemon CPU % per 1,000 requests | Turns / scripts |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | one | main | 969 | 0.88 / 5.18 / 20.42 | 135.2 | 39.0 / 36.8 | 114.5 | 1.99 / 1.44 | 224,724 | 0.601 | 2,160 / 576 |
| 32 | one | change | 912 | 0.86 / 4.65 / 4.68 | 137.4 | 38.7 / 36.6 | 110.9 | 2.00 / 1.46 | 215,793 | 0.637 | 2,160 / 576 |
| 32 | spread | main | 971 | 0.87 / 3.78 / 5.03 | 136.3 | 39.2 / 37.0 | 112.5 | 2.01 / 1.46 | 221,542 | 0.615 | 2,160 / 576 |
| 32 | spread | change | 950 | 0.99 / 3.87 / 15.50 | 136.5 | 38.8 / 36.6 | 114.2 | 1.94 / 1.39 | 209,747 | 0.651 | 2,160 / 576 |
| 100 | one | main | 2,171 | 1.38 / 9.84 / 42.87 | 133.9 | 43.0 / 40.8 | 125.0 | 5.55 / 3.80 | 191,814 | 0.698 | 2,490 / 664 |
| 100 | one | change | 2,433 | 1.60 / 5.82 / 9.91 | 134.2 | 42.1 / 39.9 | 125.5 | 5.41 / 3.66 | 193,153 | 0.695 | 2,490 / 664 |
| 100 | spread | main | 2,360 | 1.25 / 5.83 / 21.85 | 134.7 | 42.2 / 40.0 | 124.6 | 5.50 / 3.75 | 193,472 | 0.696 | 2,490 / 664 |
| 100 | spread | change | 2,196 | 1.38 / 18.58 / 25.92 | 134.0 | 41.9 / 39.7 | 128.6 | 5.57 / 3.82 | 193,708 | 0.692 | 2,490 / 664 |
| 200 | one | main | 4,629 | 1.24 / 10.74 / 12.82 | 144.9 | 44.2 / 42.0 | 102.4 | 10.89 / 7.38 | 41,187 | 3.517 | 3,000 / 787 |
| 200 | one | change | 4,611 | 1.45 / 25.52 / 29.66 | 144.3 | 45.9 / 43.7 | 105.2 | 10.80 / 7.29 | 40,391 | 3.573 | 3,030 / 782 |
| 200 | spread | main | 4,843 | 1.23 / 6.60 / 10.87 | 147.2 | 45.0 / 42.8 | 103.5 | 10.83 / 7.32 | 42,908 | 3.430 | 3,000 / 794 |
| 200 | spread | change | 4,484 | 1.54 / 6.98 / 84.49 | 146.8 | 45.4 / 43.2 | 103.4 | 10.89 / 7.38 | 41,582 | 3.529 | 2,970 / 787 |

Every row is under 50 ms at p99. The two busy-open rows where the change's
p99 was higher were run again, alternating, on a quiet machine (a run made
while a build ran beside it is left out on both sides):

| Windows | Layout | Side | Runs | Key p99, ms | Keys over 100 ms |
| ---: | --- | --- | ---: | --- | ---: |
| 200 | one | main | 3 | 10.7, 8.9, 6.5 | 0 |
| 200 | one | change | 8 | 25.5, 9.2, 7.3, 65.5, 10.8, 9.7, 7.7, 11.2 | 1 (148 ms) |
| 100 | spread | main | 3 | 5.8, 52.2, 8.0 | 0 |
| 100 | spread | change | 3 | 18.6, 4.6, 4.7 | 0 |

Median p99 is 8.9 ms on main and 10.3 ms with the change at 200 windows,
and 8.0 against 4.7 at 100. One key of 2,400 typed with the change at 200
windows took 148 ms; the main row in the idle-open table above had one of
186 ms. Daemon CPU per request served moved 6% either way, as from run to
run; memory and window start are the same.

### Hot-path screens

The CI Perf job (`bench/perf_gate.py`, Ubuntu 24.04 runner) on bfcf0ba
against a7a5e69, screened alternately. Store jobs per turn are 6.001 on
both sides in every footprint run, and the gate passed.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 0.33 | 0.335 | +1.5% |
| lifecycle | p95 turn, ms | 574.499 | 574.722 | +0.0% |
| lifecycle | peak RSS, MiB | 26.818 | 26.48 | -1.3% |
| completion | release to terminal p99, ms | 7.073 | 6.782 | -4.1% |
| admission | lone submit CPU, ms | 24.074 | 23.942 | -0.5% |
| admission | burst submit p99, ms | 2.613 | 2.699 | +3.3% |
| footprint | idle RSS, MiB | 17.346 | 17.344 | -0.0% |
| footprint | per idle bot, KiB | 1.864 | 1.81 | -2.9% |
| footprint | RSS after a turn each, MiB | 61.047 | 60.25 | -1.3% |
| footprint | CPU per turn, ms | 0.722 | 0.702 | -2.8% |

This change does not touch Sonny. Of the same job's Sonny rows, only the
quiet window's CPU moved more than 15% (0.77 to 0.96 ms a second).

## jemalloc in the aarch64 Linux build, compiled as Codex's

The static Linux builds compile their C dependencies with Zig 0.14.0's
clang (`zig cc -target <arch>-linux-musl`), as Codex's musl releases do,
instead of Ubuntu's `musl-gcc`. With `musl-gcc` on the arm runner,
jemalloc's configure found no usable atomics and v0.10.2's aarch64 build
failed (#1192), so #1193 had kept musl's allocator there. With Zig's clang
jemalloc builds, and aarch64 allocates with it again, with Codex's
`narenas_ratio:0.25`.

Screened as the Perf job screens (`bench/perf_gate.py`, two alternating
rounds) but on the static musl builds, each on its own GitHub runner: main
(d3f8309) built as its release does with `musl-gcc`, against 7e67cb3
built with Zig. The gate passed on both: store work per turn
did not rise.

### aarch64 (ubuntu-24.04-arm): musl's allocator against jemalloc

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 47.145 | 44.753 | -5.1% |
| admission | burst submit p99, ms | 7.246 | 7.833 | +8.1% |
| completion | release to terminal p99, ms | 14.134 | 13.954 | -1.3% |
| footprint | idle RSS, MiB | 11.576 | 12.883 | +11.3% |
| footprint | per idle bot, KiB | 1.772 | 2.982 | +68.3% |
| footprint | RSS after a turn each, MiB | 20.076 | 30.385 | +51.3% |
| footprint | CPU per turn, ms | 1.062 | 0.939 | -11.6% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 43.75 | 37.5 | -14.3% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 10.0 | 7.5 | -25.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 6.685 | 3.75 | -43.9% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 10.44 | 7.06 | -32.4% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2212.0 | 2163.5 | -2.2% |
| sonny | lookout note p95 at 100x10, ms | 2400.5 | 2328.0 | -3.0% |
| sonny | quiet window CPU, ms/s | 0.575 | 0.78 | +35.7% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 17.7 | 24.4 | +37.9% |
| sonny | sky replay CPU per 1k lines, ms | 13.61 | 6.805 | -50.0% |
| sonny | sky replay RSS, MiB | 51.55 | 62.85 | +21.9% |
| lifecycle | CPU, s | 0.695 | 0.6 | -13.7% |
| lifecycle | p95 turn, ms | 586.583 | 589.822 | +0.6% |
| lifecycle | peak RSS, MiB | 20.406 | 24.193 | +18.6% |

As on x86_64 (#1158), jemalloc spends less CPU and holds more memory:

- **Faster:** CPU per turn −12%, lifecycle CPU −14%, lookout CPU −14% to
  −44%, sky replay CPU −50%. Latency moves within the runner's noise
  (burst submit p99 +8%, completion p99 −1%).
- **More memory:** memory after a turn each is 20.1 → 30.4 MiB (+51%), a
  quiet window 17.7 → 24.4 MiB (+38%), lifecycle peak +19%, idle +11%.
  jemalloc keeps freed pages for 10 s, as #1158 measured, and George kept
  Codex's settings knowing this (11-18).
- **Quiet window CPU** is 0.58 → 0.78 ms a second.

### x86_64 (ubuntu-24.04): the compiler alone

Both sides already allocate with jemalloc here, so this row isolates the
switch from `musl-gcc` to Zig's clang for SQLite, jemalloc, aws-lc and
ring.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.32 | 35.171 | +2.5% |
| admission | burst submit p99, ms | 6.329 | 6.413 | +1.3% |
| completion | release to terminal p99, ms | 11.767 | 12.411 | +5.5% |
| footprint | idle RSS, MiB | 14.398 | 13.895 | -3.5% |
| footprint | per idle bot, KiB | 2.448 | 2.846 | +16.3% |
| footprint | RSS after a turn each, MiB | 31.744 | 31.863 | +0.4% |
| footprint | CPU per turn, ms | 0.839 | 0.849 | +1.2% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 25.0 | 25.0 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 5.625 | 5.625 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.125 | 4.065 | -1.5% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.75 | 5.88 | +2.3% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2090.5 | 2140.0 | +2.4% |
| sonny | lookout note p95 at 100x10, ms | 2255.0 | 2207.0 | -2.1% |
| sonny | quiet window CPU, ms/s | 0.585 | 0.385 | -34.2% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 27.05 | 26.9 | -0.6% |
| sonny | sky replay CPU per 1k lines, ms | 10.94 | 11.02 | +0.7% |
| sonny | sky replay RSS, MiB | 61.7 | 63.95 | +3.6% |
| lifecycle | CPU, s | 0.465 | 0.465 | +0.0% |
| lifecycle | p95 turn, ms | 591.682 | 578.401 | -2.2% |
| lifecycle | peak RSS, MiB | 25.432 | 25.078 | -1.4% |

Every row moves within the runner's run-to-run noise. The largest, the
quiet window's CPU, is lower (0.59 → 0.39 ms a second).

## A window lists its project once and follows it (#1180)

A window lists its project once, follows the project's pattern from the
listing's cursor, and reads again by name only the agents an event moved,
plus the running ones. Main is 6e5392f (#1161), and the change is the same
base with #1180 on it, both built with `--workspace --bins` on the 4-CPU
Linux container. `bench/ends.py`, with agents in projects; the high end is
10,000 agents, 30 busy, 8 scripts, a 0.5 s pace, and N windows, then 20 s
after the turns stop.

### Low end

One window, 10 agents:

| Side | Window start, s | Key p50 / p99, ms | Turn p50 / p99, ms | Idle CPU, window | `bots` requests |
| --- | ---: | ---: | ---: | ---: | ---: |
| main | 0.120 | 0.92 / 3.45 | 51.9 / 200.2 | 0.2% | 15 |
| change | 0.129 | 1.15 / 2.99 | 52.0 / 63.3 | 0.2% | 6 |

### High end, every window in its own project (`spread`)

| Windows | Side | Key p50 / p99, ms | Daemon CPU busy / after, % | Windows CPU busy / after, % | `bots` requests |
| ---: | --- | ---: | ---: | ---: | ---: |
| 100 | main | 1.94 / 29.3 | 57.7 / 14.8 | 36.9 / 20.0 | 3,440 |
| 100 | change | 2.17 / 11.6 | 43.5 / 1.3 | 31.5 / 16.2 | 374 |
| 200 | main | 2.30 / 13.2 | 76.1 / 19.4 | 60.6 / 39.6 | 6,721 |
| 200 | change | 3.04 / 16.7 | 58.4 / 1.4 | 55.9 / 32.7 | 584 |

### High end, every window in one 10,000-agent project (`one`)

| Windows | Side | Key p50 / p99, ms | Daemon CPU busy / after, % | Windows CPU busy / after, % | Windows anon, GiB | `bots` requests |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 32 | main | 2.02 / 11.0 | 155.6 / 151.6 | 98.7 / 106.9 | 3.29 | 10,279 |
| 32 | change | 3.08 / 136.9 | 88.1 / 49.2 | 225.0 / 86.9 | 3.18 | 2,113 |
| 100 | main | 3.35 / 10.3 | 164.7 / 152.7 | 109.6 / 123.9 | 4.98 | 12,474 |
| 100 | change | 4.36 / 76.7 | 104.1 / 111.8 | 217.2 / 236.6 | 8.19 | 4,828 |
| 200 | main | 4.95 / 16.7 | 150.9 / 154.9 | 96.1 / 117.6 | 2.52 | 14,082 |
| 200 | change | 5.31 / 50.6 | 119.1 / 93.6 | 139.0 / 267.2 | 8.59 | 7,718 |

The daemon's share moved into the windows. With one project shared by
every window, each count still builds every one of the 10,000 rows' status
and the tasks listing again every 3 s, in each window. A `perf
--call-graph dwarf` profile of one of the 32 puts 60% of its CPU in the
count: `read_status_of` 35%, `status::tasks` 9%, dropping the old tasks
on the window's thread 7%, `needs::scan` 6%, `resolved::read` 4%, and
`moved_rows` 3.5%. George shipped it in 0.10.2 with this cost; a count
that builds again only the rows that moved follows it.

### Daemon screens

The Perf workflow's matched screens on 5ddd887 against main (91805174):

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 0.340 | 0.315 | -7.4 |
| lifecycle | p95 turn, ms | 581.3 | 590.3 | +1.6 |
| lifecycle | peak RSS, MiB | 26.5 | 27.1 | +2.1 |
| completion | release to terminal p99, ms | 6.33 | 6.23 | -1.6 |
| admission | lone submit CPU, ms | 24.24 | 23.51 | -3.0 |
| admission | burst submit p99, ms | 2.365 | 2.372 | +0.3 |
| footprint | idle RSS, MiB | 17.5 | 17.7 | +1.0 |
| footprint | per idle bot, KiB | 1.87 | 1.74 | -6.6 |
| footprint | RSS after a turn each, MiB | 46.8 | 55.1 | +17.7 |
| footprint | CPU per turn, ms | 0.592 | 0.627 | +5.9 |
| sonny | quiet window CPU, ms/s | 0.39 | 0.195 | -50.0 |
| sonny | quiet window requests, /s | 0.695 | 0.0 | -100.0 |

None of these screens follows a pattern, so the fan-out's clone and
encode for a pattern's live events never run in them; the gate passed.

## Release 0.10.2 against 0.10.1

This measures every change since 0.10.1 together: v0.10.1 (c9902ec) against
the release tree before #1179 and #1180 (main at 882b285; #1187 and #1188
after it change only a test and the version). Each side runs its own daemon
with its own Sonny, since the protocol moved from 85.

The benchmark is `bench/ends.py` (#1163) at the low end (10 agents, one
window) and the high end (10,000 stored agents, 30 busy, 8 scripts, 20 s). It
ran locally on Linux 6.18 with 4 cores, glibc release builds, so jemalloc
(#1158, musl builds only) is not in these numbers. Base and head alternated,
two rounds each, except the 100-window high end, which ran once.

### Low end

| Measure | 0.10.1 | 0.10.2 |
| --- | ---: | ---: |
| key p99, ms | 2.38 / 1.20 | 1.12 / 1.26 |
| turn p50, ms | 48.1 / 48.0 | 47.9 / 48.1 |
| turn p99, ms | 53.3 / 50.5 | 51.4 / 52.4 |
| idle daemon RSS, MiB | 18.5 / 19.5 | 22.6 / 21.2 |
| idle window RSS, MiB | 21.3 / 22.1 | 26.2 / 26.3 |
| idle window CPU, % | 0.20 / 0.15 | 0.10 / 0.10 |
| idle window wakeups, /s | 25.9 / 26.5 | 6.5 / 6.7 |

- **Keys and turns hold.** Every latency row overlaps.
- **A quiet window wakes four times less.** #1176 reads keys from an event
  stream instead of polling.
- **Idle memory is higher.** The window is 4 to 5 MiB higher, which #1166
  measured as clean shared code pages. The daemon is 2 to 3 MiB higher.

### High end

The store's one-time migration of nested repositories
(`approvals::nested_gone`, run from a window's start until `<store>.migrated`
records it) is marked done before the windows open, as it is on any store a
window has opened once. Without the mark, every window of the run inspects all
10,000 agents one by one at once, and that dominates the run: 32 windows sent
about 100,000 inspects in 20 s on 0.10.2 against 26,000 on 0.10.1, because
#1163 freed the loop that had throttled them. Both versions run the same
migration.

| Measure | 0.10.1 | 0.10.2 |
| --- | ---: | ---: |
| 32 windows, one project: windows CPU, % | 6.49 / 6.54 | 5.00 / 5.04 |
| windows wakeups, /s | 1,712 / 1,717 | 1,230 / 1,218 |
| daemon CPU, % | 123.8 / 124.3 | 134.0 / 133.1 |
| key p99, ms | 9.8 / 10.3 | 13.3 / 10.8 |
| worst key, ms | 58.0 / 16.5 | 14.2 / 12.3 |
| turns finished | 8,018 / 8,127 | 8,198 / 8,220 |
| scripts finished | 705 / 740 | 985 / 1,007 |
| 100 windows, spread: windows CPU, % | 15.8 | 12.3 |
| daemon CPU, % | 124.6 | 132.2 |
| key p99, ms | 9.8 | 18.5 |
| worst key, ms | 22.8 | 26.6 |
| turns finished | 8,129 | 8,470 |
| scripts finished | 743 | 1,028 |

- **The daemon does more in the same time.** Scripts finished rise 38 to 40%
  and turns 1 to 4%, as step writes no longer hold the loop (#1163) and a
  parked turn's claim no longer does either (#1177). The daemon's 8 to 10
  more CPU points go to that extra work.
- **Windows cost less.** Windows CPU falls 23% at 32 windows and 22% at 100.
- **Keys.** The worst key at 32 windows is 12 to
  14 ms against 16 to 58 ms. Key p99 at 100 windows is 18.5 ms against 9.8 ms
  in a single round.

## A steer never cuts a running call (#1203)

A note for a busy lead lifted the call it was running after 250 ms, so a
call that ended a second later came back as a `steered` handle the model
had to `wait` on. Now the note waits for the call to end or yield on its
own time, as Codex's does.

### A busy lead fed a note every 2 s

One lead runs `sleep 1` commands back to back for 60 s, as a quick exec
sends a message or starts a task, while a note is steered into it every
2 s; the synthetic model waits on any handle it is given. Main (4cfd195)
against this change, release builds, one 4-CPU Linux container:

| Measure | Main | Change |
| --- | ---: | ---: |
| notes sent / taken | 30 / 30 | 30 / 30 |
| commands run | 60 | 60 |
| commands cut into a `steered` handle | 13 | 0 |
| `wait` calls | 13 | 0 |
| model rounds | 74 | 61 |
| note to its delivery p50, ms | 222 | 221 |
| note to its delivery max, ms | 262 | 420 |

- **13 of 30 notes cut a command,** each costing a `wait` call and a model
  round: 21% more rounds for the same work. On a lead with a 500k-token
  conversation each of those rounds is a full read of it.
- **A note still arrives promptly.** The median is unchanged; the worst
  case is now the rest of the running call, bounded by its own yield
  (a shell command's `timeout_ms`, an exec script's 30 s `yield_time_ms`).

### Daemon screens

The Perf workflow's daemon screens on this change against main (4cfd195),
two alternating rounds, same container. Store work per turn is the same on
both (the gate counts it); nothing passes the 15% warning line:

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 32.03 | 35.16 | +9.7 |
| admission | burst submit p99, ms | 4.31 | 4.36 | +1.2 |
| completion | release to terminal p99, ms | 10.23 | 11.13 | +8.8 |
| footprint | idle RSS, MiB | 16.6 | 17.5 | +5.8 |
| footprint | per idle bot, KiB | 1.91 | 1.72 | -10.2 |
| footprint | RSS after a turn each, MiB | 33.4 | 34.6 | +3.7 |
| footprint | CPU per turn, ms | 0.804 | 0.823 | +2.4 |
| lifecycle | CPU, s | 0.55 | 0.55 | +0.0 |
| lifecycle | p95 turn, ms | 606.4 | 580.8 | -4.2 |
| lifecycle | peak RSS, MiB | 26.5 | 26.2 | -1.2 |

None of these screens runs a call its client answers or a steer, so the
paths this changes never run in them; the moves are this container's
spread. The change only removes work on a turn's path: no lift future
racing each foreground command, no grace timer per steer. What it adds is
an indexed read of `approvals(turn, step_of)` when an answered call's
clock is stopped, and one `next_lapse` read when a turn parked on an
answer resumes for a steer.

## A message replaced in line (#1200)

`submit` with `replaces` withdraws a message still in line and sends the
new one in one store step. A submit without it does no new store work: the
same job, with one bool more.

### Hot-path screens

The CI Perf job (`bench/perf_gate.py`, Ubuntu 24.04 runner, 2026-11-19)
on b3e3122 against 4cfd195, screened alternately. No bench sends
`replaces`, so these screen the plain path; the gate's store-work count
passed.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 0.575 | 0.56 | -2.6% |
| lifecycle | p95 turn, ms | 578.238 | 577.35 | -0.2% |
| lifecycle | peak RSS, MiB | 25.973 | 26.535 | +2.2% |
| completion | release to terminal p99, ms | 11.664 | 11.917 | +2.2% |
| admission | lone submit CPU, ms | 35.024 | 35.696 | +1.9% |
| admission | burst submit p99, ms | 4.405 | 4.386 | -0.4% |
| footprint | idle RSS, MiB | 17.428 | 17.623 | +1.1% |
| footprint | per idle bot, KiB | 1.856 | 1.874 | +1.0% |
| footprint | RSS after a turn each, MiB | 41.908 | 40.494 | -3.4% |
| footprint | CPU per turn, ms | 1.032 | 1.024 | -0.8% |

Every change is under the gate's 15% line.

### The replacing submit

A one-off store screen (release build, a file store, one group commit of
2,000 each, three rounds, 2026-11-19): a plain queued submit took 26 to
33 µs; a replacing one, 74 to 93 µs; a withdraw (`end_queued`, as
`interrupt` does) then a plain submit, 74 to 81 µs. Replacing costs what
withdrawing and sending already cost, plus one indexed read of the
replaced message and a savepoint, within the rounds' spread.

## Automations judged by their parts (#1207)

A turn's end (`finish`) now denies a held step of a call a message lifted,
which outlived its turn before. It looks for such steps, and for the steps of
a yielded call that wait on, only when one of the turn's steps waits: every
waiting step is in the store's in-memory list, so a turn with none (nearly
every turn) runs neither query, where main ran the second one at every turn
end. A client's `approve_step` naming one of the bot's own tools runs the
same plan `run_step` does and writes one audit row; no screen sends one.

The Perf workflow's matched screens on 75140fc against main (e83c185), two
alternating rounds on one runner; the gate passed, store work per turn
unchanged:

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| lifecycle | CPU, s | 0.330 | 0.335 | +1.5 |
| lifecycle | p95 turn, ms | 573.7 | 574.0 | +0.1 |
| lifecycle | peak RSS, MiB | 26.6 | 26.1 | -1.7 |
| completion | release to terminal p99, ms | 6.49 | 6.59 | +1.5 |
| admission | lone submit CPU, ms | 24.06 | 23.94 | -0.5 |
| admission | burst submit p99, ms | 2.726 | 2.740 | +0.5 |
| footprint | idle RSS, MiB | 17.5 | 17.4 | -0.5 |
| footprint | per idle bot, KiB | 1.81 | 1.91 | +5.4 |
| footprint | RSS after a turn each, MiB | 52.1 | 51.9 | -0.4 |
| footprint | CPU per turn, ms | 0.679 | 0.661 | -2.5 |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 12.5 | 18.75 | +50.0 |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 4.37 | 4.32 | -1.3 |
| sonny | quiet window CPU, ms/s | 0.38 | 0.57 | +50.0 |
| sonny | quiet window requests, /s | 0.0 | 0.0 | 0.0 |
| sonny | sky replay CPU per 1k lines, ms | 7.75 | 7.65 | -1.4 |

The two Sonny rows at +50% are one or two CPU ticks over a few seconds
(10x1 sends 4,000 deltas to one lead, the quiet window draws nothing), in
code this change does not touch (the lookout and the window); the gate
warns only when the head's best run is worse than the base's worst, and it
did not.

## Speeds and context windows as bot settings (#1208)

`[speeds]` and `[context_windows]` became bot settings that each turn
reads, in place of the daemon's `--speeds` and `--context-window` flags.
The tables are shared, not copied: a pattern table is one reference-counted
slice, so a turn that shapes its provider for a faster speed takes the
bot's `speeds` with a count bump, as main took the flag's table, and a
turn at standard speed does not touch it. The window is looked up once a
turn, as before.

Main is f06b14a, and the change is the pull request's head on it, both
release builds on the 4-CPU Linux container. The Perf workflow's four
daemon screens ran alternately, base then head, two rounds, and
`bench.perf_gate` compared the medians:

| Bench | Measure | Main | Change | Change % |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.40 | 43.53 | +0.3 |
| admission | burst submit p99, ms | 5.56 | 5.24 | -5.8 |
| completion | release to terminal p99, ms | 13.06 | 12.55 | -3.9 |
| footprint | idle RSS, MiB | 17.64 | 17.33 | -1.7 |
| footprint | per idle bot, KiB | 1.70 | 1.72 | +0.9 |
| footprint | RSS after a turn each, MiB | 35.86 | 34.07 | -5.0 |
| footprint | CPU per turn, ms | 0.97 | 0.93 | -4.1 |
| lifecycle | CPU, s | 0.70 | 0.68 | -3.6 |
| lifecycle | p95 turn, ms | 590.9 | 588.0 | -0.5 |
| lifecycle | peak RSS, MiB | 27.01 | 26.72 | -1.1 |

Store work per turn counted the same on both sides. Every move is inside
the spread main shows against itself in the sections above.

## A bot's namespace in place of its name's first dot (protocol 96)

`list_agents` and `spawn_agent` read the caller's `namespace` setting,
already in hand with its other settings, where they cut its name at the
first dot: no store job is added or changed. Schema 108 gives each bot made
before its name up to the first dot, one `UPDATE` of `bots`: on a store of
10,001 bots (10,000 dotted), 21.6 ms once, at the first start after an
upgrade (synthetic store, this container, 2026-11-19).

Reading the reviewer's person's words with a `messages` read
(`from: ["person"]`, `before`, `newest`, `words`) in place of `prompts`'
`persons` budget was measured and kept out: one review round's reads took
a median of 0.62 ms on main against 0.79 with a lead of 40 messages, and
1.2 ms against 11.9 (daemon CPU 0.9 against 8.8 ms) with 10,000 bots and a
lead of 20,000 messages, a 20th of them the person's. The reviewer looks at
up to 256 of the person's messages and a `messages` row costs about 116,000
instructions to build (`callgrind`), a third of it copying the finished page
once more (`json!` over the `Vec`), where `prompts` reads ids and lengths and
loads only the words that fit.

## Allocators compared in the static Linux build

2026-11-19, Linux x86_64 cloud VM, 4 CPUs, 15 GiB. All builds are static
musl release builds of `7860d0e` (the commit before #1158), built with
`musl-gcc`. They differ only in the allocator:

- **musl:** musl's own allocator, as 0.10.1 shipped.
- **jemalloc:** `tikv-jemallocator` 0.7.0 with `narenas_ratio:0.25`, as
  #1158 and Codex ship it.
- **purge thread:** the same jemalloc binary with
  `_RJEM_MALLOC_CONF=background_thread:true`, so freed pages go back on
  their 10 s schedule even while the process sleeps.
- **jemalloc daemon, musl windows:** the jemalloc daemon with musl's Sonny,
  with and without the purge thread.
- **mimalloc:** `mimalloc` 0.1.52 (mimalloc v2, defaults) in both
  binaries.

Each setup ran twice, alternating, with the rig and stores of the #1158
section above. The hot-path screen is `bench/perf_gate.py`'s, musl as
base, two rounds. The memory-after-a-burst rows are `bench.footprint`
with readings taken 15 s and 60 s after the burst, three rounds each.

### Low end: one window, 10 agents, after a minute idle

| Setup | Daemon RSS, MiB | Window RSS, MiB | Window open, ms | Key p99, ms | Turn p50, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| musl | 15.2 to 15.4 | 20.8 to 21.2 | 92 to 104 | 2.2 to 2.7 | 39.9 to 40.2 |
| jemalloc | 16.9 to 17.2 | 22.0 to 22.2 | 101 to 1539 | 2.1 to 2.9 | 40.0 |
| purge thread | 17.9 to 18.0 | 22.8 to 23.0 | 62 to 97 | 2.0 to 3.3 | 39.0 to 40.2 |
| jemalloc daemon, musl windows | 16.7 to 18.5 | 20.8 to 21.6 | 85 to 2452 | 2.0 to 2.5 | 39.4 to 39.9 |
| mimalloc | 33.1 to 37.3 | 39.2 to 39.7 | 83 to 1693 | 2.2 to 2.6 | 39.0 to 39.8 |

The 1.5 to 2.5 s opens were single runs. Thirty more opens alternating
musl and jemalloc had none: musl opened in 69 to 104 ms (median 79),
jemalloc in 59 to 86 ms (median 69).

### High end: 10,000 agents (1,000 in the busy project), 30 busy, one key a second per window

| Windows | Setup | Key p99, ms | Worst key, ms | Window open, s | Daemon CPU, % | Daemon RSS, MiB | Window RSS, MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | musl | 6309 to 6803 | 21196 to 23102 | 22.4 to 23.3 | 201 to 202 | 33.4 to 33.5 | 65.8 to 67.2 |
| 100 | jemalloc | 608 to 713 | 977 to 1023 | 4.6 to 4.7 | 145 to 146 | 36.3 to 37.2 | 31.2 to 31.6 |
| 100 | purge thread | 576 to 642 | 992 to 1171 | 4.7 | 144 to 147 | 43.3 to 48.5 | 31.8 to 32.0 |
| 100 | jemalloc daemon, musl windows | 618 to 671 | 903 to 1163 | 4.7 to 5.3 | 140 to 142 | 36.1 to 39.8 | 31.7 to 31.9 |
| 100 | mimalloc | 633 to 717 | 943 to 996 | 4.5 to 5.1 | 144 to 147 | 76.9 to 77.6 | 51.0 to 51.3 |
| 200 | musl | 12340 to 12390 | 44209 to 44615 | 42.9 to 43.4 | 180 to 181 | 35.9 to 36.1 | 52.5 to 52.6 |
| 200 | jemalloc | 1408 to 1498 | 2115 to 2322 | 8.7 to 9.0 | 133 to 136 | 43.9 to 48.7 | 29.7 |
| 200 | purge thread | 1318 to 1750 | 1723 to 2876 | 8.6 to 10.2 | 132 to 137 | 45.3 to 63.5 | 30.0 |
| 200 | jemalloc daemon, musl windows | 1656 to 2082 | 2469 to 3348 | 9.5 to 10.3 | 125 | 47.7 to 49.7 | 30.2 to 30.3 |
| 200 | mimalloc | 1278 to 1480 | 1954 to 2348 | 7.7 to 8.7 | 132 to 137 | 75.2 to 83.1 | 42.3 to 44.0 |

With the purge thread and musl's windows together, the 200-window rows
match the jemalloc-daemon row (key p99 1.7 to 2.3 s).

### The daemon after a burst: 1,000 bots, one turn each

| Setup | 1 s after, MiB | 15 s after, MiB | 60 s after, MiB | CPU per turn, ms | Threads |
| --- | ---: | ---: | ---: | ---: | ---: |
| musl | 24.3 to 25.0 | 24.3 to 25.0 | 23.8 to 24.5 | 1.2 to 1.4 | 5 |
| jemalloc | 30.0 to 33.9 | 22.5 to 23.6 | 21.9 to 22.9 | 0.9 to 1.3 | 5 |
| purge thread | 30.5 to 33.5 | 23.9 to 26.5 | 22.7 to 23.4 | 0.9 to 1.0 | 6 |
| mimalloc | 35.4 to 38.1 | 39.6 to 45.5 | 38.5 to 44.4 | 0.9 to 1.0 | 5 |

### Hot-path screen against musl

| Measure | jemalloc | purge thread | mimalloc |
| --- | ---: | ---: | ---: |
| admission lone submit CPU | -15.1% | -11.8% | -19.0% |
| admission burst submit p99 | -5.4% | -3.7% | -7.6% |
| completion p99 | -16.4% | -14.2% | -19.4% |
| footprint idle RSS | +10.0% | +10.1% | +62.9% |
| footprint per idle bot | +32.6% | +35.5% | +102.9% |
| footprint RSS 1 s after a turn each | +45.0% | +43.3% | +77.5% |
| footprint CPU per turn | -20.0% | -20.0% | -20.5% |
| lookout CPU per 1k deltas | -22% to -33% | -18% to -31% | -13% to -29% |
| quiet window CPU | +3.0% | +11.8% | +3.0% |
| quiet window RSS | +30.0% | +31.3% | +134.4% |
| sky replay CPU per 1k lines | -72.3% | -73.0% | -72.0% |
| sky replay RSS | -1.2% | -7.3% | +40.1% |
| lifecycle CPU | -18.5% | -14.4% | -13.0% |
| lifecycle p95 turn | -1.9% | -1.2% | -1.3% |
| lifecycle peak RSS | -0.5% | +0.3% | +44.0% |

### What this shows

- **jemalloc's memory cost is a peak, not a hold.** The daemon holds
  more one second after a burst, but within 15 s it gives the pages back
  without a purge thread and settles below musl's (22 to 23 against 24
  to 25 MiB). The +45% footprint row and the #1158 section's "an idle
  process keeps them" describe that first second. What stays is a fixed
  1 to 2 MiB per process: the daemon idles at 16.9 to 17.2 MiB against
  15.2 to 15.4, a window at 22.0 to 22.2 against 20.8 to 21.2.
- **The purge thread buys nothing here.** It adds a thread and about
  1 MiB idle per process, and the burst settles no lower.
- **jemalloc in the daemon alone is worse at the high end.** musl's
  windows save 0.5 to 1 MiB each at the low end, but at 200 windows key
  p99 is 1.7 to 2.1 s against 1.4 to 1.5 s, and each window spends about 20%
  more CPU.
- **mimalloc matches jemalloc on speed and costs far more memory:** about
  twice the idle RSS in both binaries, and 40 to 45 MiB after a burst
  that jemalloc settles to 22 to 23 MiB.
- **jemalloc as Codex ships it stays.** Nothing tested removes its fixed
  1 to 2 MiB per process, and every alternative is slower, heavier or
  both.

Other Rust projects, read 2026-11-19 at the revisions below:

- **ripgrep** links jemalloc only into its musl builds, because musl's
  allocator "appears to slow down ripgrep quite a bit"
  (BurntSushi/ripgrep `fdf7d95`, `crates/core/main.rs`).
- **uv** uses jemalloc on Linux and macOS and mimalloc on Windows
  (astral-sh/uv `469fe65`,
  `crates/uv-performance-memory-allocator/src/lib.rs`).
- **ruff** does the same (astral-sh/ruff `e69185f`,
  `crates/ruff/src/main.rs`).
- **Codex** links jemalloc into its Linux musl builds
  (openai/codex `b9559ff`, `codex-rs/cli/Cargo.toml`). Its
  `codex-rs/.cargo/config.toml` gives the reason for its one setting:
  "Roughly one arena per four CPUs reduces idle RSS after Linux musl
  conversations unload."
- **Deno** sets no global allocator (denoland/deno `d8c551b`,
  `cli/main.rs`).
- **Zed** uses mimalloc only behind an optional `mimalloc` feature
  (zed-industries/zed `4e161e7`, `crates/zed/src/main.rs` and
  `crates/zed/Cargo.toml`).

## Checkpoints beside the writer, reads beside the loop (#1243)

2026-11-20, Linux x86_64 cloud VM, 4 CPUs. Main is the merge base, `bc256a7`;
both sides run FULL durability. The final change
queues each checkpoint on the reader pool; the both-ends and slow-disk
rounds below ran an earlier revision that checkpointed on a thread of its
own, and the rows marked "final" were measured again on the final
revision. Busy-disk rounds preload `bench/held/slow_sync.c` so every sync
takes 300 ms or 1 s.

### Matched screen (perf gate's benches, alternating, five rounds; final)

| Bench | Measure | Main | Change |
| --- | --- | ---: | ---: |
| lifecycle, 32-bot socket echo | CPU, s | 0.71 (0.62 to 0.82) | 0.79 (0.69 to 0.85) |
| lifecycle | p95 turn, ms | 592 | 589 |
| lifecycle | peak RSS, MiB | 26.9 | 27.0 |
| completion_burst | release to terminal p99, ms | 14.0 (11.0 to 17.5) | 15.7 (11.8 to 25.5) |
| admission_burst | lone submit CPU, ms | 46.4 (35.5 to 53.0) | 48.8 (38.7 to 57.1) |
| footprint | idle RSS, MiB | 17.6 | 17.4 |
| footprint | per idle bot, KiB | 1.77 | 1.65 |
| footprint | RSS after a turn each, MiB | 33.2 | 32.1 |
| footprint | CPU per turn, ms | 1.14 | 1.12 |
| footprint, static musl build | idle / after 1,000 bots / after a turn each, MiB | 14.03 / 16.35 / 29.6 | 13.59 / 16.24 / 29.7 |

Every timing range overlaps main's. The first revision's own checkpoint
thread read +0.1 MiB idle and +1.3 MiB after a turn each in the musl
build (its allocator arena and the connection it opened for each
checkpoint); running them on the readers took that back.

### Both ends (static musl builds; medians)

| Shape | Measure | Main | Change |
| --- | --- | ---: | ---: |
| 1 window, 10 agents (final, 5 rounds) | daemon RSS idle, MiB | 18.8 | 18.6 |
| | turn p50 / p99, ms | 48.6 / 54.0 | 48.9 / 57.3 |
| 32 windows, 10k agents (4 rounds; final 2) | loop held by `wait`, ms | 517 (final 745) | 14 (final 17) |
| | daemon CPU, % / PSS, MiB | 118 / 29.3 (final 137 / 29.7) | 118 / 29.9 (final 137 / 29.9) |
| 100 windows (7 rounds) | loop held by `wait`, ms | 668 | 15 |
| | window open p50, ms | 3,790 | 3,830 |
| | daemon CPU, % / PSS, MiB | 131 / 31.4 | 133 / 31.7 |
| 200 windows (2 rounds) | loop held by `wait`, ms | 1,603 | 13 |
| | daemon CPU, % / PSS, MiB | 155 / 36.4 | 153 / 36.7 |

Two 100-window change rounds right after a container restart opened every
window at 17 to 19 s and are in the range above; the five after them
matched main's.

### Busy disk (424 stored agents, 30 busy, 5 gated)

| Disk | Measure | Main | Change |
| --- | --- | ---: | ---: |
| plain (3 rounds) | turns finished in 20 s | 7,348 | 7,709 |
| every sync 300 ms (3 rounds; final 2) | turns finished | 244 (final 254) | 282 (final 285) |
| | call taken p99, ms | 613 (final 912) | 609 (final 610) |
| every sync 300 ms, 120 s | turns finished / scripts | 1,466 / 48 | 1,753 / 57 |
| | call taken p99, ms | 1,523 | 912 |
| every sync 300 ms, 100 windows (2 rounds) | loop held by `wait`, ms | 216 | 1 |
| every sync 1 s | | fails | fails |

At 1 s a sync, FULL commits on both sides wait 2 s each and the busy bots
time out; the durability setting that follows this change measures what
NORMAL does there.

## Durability setting: full against normal

2026-11-20, Linux x86_64 cloud VM, 4 CPUs. One build of the
`--durability` change, on top of #1243, run both ways in alternation. Each
row names its runs. `normal` is WAL with `synchronous=NORMAL`: commits
stop syncing, and only checkpoints sync. Busy-disk rounds preload
`bench/held/slow_sync.c`. Each run records its `ready.durability` beside
its numbers.

| Bench | Measure | Full | Normal |
| --- | --- | ---: | ---: |
| held reads, 424 agents, 30 busy, fast disk, 8 s (2 runs) | turns finished | 8,241 / 8,769 | 9,216 / 9,133 |
| held reads, fast disk | script call taken, p50 ms | 3.3 / 2.6 | 1.7 / 1.7 |
| held reads, every sync 300 ms (2 runs) | turns finished | 307 / 270 | 7,387 / 7,109 |
| held reads, every sync 300 ms | script call taken, p50 ms | 607 / 603 | 1.2 / 1.5 |
| held reads, every sync 1 s (2 runs) | turns finished | stalled (a reply waited past 5 s) | 4,525 / 4,363 |
| lifecycle, 32-bot socket echo (2 runs) | CPU, s | 0.57 / 0.53 | 0.47 / 0.49 |
| lifecycle | peak RSS, MiB | 26.8 / 26.7 | 27.4 / 26.9 |
| low end, static musl, one window (3 runs) | turn p50, ms | 47.9 / 48.0 / 47.3 | 44.0 / 44.0 / 44.0 |
| low end | idle daemon PSS, MiB | 19.0 / 18.2 / 18.6 | 18.2 / 19.1 / 18.3 |
| high end, static musl, 100 windows over 10,000 agents (2 runs) | window start p50, s | 2.93 / 2.92 | 2.94 / 3.01 |
| high end | busy daemon CPU, % | 137 / 136 | 135 / 135 |
| high end | turns / scripts finished | 1,992 / 528, 2,008 / 529 | 2,010 / 532, 2,006 / 532 |
| high end, every sync 300 ms (1 run) | window start p50, s | 17.0 | 2.8 |
| high end, every sync 300 ms | turns / scripts finished | 330 / 16 | 1,890 / 502 |

On a fast disk, normal is a few percent ahead. On a slow disk, normal
keeps the daemon at speed, where full spends each commit waiting on the
drive. The cost: a crash of the machine or a power loss can lose the
commits made since the last checkpoint. A crash of the daemon loses
nothing in either mode, and the store is never corrupted.

## Continuing turns after a crash

2026-11-21, Linux x86_64 cloud VM, 4 CPUs. Base is main at db1ec0b, head the
crash-continuation change; both built `--release --locked --bin agent` in
their own worktree and target folder, copied together, with each binary's
page cache dropped before each run.

Low end, the Perf workflow's daemon screens, two alternating rounds (Sonny's
screen left to CI). Store work per turn is the same on both sides.

| Bench | Measure | Base | Head |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 44.9 | 46.5 |
| admission | burst submit p99, ms | 5.20 | 5.11 |
| completion | release to terminal p99, ms | 12.6 | 13.6 |
| footprint | idle RSS, MiB | 20.8 | 20.6 |
| footprint | per idle bot, KiB | 1.33 | 1.28 |
| footprint | RSS after a turn each, MiB | 35.8 | 37.9 |
| footprint | CPU per turn, ms | 0.94 | 0.95 |
| lifecycle, 32 bots | CPU, s | 0.67 | 0.68 |
| lifecycle | p95 turn, ms | 588 | 585 |
| lifecycle | peak RSS, MiB | 28.1 | 28.4 |

High end, `bench.fleet_screen --bots 10000 --max-active 1024`, two runs a
side (base, head, head, base). The restart phase kills the daemon with 1,024
turns held in their model call.

| Phase | Measure | Base | Head |
| --- | --- | ---: | ---: |
| create | 10,000 bots, s | 12.3 / 11.4 | 12.0 / 14.3 |
| burst | 10,000 turns, s | 22.1 / 22.7 | 22.8 / 24.2 |
| burst | p95, ms | 515 / 515 | 516 / 517 |
| park | 5,000 parked RSS, MiB | 45.0 / 45.5 | 43.3 / 43.2 |
| park | drain, s | 5.2 / 5.2 | 5.4 / 5.2 |
| restart | ready, s | 0.49 / 0.64 | 0.04 / 0.04 |
| restart | the 1,024 cut-off turns | ended interrupted | continued, completed |
| restart | until all settled, s | 0.74 / 0.99 | 2.4 / 3.5 |
| restart | RSS once settled, MiB | 20.0 / 20.1 | 39.9 / 45.6 |

Ready comes sooner because the continuation runs after the daemon greets
its clients and before it serves them, where main ended the turns before
the greeting. Settling takes longer and ends with more memory because head
does more: each of the 1,024 turns parks, waits its first backoff, asks the
model again and finishes, where main only marks them ended. That RSS is the
same order as after any 1,024-turn wave (the park phase's drain).

The first high-end run found a hang, fixed before these numbers: the
store's publication channel holds 1,024 entries, its reader started after
the startup call, and continuing more than about 500 turns there filled it.

## No bound on a whole provider reply (#1269)

2026-11-21, Linux x86_64 cloud VM, 4 CPUs. Main is `db1ec0b`, copied when
the change was built; each binary's page cache is dropped before each run,
and the sides alternate. The change drops the running total that read_body
and the socket loop kept and checked per chunk, and raises the bound on one
event (an SSE frame or a WebSocket message) from 16 to 64 MiB. Neither
bound allocates up front: a buffer grows only as an event arrives.

### Matched screen (perf gate's benches, alternating, five rounds)

| Bench | Measure | Main | Change |
| --- | --- | ---: | ---: |
| lifecycle, 32-bot socket echo | CPU, s | 0.78 | 0.76 |
| lifecycle | p95 turn, ms | 591 | 594 |
| lifecycle | peak RSS, MiB | 28.6 | 28.4 |
| completion_burst | release to terminal p99, ms | 15.0 (12.2 to 17.2) | 14.5 (11.5 to 22.0) |
| admission_burst | lone submit CPU, ms | 48.0 | 47.3 |
| admission_burst | burst submit p99, ms | 6.16 | 6.20 |
| footprint | idle RSS, MiB | 20.8 | 20.2 |
| footprint | per idle bot, KiB | 1.21 | 1.21 |
| footprint | RSS after a turn each, MiB | 36.2 | 35.1 |
| footprint | CPU per turn, ms | 1.09 (0.99 to 1.34) | 1.08 (0.99 to 1.25) |

### High end: 10,000 bots, one turn each (medians)

| Measure | Main | Change |
| --- | ---: | ---: |
| idle PSS, MiB (5 runs) | 18.6 | 18.7 |
| PSS after 10,000 bots (5 runs) | 20.9 | 20.9 |
| PSS after a turn each (5 runs) | 40.2 (34.1 to 42.2) | 39.8 (38.1 to 41.0) |
| RSS after a turn each, MiB (7 runs) | 41.9 (35.9 to 44.0) | 41.5 (39.9 to 43.0) |
| CPU per turn, ms (7 runs) | 1.15 | 1.15 |

Store work per turn matched on every run. The first two rounds of the
first screen read the change 6% slower on completion p99 and 10% on burst
submit p99; over all five rounds those read -4% and +0.6%, and every
range overlaps main's.
## Summarize and retry once on a full context window (#1273)

2026-11-21, Linux x86_64 cloud VM, 4 CPUs. The perf gate's benches
(`bench/perf_gate.py`), base (main at db1ec0b, a fresh build) and head
(31f71f3) alternating, two rounds each. Later commits on the pull request
change only the refusal path. Sonny's screen was not run: the change
touches no Sonny code.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 43.465 | 43.248 | -0.5% |
| admission | burst submit p99, ms | 5.451 | 5.189 | -4.8% |
| completion | release to terminal p99, ms | 12.839 | 13.52 | +5.3% |
| footprint | idle RSS, MiB | 17.371 | 17.619 | +1.4% |
| footprint | per idle bot, KiB | 1.926 | 1.688 | -12.4% |
| footprint | RSS after a turn each, MiB | 33.133 | 32.42 | -2.2% |
| footprint | CPU per turn, ms | 0.89 | 0.957 | +7.5% |
| lifecycle | CPU, s | 0.665 | 0.675 | +1.5% |
| lifecycle | p95 turn, ms | 586.673 | 586.689 | +0.0% |
| lifecycle | peak RSS, MiB | 26.898 | 27.051 | +0.6% |

Store work per turn is the same on both sides, and no timed measure passes
the gate's warning (a median 15% past the base's with every head run worse
than every base run): the moves are within run-to-run noise. A call the
provider answers takes no new work; the new steps run only on a refusal.

## Tools without caps Codex and Pi don't share

2026-11-21, Linux x86_64 cloud VM, 4 CPUs. Main is `0bd642d`, built
beside the change; each binary's page cache is dropped before each run,
and the sides alternate.

### Matched screen (perf gate's benches, alternating, five rounds)

| Bench | Measure | Main | Change |
| --- | --- | ---: | ---: |
| lifecycle, 32-bot socket echo | CPU, s | 0.75 | 0.75 |
| lifecycle | p95 turn, ms | 590 | 588 |
| lifecycle | peak RSS, MiB | 28.3 | 28.7 |
| completion_burst | release to terminal p99, ms | 14.4 | 14.3 |
| admission_burst | lone submit CPU, ms | 44.3 | 44.6 |
| admission_burst | burst submit p99, ms | 6.04 | 5.89 |
| footprint (13 rounds) | idle RSS, MiB | 20.3 | 20.6 |
| footprint | RSS after a turn each, MiB | 34.7 (32.3 to 42.0) | 36.2 (33.6 to 40.1) |
| footprint | CPU per turn, ms | 1.09 | 1.12 |

None of these benches calls a tool this change touches. Footprint's
reading after a turn each moves with the allocator from run to run, so it
was run again with anonymous PSS from `smaps_rollup` (8 rounds each,
alternating which side ran first), and against an A/A of two copies of
main's binary:

| Pair | Anonymous PSS after a turn each, MiB | PSS after a turn each, MiB |
| --- | ---: | ---: |
| main, main's copy (A/A) | 16.1 / 16.6 | 33.0 / 33.9 |
| main, change | 15.5 / 16.5 | 32.7 / 34.1 |

Two identical binaries differ by as much as main and the change do. At
10,000 bots (2 runs each) the change read PSS after a turn each of 37.9
and 39.7 MiB against main's 38.9 and 39.9, and 1.08 to 1.24 ms CPU per
turn against 1.12 to 1.13.

### The tools themselves (`Registry::execute`, release build, five rounds)

Files of 100, 25,000 and 95,000 lines (4 KiB, 1 MiB, 3.8 MiB, under
main's 4 MiB bound); `read` asks for 200 lines, and `edit` makes one
replacement.

| Call | Main, µs | Change, µs |
| --- | ---: | ---: |
| read, small | 541 | 158 |
| read, medium, first page | 2,129 | 1,109 |
| read, medium, last page | 2,383 | 1,080 |
| read, large, first page | 6,121 | 3,245 |
| read, large, last page | 7,671 | 2,752 |
| edit, small | 970 | 676 |
| edit, medium | 2,938 | 2,268 |
| edit, large | 14,950 | 7,058 |

`read` pages the file on one blocking job instead of reading it whole
through Tokio's file, which takes a trip to the blocking pool for each
piece; `edit` reads, matches and replaces in one blocking job. A first
revision of `edit` read the file through Tokio and matched on a job of
its own: 10% slower than main on small and medium files, so it was
changed to this one.

## The daemon's socket binds without the process's umask

`Owner::bind` no longer sets a `177` umask around the bind. The umask is
the whole process's, and a folder another thread made in that instant was
`0600` and could not be entered (a unit test failed so on main, 11-21).
The socket is now bound in `NAME.b`, a `0700` folder beside it held under
the owner lock, made `0600` there and renamed into place, so the name is
still owner-only from its first instant. That is a `mkdir`, a `chmod`, the
`bind`, a `chmod`, a `rename` and a `rmdir`: once, at start, before any
session is accepted. A `NAME.b` left by a daemon that died mid-bind is
cleared only when it is the owner's private folder holding nothing but
its socket; anything else there refuses the bind and stays. The staged
address is 4 bytes longer, so `default_socket` takes the short `/tmp`
rendezvous for a store whose adjacent socket leaves no such room. Nothing is added per bot or per turn, and no store
job. The pull request's Perf screen is the matched comparison.

## Cheaper fork-and-delete

2026-11-22, Linux x86_64 cloud VM, 4 CPUs, durability full, synthetic
model. Main is `6ec9e9f`, built beside the change into its own target
folder. "Fork" is what Sonny's suggestion, haiku and reviewer copies did:
`fork` (allow none), `submit` a steer, `wait`, `delete` by identity. "Fork
with message" sends the steer as the fork's `submit`. A source with 40
turns of about 2 KB each; 200 calls a run, two runs a side.

### One call on a quiet daemon (medians of two runs)

| Measure | Main, fork | Change, fork | Change, fork with message | Plain turn |
| --- | ---: | ---: | ---: | ---: |
| Store commits | 11 | 7 | 6 | 5 |
| Disk written, KiB | 586 | 558 | 515 | 252 |
| Store run time, ms | 6.9 | 6.6 | 6.1 | — |
| Daemon CPU, ms | 6.3 | 5.9 | 5.6 | 4.7 |
| Whole call p50, ms | 52.1 | 52.0 | 51.5 | 48.1 |

Main's 11 commits were the fork, the turn's 5, `gone`, three delete
pieces and `switch_reclaim`. A copy now goes in the one job that starts
its deletion (a stage that finds less than a piece goes on to the next in
the same transaction), `switch_reclaim` runs only when the last piece
says something waits for it, and `gone` is a read. A plain turn is
unchanged: 5 commits and the same time.

### Under load: 32 bots running turns back to back, 8 helpers beside them (20 s, three runs each)

| Measure | Main, plain helpers | Main, fork | Change, fork | Change, fork with message | Change, plain helpers |
| --- | ---: | ---: | ---: | ---: | ---: |
| Helper call p50, ms | 68.8 (67.8 to 74.9) | 109.9 (105.5 to 114.9) | 95.3 (93.2 to 99.9) | 83.2 (82.8 to 92.9) | 67.5 (67.3 to 72.8) |
| Helper call p95, ms | 101.9 | 169.6 | 154.3 | 119.2 | 96.9 |
| Helper calls a second | 113 | 71 | 81 | 95 | 117 |
| Fleet turns a second | 455 | 429 | 431 | 447 | 466 |
| Fleet turn p50, ms | 68.6 | 74.6 | 72.5 | 71.4 | 67.7 |

Both sides ran the same synthetic model and the same scripts, alternating
binaries within each round. The matched perf gate screen is the pull
request's Perf screen.

## Release 0.10.4 against 0.10.3

This measures every change since 0.10.3 together: v0.10.3 (32b91fa) against
the release commit 2056365. Each side runs its own daemon with its own Sonny,
since the protocol moved from 99 to 100. Release builds (glibc) on one 4-core
Linux container; base and head alternated, and both binaries were copied
together and had their page cache dropped before every run.

The benchmark is `bench/ends.py` at the low end (10 agents, one window; three
rounds) and the high end (10,000 stored agents, 30 busy, 8 scripts, 20 s; two
rounds each), then `bench/projects_open.py` at 100 projects of 100 agents and
the Perf workflow's screens.

### Low end

| Measure | 0.10.3 | 0.10.4 |
| --- | ---: | ---: |
| window start, s | 0.09 / 0.091 / 0.083 | 0.082 / 0.083 / 0.086 |
| key p99, ms | 2.1 / 2.4 / 1.57 | 1.47 / 3.21 / 1.83 |
| turn p50, ms | 47.88 / 48.08 / 48.08 | 48.03 / 48.02 / 47.97 |
| turn p99, ms | 101.76 / 49.56 / 50.65 | 50.23 / 49.17 / 51.33 |
| idle daemon PSS, MiB | 17.5 / 18.5 / 18.9 | 18.1 / 18.3 / 18.5 |
| idle window PSS, MiB | 16 / 15.5 / 15.7 | 16.2 / 16.3 / 16 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.6 | 4.5 / 4.5 / 4.5 |

- **Everything holds.** The window's PSS is 0.3 to 0.5 MiB higher at one
  window: Sonny's binary is 0.6 MB larger, so more of its own code pages are
  in. At 200 windows they are shared and the difference is 0.01 MiB a window.
- A quiet window's CPU, measured over 120 s, is 0.06 to 0.07% on both.

### High end

| Measure | 0.10.3 | 0.10.4 |
| --- | ---: | ---: |
| 32 windows, one project: windows CPU, % | 4.93 / 5.02 | 4.73 / 4.68 |
| windows PSS, MiB | 187.7 / 186.5 | 186.8 / 185.6 |
| daemon CPU, % | 141.12 / 139.3 | 136.74 / 137.48 |
| key p99, ms | 13.57 / 15.59 | 8.62 / 14.28 |
| worst key, ms | 20.68 / 20.52 | 14.92 / 17.13 |
| turns finished | 8336 / 8174 | 8296 / 8546 |
| scripts finished | 1022 / 999 | 1016 / 1061 |
| 100 windows, spread: windows CPU, % | 11.26 / 11.79 | 12.54 / 12.36 |
| windows PSS, MiB | 497.7 / 498.8 | 498.7 / 498.9 |
| daemon CPU, % | 138.8 / 137.87 | 136.42 / 137.86 |
| key p99, ms | 12.63 / 12.88 | 15.62 / 12.45 |
| worst key, ms | 19.34 / 28.6 | 24.94 / 28.79 |
| turns finished | 8455 / 8397 | 8315 / 8461 |
| scripts finished | 1011 / 1032 | 999 / 1022 |
| 200 windows, one project: windows CPU, % | 19.08 / 18.15 | 18.72 / 18.41 |
| windows PSS, MiB | 952.9 / 951.7 | 955.2 / 956 |
| daemon CPU, % | 135.45 / 135.67 | 134.78 / 133.2 |
| key p99, ms | 11.48 / 11.73 | 12.61 / 13.91 |
| worst key, ms | 20.05 / 21.58 | 18.43 / 39.74 |
| turns finished | 8574 / 8851 | 8474 / 8557 |
| scripts finished | 1030 / 1095 | 1027 / 1042 |

- **Even at every size.** Every row overlaps between rounds; no key took
  100 ms on either side.

### Projects at 10,000 agents

Three rounds each on the release commit, and six more each on 6ec9e9f
(daemon unchanged since): the first open shows in 0.32 to 0.43 s on both,
and the window's RSS after five opens lands anywhere from 55 to 66 MiB on
both. Its anonymous memory (`RssAnon`) after the opens is 35 to 46 MiB on
0.10.3 and 39 to 46 MiB on 0.10.4, over four rounds each.

### Daemon and Sonny screens

Three alternating rounds of the Perf workflow's screens. Two rows the gate
flags are not the code's work:

- **Per idle bot, KiB: 1.26 to 1.78.** The screen reads total RSS, which
  counts the binary's own code pages faulted in while creating the bots. Read
  as `RssAnon`, an idle bot costs 1.10 to 1.14 KiB on 0.10.3 and 1.07 to
  1.13 on 0.10.4. The total-RSS step appears between d3b306c and 2a7a750,
  where the daemon's code changed only by one line (#1292) and two removed
  fields (#1290): a layout change, not memory held.
- **Lookout CPU at 10 leads of one task.** 800 deltas cost 30 to 50 ms on
  either side, one or two clock ticks; four more rounds read 37.5 ms a
  thousand on 0.10.4 every time against 37.5 to 50 on 0.10.3. At 10x100 and
  100x10 they are even.
- **Burst submit p99** over 50 runs each: median 6.6 ms on 0.10.3, 5.65 ms on
  0.10.4.


| Bench | Measure | 0.10.3 | 0.10.4 | Change |
| admission | lone submit CPU, ms | 39.552 | 39.461 | -0.2% |
| admission | burst submit p99, ms | 6.587 | 5.178 | -21.4% |
| completion | release to terminal p99, ms | 13.615 | 14.124 | +3.7% |
| footprint | idle RSS, MiB | 20.775 | 20.74 | -0.2% |
| footprint | per idle bot, KiB | 1.258 | 1.78 | +41.5% |
| footprint | RSS after a turn each, MiB | 34.639 | 37.727 | +8.9% |
| footprint | CPU per turn, ms | 1.058 | 1.059 | +0.1% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 50.0 | +33.3% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 7.5 | 8.75 | +16.7% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.0 | 4.75 | -5.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 7.5 | 7.25 | -3.3% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2172 | 2165 | -0.3% |
| sonny | lookout note p95 at 100x10, ms | 2371 | 2392 | +0.9% |
| sonny | quiet window CPU, ms/s | 0.78 | 0.79 | +1.3% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 26.8 | 27.5 | +2.6% |
| sonny | sky replay CPU per 1k lines, ms | 13.85 | 12.89 | -6.9% |
| sonny | sky replay RSS, MiB | 66.9 | 66.7 | -0.3% |
| lifecycle | CPU, s | 0.65 | 0.64 | -1.5% |
| lifecycle | p95 turn, ms | 582.873 | 587.353 | +0.8% |
| lifecycle | peak RSS, MiB | 28.93 | 29.414 | +1.7% |

## Responses instructions as a developer message, cache writes, 12-hour cache

2026-11-22. A Responses request sends the bot's instructions as the input's
first item, a developer message, instead of the top-level `instructions`
field. The instructions are encoded once per call as before, now into their
own buffer beside the fields; a socket continuation that the server already
holds sends no lead, so its frame is no bigger than before. The socket's
key hashes the lead too, which is the same bytes the fields held. Reading
`cache_write_tokens` and `prompt_cache_options` adds two optional fields to
the parsed usage and the encoded request. Nothing is added per bot or per
turn, and no store job. The pull request's Perf screen is the matched
comparison.

## Effort changes inside the conversation

2026-11-22. Reading a window now also reads the effort each of its turns
asked for: one primary-key lookup of the prompt node per turn prompt in the
window, in the read that already walks every node of it, so a fraction of
the walk's own lookups and no new store job. The effort is a nullable
column on the node (schema 113), written with the prompt in the insert that
already writes it, so a turn start adds no write. A call on a model that
takes effort changes encodes one small item per change of effort in its
window (none for a bot whose turns all run at its own), and streams it
ahead of the prompt it belongs to. On such a model, fitting the window
counts room for them in one pass over the window's turn prompts. Nothing is kept per bot. The
pull request's Perf screen is the matched comparison.

## Bytes a turn writes to the disk

2026-11-22, main at 946531e, a 4-core Linux cloud box, FULL durability.
`bench.disk_writes` turns one-reply turns one at a time on 10 bots against
the synthetic Responses model and reads the daemon's `write_bytes` from
`/proc` (WAL frames, checkpoints and sidecars), beside the store's growth.

| Store before | Written per turn | Store growth per turn | p50 turn | p99 turn |
| --- | ---: | ---: | ---: | ---: |
| empty | 251.5 KiB | 47.05 KiB | 44.2 ms | 51.3 ms |
| 3,000 turns | 287.1 KiB | 2.70 KiB | 48.2 ms | 61.9 ms |

A lone turn writes about a hundred times what it keeps once the store has
reached its size: each of its commits writes whole 4 KiB pages to the WAL,
and the checkpoint writes them again into the database. A bigger store
writes 14% more a turn, as its indexes touch more pages. In a burst the
group commit folds turns together: `bench.footprint`'s 200 turns at once
wrote 41.8 KiB a turn against 39.2 KiB of growth. `bench.footprint` now
reports `written_kib_per_turn` and the Perf screen compares it, as a timing,
since how turns fall into group commits moves with the runner.
## A schema on spawn_agent and send_message

2026-11-23. `spawn_agent` and `send_message` take `schema`, passed to the
`submit` they already make as its `output_schema`, which the daemon has
stored and sent since protocol 51. Nothing new is stored or kept per bot.
The two tool definitions grow by 542 bytes together, sent once per model
call to bots that have the tools; the tool lists stay stored once by their
digest. A call without a schema sends the same `submit` as before. The pull
request's Perf screen is the matched comparison.

## A burst of messages to one agent

`bench/burst_messages.py` sends one agent 100 messages as steers, as 100
helpers ending together would with `send_message`, against a synthetic model
that answers each request in 300 ms (2026-11-23, Linux cloud box, release
build):

| How they came | Model requests | Input sent | Until a request read all 100 |
|---|---:|---:|---:|
| All at once | 1 | 40.4 KiB, 101 items | 16 ms |
| Over one second, while its turns ran | 4 | 81.0 KiB, 207 items | 1,012 ms |
| One at a time, each after its last turn ended | 100 | 2,525.2 KiB, 10,100 items | 46,991 ms |

A burst costs the agent one request: messages that arrive before its next
request goes all go in that request, and those arriving while one runs go
in the next. Nothing to change.

## Release 0.10.5 against 0.10.4

This measures every change since 0.10.4 together: v0.10.4 (2056365) against
the release commit b542220. The protocol is 100 on both, and each side runs
its own daemon with its own Sonny. Release builds (glibc) on one 4-core Linux
container, base and head alternated. The benchmark ran after the tag: 0.10.5
shipped on its pull requests' own Perf screens.

The benchmark is `bench/ends.py` at the low end (10 agents, one window) and
the high end (10,000 stored agents, 30 busy, 8 scripts, 20 s, 32 and 100
windows spread over folders), two rounds each, then three rounds of the Perf
workflow's screens.

### Low end

| Measure | 0.10.4 | 0.10.5 |
| --- | ---: | ---: |
| window start, s | 0.048 / 0.05 | 0.051 / 0.048 |
| key p99, ms | 1.34 / 1.03 | 1.16 / 1.04 |
| turn p50, ms | 47.97 / 47.98 | 47.57 / 47.88 |
| turn p99, ms | 52.96 / 51.42 | 51.07 / 57.71 |
| idle daemon PSS, MiB | 19.7 / 19.8 | 20.5 / 20.7 |
| idle window PSS, MiB | 18.2 / 17.5 | 17.5 / 17.8 |
| idle window wakeups, /s | 4.6 / 4.6 | 4.6 / 4.5 |

- **The daemon's PSS at rest is 0.8 MiB higher here, all in its code pages.**
  Its text is 78 KB larger (`agent tool`, the providers pass, effort marks).
  A daemon started on an empty store, page cache dropped before each of four
  alternating runs, holds 2.11 MiB anonymous on 0.10.4 and 2.11 to 2.12 on
  0.10.5, with total PSS 12.4 to 12.9 MiB on both. The footprint screen's
  idle RSS and RSS after a turn each are even.

### High end

| Measure | 0.10.4 | 0.10.5 |
| --- | ---: | ---: |
| 32 windows: windows CPU, % | 4.34 / 4.39 | 4.64 / 4.54 |
| windows PSS, MiB | 190.3 / 190.0 | 190.3 / 190.9 |
| daemon CPU, % | 134.76 / 136.66 | 134.43 / 136.09 |
| daemon PSS, MiB | 37.3 / 37.8 | 38.7 / 38.0 |
| key p99, ms | 10.96 / 14.79 | 8.75 / 12.13 |
| worst key, ms | 15.14 / 42.08 | 14.72 / 19.97 |
| turns finished | 8901 / 9005 | 8702 / 8732 |
| scripts finished | 1095 / 1106 | 1068 / 1052 |
| 100 windows: windows CPU, % | 10.4 / 11.18 | 10.44 / 11.14 |
| windows PSS, MiB | 503.1 / 502.9 | 502.7 / 501.1 |
| daemon CPU, % | 130.63 / 135.72 | 135.03 / 136.27 |
| daemon PSS, MiB | 38.3 / 38.8 | 38.7 / 38.8 |
| key p99, ms | 22.78 / 12.16 | 16.38 / 11.75 |
| worst key, ms | 50.76 / 27.68 | 23.04 / 16.07 |
| turns finished | 8718 / 8934 | 8787 / 8470 |
| scripts finished | 1075 / 1098 | 1067 / 1017 |

- **Keys are even or better**, and no key took 100 ms on either side.
- Turns finished at 32 windows read 2 to 3% fewer on 0.10.5 in both rounds;
  at 100 windows the rounds overlap (8,470 to 8,787 against 8,718 to 8,934).
  The admission and completion screens below are even, so this is worth one
  more look at 32 windows before 0.10.6, not a known regression.

### Daemon and Sonny screens

Three alternating rounds. No row moves past the gate's 15%. The lifecycle
screen did not run here (its output folder is missing in this rig).

| Bench | Measure | 0.10.4 | 0.10.5 | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 36.471 | 38.148 | +4.6% |
| admission | burst submit p99, ms | 5.297 | 5.37 | +1.4% |
| completion | release to terminal p99, ms | 12.79 | 11.732 | -8.3% |
| footprint | idle RSS, MiB | 17.588 | 17.672 | +0.5% |
| footprint | per idle bot, KiB | 1.698 | 1.76 | +3.7% |
| footprint | RSS after a turn each, MiB | 33.648 | 33.289 | -1.1% |
| footprint | CPU per turn, ms | 0.896 | 0.863 | -3.6% |
| footprint | written to disk per turn, KiB | 42.98 | 43.568 | +1.4% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 37.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 7.5 | 7.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.38 | 4.38 | +0.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 6.25 | 6.25 | +0.0% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2150 | 2140 | -0.5% |
| sonny | lookout note p95 at 100x10, ms | 2215 | 2292 | +3.5% |
| sonny | quiet window CPU, ms/s | 0.75 | 0.75 | +0.0% |
| sonny | quiet window RSS, MiB | 31.5 | 31.8 | +1.0% |
| sonny | sky replay CPU per 1k lines, ms | 11.74 | 11.51 | -2.0% |
| sonny | sky replay RSS, MiB | 78.5 | 81.0 | +3.2% |

## A network domain allowlist (#1334)

2026-11-23. A bot with `domains` reaches the network only through a proxy
that checks each host against its allow and deny patterns; a bot without
them runs exactly as before. The checks sit on the shell and web_fetch
path: a command or fetch of a bot without `domains` adds one empty-map
lookup, and one with them adds a pattern match per host (time pattern
length times host length, hosts past 255 bytes refused unmatched) and a
loopback proxy shared by every bot naming the same list, held only while
one of their commands or fetches runs.

### Matched screen (perf gate's benches against main, Perf workflow on 375fdf0)

| Bench | Measure | Main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 41.463 | 41.166 | -0.7% |
| admission | burst submit p99, ms | 4.909 | 4.88 | -0.6% |
| completion | release to terminal p99, ms | 12.296 | 12.628 | +2.7% |
| footprint | idle RSS, MiB | 17.484 | 18.117 | +3.6% |
| footprint | per idle bot, KiB | 1.814 | 1.816 | +0.1% |
| footprint | RSS after a turn each, MiB | 36.65 | 36.162 | -1.3% |
| footprint | CPU per turn, ms | 1.082 | 1.071 | -1.0% |
| footprint | written to disk per turn, KiB | 51.598 | 50.988 | -1.2% |
| lifecycle | CPU, s | 0.62 | 0.62 | +0.0% |
| lifecycle | p95 turn, ms | 637.25 | 581.088 | -8.8% |
| lifecycle | peak RSS, MiB | 27.084 | 27.223 | +0.5% |

Store work per turn is unchanged, and every CPU, latency and memory
measure is within the runner's noise. The 0.6 MiB of idle RSS is the
larger binary (the proxy and its HTTP parsing); per idle bot is flat, so
it does not grow with the fleet. Sonny's screens moved within noise too.

## Texts kept once, idle agents packed (#1349)

2026-11-24. Schema 114 keeps instructions and kept configures' texts once
(named by a small id, found by digest), packs the history of an agent idle a week with zstd (only in moments
with no turn running), and unpacks it in the background once the agent works
again. Sizes are in [STORAGE_GROWTH.md](STORAGE_GROWTH.md#texts-kept-once-idle-agents-packed-schema-114).

### Matched screen (perf gate's benches against main, Perf workflow on 960dcc5)

| Bench | Measure | Main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 26.283 | 26.228 | -0.2% |
| admission | burst submit p99, ms | 2.948 | 2.945 | -0.1% |
| completion | release to terminal p99, ms | 6.86 | 7.084 | +3.3% |
| footprint | idle RSS, MiB | 17.852 | 17.971 | +0.7% |
| footprint | per idle bot, KiB | 2.05 | 2.208 | +7.7% |
| footprint | RSS after a turn each, MiB | 56.459 | 58.928 | +4.4% |
| footprint | CPU per turn, ms | 0.703 | 0.713 | +1.4% |
| footprint | written to disk per turn, KiB | 68.658 | 73.43 | +7.0% |
| lifecycle | CPU, s | 0.36 | 0.355 | -1.4% |
| lifecycle | p95 turn, ms | 575.567 | 575.357 | -0.0% |
| lifecycle | peak RSS, MiB | 27.402 | 27.08 | -1.2% |

The runner's footprint numbers move by more than these between runs of
this same change (written to disk per turn was -15.6% and -8.0% on earlier
commits, RSS after a turn each -18.9% and -9.9%), so they were measured
again locally below. Sonny's screens moved within noise.

### Local, 4-core Linux, glibc build, main at 0d3f47f

Each scenario runs 60 s against the synthetic model (`delay:100` prompts),
base and head alternating, page cache of both binaries evicted first. PSS
is the daemon's at the end. Medians of the rounds shown.

| Scenario | Measure | Main | This change |
| --- | --- | ---: | ---: |
| 8 agents, 4 active (2 rounds) | p50 / p95 / p99, ms | 106.8 / 110.5 / 113.4 | 106.7 / 110.1 / 113.5 |
| | CPU per turn, ms | 3.86 | 3.74 |
| | PSS, MiB | 20.1 | 20.3 |
| 5,000 agents, 30 active (2 rounds) | p50 / p95 / p99, ms | 104.9 / 108.4 / 111.2 | 104.4 / 107.5 / 109.9 |
| | turns/s | 277 | 279 |
| | CPU per turn, ms | 2.02 | 1.87 |
| | PSS, MiB | 21.2 | 21.4 |
| 30 active, 300 agents idle a week, packed, woken: first minute (3 rounds) | p50 / p95 / p99, ms | 118.0 / 136.6 / 148.4 | 117.8 / 135.5 / 149.5 |
| | CPU per turn, ms | 3.90 | 4.20 |
| | PSS, MiB | 26.3 | 32.6 |
| the same, the next minute (unpacked) | p50 / p95 / p99, ms | 119.4 / 138.5 / 147.4 | 118.5 / 135.1 / 144.0 |
| | CPU per turn, ms | 4.54 | 4.23 |
| | PSS, MiB | 26.8 | 27.2 |
| 30 active on a 2.1 GB store from main, every agent idle a week (2 rounds) | p50 / p95 / p99, ms | 114.7 / 132.6 / 144.4 | 111.4 / 127.6 / 140.8 |
| | CPU per turn, ms | 5.31 | 4.59 |
| | PSS, MiB | 24.0 | 34.8 |

Waking 300 packed agents at once costs their first minute 0.3 ms of CPU per
turn and 6 MiB more memory while their histories are unpacked (300 batches
in the background); after that they run as on main. On the 2.1 GB store the
first start after the upgrade takes 22 s once (backup and the one-time
VACUUM); the 10 MiB more memory is what that rewrite left with the
allocator, until the daemon restarts. Packing waits while turns run, so
none of those turns slowed; with no turn running it packed the whole store
in about 30 s (2,334 batches).

Memory, anon PSS, 4 rounds alternating (identical within 8 KiB each), texts
named by a small id (29d477f): with the benches' 11-byte instructions, 8
agents main 1,384 KiB and this change 1,432; 1,000 agents main 2,024 and
this change 2,064. The +40 to +48 KiB is the same at both ends: the larger
schema, not the agents (each 1,000 agents add 640 KiB on main and 632 here).
With 6 KB instructions shared by all 1,000 agents, main 3,114 KiB and this
change 2,104, and the store 7.1 MB against 1.0 MB. An earlier commit named
texts by their 64-byte digest and cost 0.2 KiB more per agent with short
instructions; the small id removed that.


## Release 0.10.6 against 0.10.5

This measures every change since 0.10.5 together: v0.10.5 (b542220) against
the release commit 9d97862. The protocol is 100 against 101, so each side
runs its own daemon with its own Sonny. Release builds (glibc) on one 4-core
Linux container, base and head alternated, and each binary's page cache
dropped before each `bench/ends.py` run, so a newer binary file does not read
as more memory. The benchmark ran around the tag: George released first and
asked for the numbers after.

### Low end

Three rounds each; the anonymous rows are separate runs that read `Pss_Anon`.

| Measure | 0.10.5 | 0.10.6 |
| --- | ---: | ---: |
| window start, s | 0.099 / 0.099 / 0.078 | 0.085 / 0.086 / 0.095 |
| key p99, ms | 2.05 / 2.03 / 2.22 | 1.8 / 2.36 / 2.96 |
| turn p50, ms | 48.1 / 48.05 / 47.86 | 48.24 / 48.18 / 48.15 |
| turn p99, ms | 52.8 / 52.06 / 50.27 | 51.5 / 53.72 / 53.28 |
| idle daemon PSS, MiB | 17.6 / 17.9 / 18.0 | 18.0 / 19.0 / 18.4 |
| idle daemon anon PSS, MiB | 5.4 / 4.8 / 5.0 | 4.9 / 4.6 / 5.4 |
| idle window PSS, MiB | 16.3 / 16.1 / 16.3 | 16.4 / 15.7 / 15.8 |
| idle window anon PSS, MiB | 4.8 / 4.6 / 4.6 | 4.7 / 4.6 / 4.7 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.6 | 4.6 / 4.6 / 4.5 |

### High end

10,000 stored agents, 30 busy, 8 scripts, 20 s, windows spread over folders.
32 windows four rounds, 100 windows two.

| Measure | 0.10.5 | 0.10.6 |
| --- | ---: | ---: |
| 32 windows: turns finished | 7761 / 8396 / 8370 / 8255 | 8024 / 8525 / 8215 / 8025 |
| scripts finished | 937 / 1028 / 1017 / 992 | 991 / 1050 / 996 / 968 |
| windows CPU, % | 5.63 / 5.09 / 4.68 / 5.19 | 4.64 / 4.4 / 4.74 / 5.19 |
| windows PSS, MiB | 185.9 / 185.4 / 186.6 / 186.8 | 188.2 / 187.9 / 189.1 / 188.8 |
| windows anon PSS, MiB (2 rounds) | 163.9 / 163.5 | 165.7 / 166.5 |
| daemon CPU, % | 130.08 / 136.34 / 136.28 / 137.52 | 135.31 / 136.86 / 136.32 / 137.5 |
| daemon PSS, MiB | 36.5 / 37.8 / 37.2 / 36.6 | 37.4 / 37.3 / 37.1 / 37.2 |
| key p99, ms | 26.26 / 12.15 / 9.24 / 11.94 | 12.26 / 12.41 / 10.66 / 12.22 |
| worst key, ms | 42.09 / 13.26 / 10.26 / 21.55 | 46.24 / 16.69 / 21.94 / 13.11 |
| 100 windows: turns finished | 8277 / 7942 | 8436 / 8092 |
| windows PSS, MiB | 497.6 / 498.2 | 501.0 / 501.9 |
| daemon PSS, MiB | 38.1 / 38.3 | 37.9 / 37.8 |
| key p99, ms | 13.83 / 18.6 | 11.66 / 13.39 |
| worst key, ms | 18.34 / 19.47 | 14.8 / 65.64 |

- **Turns, scripts and keys are even**, and no key took 100 ms on either side.
- **The 0.10.5 note's 2 to 3% fewer turns at 32 windows was noise.** Before
  this release, 12 alternating rounds of v0.10.4, v0.10.5 and main (d803546)
  at 32 windows gave paired differences of -43 ± 287 turns (0.10.5 against
  0.10.4) and -79 ± 311 (main against 0.10.5), with medians 9,539, 9,388
  and 9,225 and run-to-run spread of 200 to 250 on each.
- **Windows hold a little more heap at the high end:** about 2.4 MiB over
  32 windows (0.07 MiB each) and 3.5 MiB over 100. See the quiet window below.

### Daemon and Sonny screens

Four alternating rounds of the Perf workflow's screens.

| Bench | Measure | 0.10.5 | 0.10.6 | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 45.226 | 49.664 | +9.8% |
| admission | burst submit p99, ms | 6.584 | 7.422 | +12.7% |
| completion | release to terminal p99, ms | 14.714 | 16.875 | +14.7% |
| footprint | idle RSS, MiB | 16.328 | 16.49 | +1.0% |
| footprint | per idle bot, KiB | 2.064 | 2.23 | +8.0% |
| footprint | RSS after a turn each, MiB | 34.119 | 31.475 | -7.8% |
| footprint | CPU per turn, ms | 1.096 | 1.198 | +9.3% |
| footprint | written to disk per turn, KiB | 46.2 | 50.59 | +9.5% |
| lifecycle | CPU, s | 0.765 | 0.805 | +5.2% |
| lifecycle | p95 turn, ms | 592.215 | 591.827 | -0.1% |
| lifecycle | peak RSS, MiB | 26.748 | 27.369 | +2.3% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.25 | 5.375 | +2.4% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 8.685 | 8.25 | -5.0% |
| sonny | lookout note p95 at 100x10, ms | 2387.0 | 2305.5 | -3.4% |
| sonny | quiet window CPU, ms/s | 0.765 | 0.96 | +25.5% |
| sonny | quiet window RSS, MiB | 28.1 | 32.75 | +16.5% |
| sonny | sky replay CPU per 1k lines, ms | 14.47 | 15.215 | +5.1% |
| sonny | sky replay RSS, MiB | 61.7 | 60.8 | -1.5% |

- **The store rows match #1349's own Perf screens** (CPU per turn, bytes
  written per turn, per idle bot), all under the gate's 15%.
- **Quiet window CPU** is one 10 ms tick more over a 15 s window in some
  rounds; the medians are 0.75 to 0.78 ms/s on both in the reruns below.
- **Quiet window RSS: the screen's one warning.** Its peak RSS counts file
  pages, and Sonny's binary grew 2.9 MB (58.7 to 61.6 MB). With the
  binaries' page cache dropped first, three rounds each: peak RSS
  27.2 / 27.5 / 27.3 against 28.4 / 29.2 / 29.0 MiB, and peak anonymous RSS
  7.3 / 7.0 / 7.6 against 8.2 / 7.9 / 8.0 MiB. So about 0.7 MiB of heap is
  real, in a lead's window over a 1,000-task fleet. Four rounds of peak
  anonymous RSS at each step since 0.10.5 (each Sonny with a daemon of its
  protocol): v0.10.5 7.3 / 7.0 / 7.6 / 7.2, #1334 7.2 / 7.6 / 7.7 / 7.1,
  #1338 7.4 / 7.2 / 7.5 / 7.6, #1341 7.8 / 7.8 / 8.2 / 7.9, main d803546
  8.4 / 7.7 / 7.9 / 7.8. The step is #1341 (done is closed), about
  0.4 MiB at the median; the rest is within the rounds' spread.

## Release 0.10.7 against 0.10.6

This measures every change since 0.10.6 together: v0.10.6 (9d97862) against
the release commit 535743e. The protocol is 101 against 102, so each side
runs its own daemon with its own Sonny. Release builds (glibc) on one 4-core
Linux container, base and head alternated, and each binary's page cache
dropped before each `bench/ends.py` run. The benchmark ran around the tag,
as for 0.10.6.

### Low end

Three rounds each; the anonymous rows are separate runs that read `Pss_Anon`.

| Measure | 0.10.6 | 0.10.7 |
| --- | ---: | ---: |
| window start, s | 0.095 / 0.062 / 0.082 | 0.081 / 0.071 / 0.072 |
| key p99, ms | 1.67 / 4.44 / 1.4 | 3.97 / 1.62 / 2.01 |
| turn p50, ms | 45.75 / 47.88 / 47.79 | 47.96 / 47.87 / 48.02 |
| turn p99, ms | 107.53 / 51.6 / 49.24 | 49.88 / 89.05 / 50.43 |
| idle daemon PSS, MiB | 19.0 / 18.6 / 18.6 | 18.0 / 18.6 / 18.6 |
| idle daemon anon PSS, MiB | 5.1 / 5.0 / 4.9 | 5.4 / 4.9 / 5.2 |
| idle window PSS, MiB | 16.3 / 16.3 / 16.1 | 16.6 / 16.4 / 16.1 |
| idle window anon PSS, MiB | 4.7 / 4.7 / 4.7 | 4.9 / 4.6 / 4.7 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.6 | 4.6 / 4.6 / 4.5 |

### High end

10,000 stored agents, 30 busy, 8 scripts, 20 s, windows spread over folders.
32 windows four rounds, 100 windows six.

| Measure | 0.10.6 | 0.10.7 |
| --- | ---: | ---: |
| 32 windows: turns finished | 8954 / 8732 / 8634 / 8872 | 8800 / 8775 / 8974 / 8936 |
| scripts finished | 1096 / 1078 / 1059 / 1096 | 1103 / 1078 / 1122 / 1117 |
| windows CPU, % | 4.93 / 4.8 / 5.57 / 4.58 | 4.84 / 4.98 / 4.99 / 4.44 |
| windows PSS, MiB | 188.9 / 188.6 / 187.4 / 188.7 | 187.9 / 188.6 / 188.5 / 189.1 |
| windows anon PSS, MiB (2 rounds) | 166.1 / 166.5 | 166.3 / 167.0 |
| daemon CPU, % | 135.92 / 135.91 / 135.09 / 132.79 | 132.35 / 137.06 / 135.27 / 134.09 |
| daemon PSS, MiB | 37.7 / 38.0 / 36.9 / 37.2 | 37.8 / 37.0 / 37.1 / 37.3 |
| key p99, ms | 11.59 / 14.11 / 19.26 / 13.64 | 29.71 / 11.45 / 11.45 / 6.8 |
| worst key, ms | 16.39 / 16.32 / 32.36 / 64.81 | 59.6 / 15.98 / 14.1 / 9.06 |
| 100 windows: turns finished | 9027 / 8948 / 8908 / 9408 / 8883 / 9166 | 8671 / 8880 / 8903 / 8832 / 9328 / 9210 |
| windows PSS, MiB | 501.8 / 501.8 / 501.5 / 501.8 / 499.9 / 501.7 | 501.0 / 504.4 / 504.1 / 503.3 / 503.7 / 503.3 |
| daemon PSS, MiB | 38.6 / 38.3 / 39.4 / 38.9 / 39.0 / 39.4 | 38.5 / 38.8 / 38.8 / 38.3 / 38.8 / 38.3 |
| key p99, ms | 8.64 / 11.26 / 38.29 / 7.11 / 14.72 / 35.02 | 13.27 / 12.66 / 13.8 / 21.34 / 7.24 / 8.18 |
| worst key, ms | 14.4 / 17.2 / 71.46 / 22.06 / 36.84 / 126.11 | 31.56 / 27.59 / 23.66 / 64.27 / 20.99 / 11.62 |

- **Turns, scripts, keys and memory are even.** At 100 windows the first two
  rounds read about 2% fewer turns, so four more were run: over six
  alternating rounds the paired difference is -86 ± 352 turns, inside
  run-to-run spread (medians 8,988 and 8,892). At 32 windows 0.10.7 is
  even or ahead in turns and scripts.
- Windows PSS at 100 windows reads 1.9 MiB more over 100 windows (0.02 MiB
  each); at 32 windows, anonymous PSS is even.

### Daemon and Sonny screens

Four alternating rounds of the Perf workflow's screens.

| Bench | Measure | 0.10.6 | 0.10.7 | Change |
| --- | --- | ---: | ---: | ---: |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.548 | 31.204 | -16.9% |
| admission | burst submit p99, ms | 4.743 | 4.013 | -15.4% |
| completion | release to terminal p99, ms | 11.448 | 11.899 | +3.9% |
| footprint | idle RSS, MiB | 16.604 | 16.799 | +1.2% |
| footprint | per idle bot, KiB | 2.162 | 1.976 | -8.6% |
| footprint | RSS after a turn each, MiB | 33.09 | 33.934 | +2.5% |
| footprint | CPU per turn, ms | 0.884 | 0.862 | -2.6% |
| footprint | written to disk per turn, KiB | 47.48 | 44.706 | -5.8% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 37.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 6.875 | 6.25 | -9.1% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 3.44 | 3.56 | +3.5% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.685 | 5.625 | -1.1% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2132.5 | 2088.0 | -2.1% |
| sonny | lookout note p95 at 100x10, ms | 2436.5 | 2380.0 | -2.3% |
| sonny | quiet window CPU, ms/s | 0.58 | 0.395 | -31.9% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 33.45 | 32.15 | -3.9% |
| sonny | sky replay CPU per 1k lines, ms | 9.21 | 9.67 | +5.0% |
| sonny | sky replay RSS, MiB | 86.15 | 85.4 | -0.9% |
| lifecycle | CPU, s | 0.515 | 0.565 | +9.7% |
| lifecycle | p95 turn, ms | 579.558 | 580.829 | +0.2% |
| lifecycle | peak RSS, MiB | 27.086 | 27.414 | +1.2% |

- **Nothing is over the gate's 15%.** Admission is faster (lone submit CPU
  -16.9%, burst p99 -15.4%), and a quiet window spends a third less CPU.
- Lifecycle CPU reads +9.7% (0.515 to 0.565 s for the whole run); its
  p95 turn and peak RSS are even.

## A call's arguments checked before its gate

2026-11-26. Every call's arguments are read first, before any gate, rule,
load hold or sandbox decides it: a declared tool's against its JSON Schema,
the daemon's own tools as they would run. A call no gate names pays
nothing new: the check sits after the gate lookup in `Bot::held`, and the
turn reads a call's arguments once, as before, only earlier. A gated call's
arguments are read once more where the gate is decided, and an
`approve_step` with `parameters` checks its step against them once.

### Matched screen (perf gate's benches against main 7e6d210, three alternating rounds, one container)

| Bench | Measure | Main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 30.942 | 36.758 | +18.8% |
| admission | burst submit p99, ms | 3.788 | 3.792 | +0.1% |
| completion | release to terminal p99, ms | 9.813 | 10.555 | +7.6% |
| footprint | idle RSS, MiB | 17.691 | 17.66 | -0.2% |
| footprint | per idle bot, KiB | 2.174 | 1.894 | -12.9% |
| footprint | RSS after a turn each, MiB | 34.883 | 34.67 | -0.6% |
| footprint | CPU per turn, ms | 0.739 | 0.753 | +1.9% |
| footprint | written to disk per turn, KiB | 44.68 | 43.73 | -2.1% |
| lifecycle | CPU, s | 0.51 | 0.5 | -2.0% |
| lifecycle | p95 turn, ms | 578.953 | 582.307 | +0.6% |
| lifecycle | peak RSS, MiB | 27.297 | 27.336 | +0.1% |

Store work per turn is unchanged. Lone submit CPU is noise: a submit runs
none of the changed code, its runs overlap whole (main 25.2 to 45.1 ms,
this change 24.7 to 47.6), and two earlier rounds on the same binaries
read it -3.5% and +6.9%. A first screen read idle RSS +0.9 MiB: the
daemon's text had grown 680 KB, the built-in tools' argument reader
inlined at each new caller. Kept out of line, the text is 31 KB larger
than main's and idle RSS even.

## Speed per turn, as effort (#1440)

2026-11-28. A message may name a speed for its turn, as it names an effort:
`messages.speed` and `turns.speed` keep it (null when the message names
none), a steer carries it into the pending configure, the turn's shell gets
`AGENT_SPEED` when it is faster than standard, and spawn_agent children
take the turn's. A turn that names none reads the bot's own setting, as
before, and a call sends a speed only to a model that serves it.

### Matched screen (perf gate's benches against main 788f954, two alternating rounds, one container)

| Bench | Measure | Main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 38.842 | 40.792 | +5.0% |
| admission | burst submit p99, ms | 6.066 | 6.394 | +5.4% |
| completion | release to terminal p99, ms | 12.815 | 13.77 | +7.5% |
| footprint | idle RSS, MiB | 17.953 | 18.133 | +1.0% |
| footprint | per idle bot, KiB | 2.04 | 1.91 | -6.4% |
| footprint | RSS after a turn each, MiB | 34.207 | 34.18 | -0.1% |
| footprint | CPU per turn, ms | 0.92 | 0.944 | +2.6% |
| footprint | written to disk per turn, KiB | 44.996 | 45.856 | +1.9% |
| lifecycle | CPU, s | 0.695 | 0.605 | -12.9% |
| lifecycle | p95 turn, ms | 594.001 | 588.257 | -1.0% |
| lifecycle | peak RSS, MiB | 27.156 | 27.352 | +0.7% |

Store work per turn is unchanged: 6.01 jobs a turn on both. The two new
columns are null at standard, so a turn writes no more rows and little
more text. Lone submit CPU and completion p99 are noise: their runs overlap
whole (lone submit main 35.5 to 46.2 ms, this change 38.1 to 47.4;
completion main 11.9 to 17.2 ms, this change 10.6 to 23.7). The pull
request's own CI screen read RSS after a turn +17.5% with overlapping runs;
matched here it is even (-0.1%).

## A background call's steps wait past its turn (#1407)

2026-11-26. At turn end the daemon no longer denies the waiting steps of a
call a message moved to the background; they wait on their gates as a
yielded call's do. A step ended by anything other than its gates (the call
answered first or stopped, its turn ended) is answered with a denial that
says how, kept in memory under its turn and step until its check takes it.
On the turn-finish path this replaces the delete of lifted calls' steps
with a select of the turn's waiting steps, run only when the turn put
steps to gates, and a map insert for each step the turn's end answers; a
turn with no steps does the same store work as before.

### Matched screen (perf gate's benches against main, local, 4-core Linux)

Main at f9d9365 against this change at 622e991, two alternating rounds as
the Perf workflow runs them (Sonny's screen not run).

| Bench | Measure | Main | This change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 31.986 | 30.916 | -3.3% |
| admission | burst submit p99, ms | 3.889 | 3.891 | +0.1% |
| completion | release to terminal p99, ms | 11.593 | 10.507 | -9.4% |
| footprint | idle RSS, MiB | 16.863 | 17.699 | +5.0% |
| footprint | per idle bot, KiB | 2.368 | 2.116 | -10.6% |
| footprint | RSS after a turn each, MiB | 33.387 | 35.129 | +5.2% |
| footprint | CPU per turn, ms | 0.816 | 0.746 | -8.6% |
| footprint | written to disk per turn, KiB | 44.64 | 47.41 | +6.2% |
| lifecycle | CPU, s | 0.54 | 0.47 | -13.0% |
| lifecycle | p95 turn, ms | 584.496 | 586.08 | +0.3% |
| lifecycle | peak RSS, MiB | 27.055 | 27.701 | +2.4% |

Store work per turn is the same on both sides; the only count that moved
is one `note_pacing` in one main run, written only when a turn waited on
its pool, so it follows timing. Nothing is past the gate's 15%. Idle RSS
and RSS after a turn read about 5% higher, within how much the footprint
bench moves between runs of one build (see #1349's screen above); per idle
bot, CPU per turn and lifecycle CPU read lower.

## Freezes on a slow disk (#1409)

2026-11-26. George, 11-25: typed letters showed half a second late, then all
at once, and scrolling went choppy, while the store's commits took 1 to 4 s.
The window wrote the project's places file on its key loop (once a second
while typing, at once on a click or Enter), and a write waits while another
process's sync holds the disk's journal. Sonny now writes it beside the
loop, and reads `/switch`, a side chat, `/audit`, `/usage`, `/context` and a
reaction's first reply beside it too. In the daemon, a request that must
wait for queued admissions parks its session instead of waiting on the
only loop (a), and audit and history-search reads go in short pieces, each
its own snapshot, rather than one snapshot that pins the log (c).

Local, 4-CPU Linux cloud box. `main` is 7e6d210; "Sonny only" is this
change's Sonny on main's daemon; "both" is this change's Sonny and daemon.

### The window on a slow disk (`bench.held_window`)

50 projects from `bench.ui_loads`, the window on a lead with a 40-turn
conversation, layout on, 20 tasks running turns back to back and 8 held
open. Once the window is open every daemon sync takes `--sync-ms` and every
change the window makes to the file system takes 150 ms (the shim,
`bench/held/slow_sync.c`). 100 keys (key to character) and 90 wheel
notches (notch to the conversation moving: the rows naming its turns move,
left of the task pane, so the bar and elapsed times do not count). Two
alternating rounds each.

| Syncs | Measure | main | Sonny only | both |
| --- | --- | ---: | ---: | ---: |
| 1 s | typing p99, ms | 456.1 / 501.1 | 2.5 / 3.4 | 1.4 / 1.4 |
| 1 s | keys over 250 ms | 12 / 12 | 0 / 0 | 0 / 0 |
| 1 s | scroll p99, ms | 2.8 / 3.0 | 2.9 / 5.4 | 1.5 / 2.7 |
| 1 s | window CPU, % | 1.0 / 1.0 | 1.4 / 1.5 | 1.6 / 1.6 |
| 3 s | typing p99, ms | 452.7 / 458.6 | 3.2 / 4.3 | 3.3 / 5.8 |
| 3 s | keys over 250 ms | 12 / 12 | 0 / 0 | 0 / 0 |
| 3 s | scroll p99, ms | 2.0 / 106.5 | 3.7 / 3.8 | 1.8 / 1.9 |
| 3 s | window CPU, % | 1.0 / 1.0 | 1.4 / 1.6 | 1.5 / 1.6 |

The window's CPU is lower on main here because main's window waits in its
own writes: on a normal disk (no held syncs or writes, two rounds) main's
window spends 1.4 / 1.4% and this change's 1.4 / 1.5%, and typing p99 is
2.2 / 3.6 against 3.0 / 3.4 ms.

With slow commits alone (no slow writes for the window) typing p99 stayed
under 5 ms on main too, at 1 and 3 s syncs and 5,000 agents: the daemon's
slowness did not reach the keys, the window's own writes did.

### The daemon's loop on a slow disk (`bench.held_reads`)

424 agents, 30 running turns back to back, 4 code-mode scripts, every sync
300 ms, 20 s, two alternating rounds.

| Measure | main | this change |
| --- | ---: | ---: |
| loop held waiting for admissions (`settle`), total / longest, ms | 589 / 304, 596 / 305 | none |
| a window's `approvals` read, longest, ms | 263.1 / 313.3 | 4.5 / 4.0 |
| a new connection's `ready`, p99, ms | 286.4 / 605.1 | 2.4 / 0.9 |
| turns finished | 300 / 272 | 299 / 300 |

### Low and high end (`bench.ends`)

Low: one window on 10 agents. High: 10,000 stored agents, 32 windows on one
project, 30 agents busy and 8 running scripts, 20 s; then the same on a
slow disk (every sync 300 ms). Two alternating rounds; each side with its
own Sonny.

| End | Measure | main | this change |
| --- | --- | ---: | ---: |
| low | key p99, ms | 1.16 / 0.95 | 0.63 / 0.86 |
| low | turn p50, ms | 47.88 / 47.82 | 47.74 / 48.01 |
| low | daemon / window PSS, MiB | 21.0, 17.8 / 21.5, 16.3 | 20.0, 18.2 / 19.9, 18.5 |
| high | key p99 (worst), ms | 7.32 (9.97) / 9.63 (119.83) | 7.61 (18.01) / 9.66 (14.56) |
| high | turns / scripts finished | 9,231, 1,151 / 9,111, 1,130 | 9,283, 1,158 / 9,417, 1,189 |
| high | daemon CPU, %, PSS, MiB | 138.4, 38.4 / 136.7, 40.2 | 137.6, 38.3 / 137.0, 38.3 |
| high | windows CPU, %, PSS, MiB | 4.09, 193.2 / 3.83, 192.5 | 4.44, 192.7 / 3.85, 193.0 |
| slow disk | key p99 (worst), ms | 2.35 (5.09) / 7.31 (86.58) | 1.60 (3.00) / 1.20 (4.00) |
| slow disk | turns / scripts finished | 318, 23 / 359, 24 | 336, 24 / 345, 24 |
| slow disk | loop held waiting for admissions, ms | 629 / 359 | none |
| slow disk | daemon CPU, % | 16.7 / 18.3 | 10.8 / 8.4 |
| slow disk | windows CPU, %, `inspect` requests | 10.1, 19,422 / 10.9, 19,756 | 6.0, 11,145 / 5.4, 8,862 |

On the slow disk the windows asked for about half as many `inspect`s and
spent about half the CPU; turns and scripts finished are even.

### Daemon and Sonny screens (the Perf workflow's, `bench.perf_gate`)

Four alternating rounds.

| Bench | Measure | main | this change | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 31.393 | 33.887 | +7.9% |
| admission | burst submit p99, ms | 4.306 | 4.246 | -1.4% |
| completion | release to terminal p99, ms | 10.47 | 10.413 | -0.5% |
| footprint | idle RSS, MiB | 18.584 | 17.648 | -5.0% |
| footprint | per idle bot, KiB | 1.94 | 1.902 | -2.0% |
| footprint | RSS after a turn each, MiB | 35.402 | 34.182 | -3.4% |
| footprint | CPU per turn, ms | 0.869 | 0.802 | -7.7% |
| footprint | written to disk per turn, KiB | 46.736 | 45.822 | -2.0% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 31.25 | -16.7% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 6.25 | 6.875 | +10.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 3.5 | 3.565 | +1.9% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.25 | 5.56 | +5.9% |
| sonny | lookout note p95 at 10x100, ms | 2096.0 | 2138.5 | +2.0% |
| sonny | lookout note p95 at 100x10, ms | 2305.0 | 2208.0 | -4.2% |
| sonny | quiet window CPU, ms/s | 0.575 | 0.585 | +1.7% |
| sonny | quiet window RSS, MiB | 32.05 | 32.2 | +0.5% |
| sonny | sky replay CPU per 1k lines, ms | 10.59 | 9.25 | -12.7% |
| sonny | sky replay RSS, MiB | 82.0 | 87.85 | +7.1% |
| lifecycle | CPU, s | 0.53 | 0.54 | +1.9% |
| lifecycle | p95 turn, ms | 581.707 | 579.712 | -0.3% |
| lifecycle | peak RSS, MiB | 27.9 | 27.275 | -2.2% |

- **Nothing is over the gate's 15%**, and store work per turn is unchanged.
- A quiet window's CPU reads 0.38 or 0.77 ms/s from round to round on both
  builds (a tick of CPU time over 26 s); the medians are even.

## Release 0.10.8 against 0.10.7

This measures every change since 0.10.7 together: v0.10.7 (535743e) against
the release commit b88a82e. The protocol is 102 against 105, so each side
runs its own daemon with its own Sonny. Release builds (glibc) on one 4-core
Linux container, base and head alternated, and each binary's page cache
dropped before each `bench/ends.py` run unless a row says otherwise. The
benchmark ran around the tag, as for 0.10.7.

### Low end

Three rounds each; the anonymous rows are separate runs that read `Pss_Anon`.

| Measure | 0.10.7 | 0.10.8 |
| --- | ---: | ---: |
| window start, s | 0.105 / 0.092 / 2.743 | 0.09 / 0.09 / 0.074 |
| key p99, ms | 2.0 / 1.82 / 4.08 | 1.71 / 1.27 / 1.39 |
| turn p50, ms | 48.21 / 48.08 / 48.44 | 48.47 / 48.18 / 48.22 |
| turn p99, ms | 55.66 / 53.65 / 69.18 | 52.6 / 50.26 / 52.04 |
| idle daemon PSS, MiB | 18.2 / 19.0 / 18.3 | 18.2 / 18.6 / 18.4 |
| idle daemon anon PSS, MiB | 4.4 / 4.9 / 5.7 | 5.0 / 5.0 / 4.9 |
| idle window PSS, MiB | 16.7 / 16.2 / 16.6 | 16.4 / 16.5 / 16.4 |
| idle window anon PSS, MiB | 4.6 / 4.7 / 4.9 | 4.7 / 4.7 / 4.7 |
| idle window wakeups, /s | 4.6 / 4.5 / 4.6 | 4.5 / 4.6 / 4.5 |

### High end

10,000 stored agents, 30 busy, 8 scripts, 20 s, windows spread over folders.
32 windows four rounds, 100 windows six.

| Measure | 0.10.7 | 0.10.8 |
| --- | ---: | ---: |
| 32 windows: turns finished | 8367 / 8424 / 8190 / 6862 | 8480 / 8400 / 8307 / 8264 |
| scripts finished | 1013 / 1020 / 994 / 848 | 1028 / 1021 / 1013 / 1005 |
| windows CPU, % | 5.23 / 4.69 / 5.09 / 6.04 | 4.55 / 4.73 / 5.19 / 4.79 |
| windows PSS, MiB | 188.6 / 188.7 / 188.8 / 188.6 | 189.4 / 189.9 / 189.8 / 189.1 |
| windows anon PSS, MiB (2 rounds) | 167.6 / 164.6 | 165.9 / 166.8 |
| daemon CPU, % | 137.48 / 137.37 / 137.4 / 116.59 | 137.31 / 137.83 / 136.59 / 138.09 |
| daemon PSS, MiB | 36.9 / 37.6 / 36.8 / 37.6 | 37.0 / 36.9 / 37.0 / 37.3 |
| key p99, ms | 9.79 / 11.39 / 12.52 / 37.68 | 7.45 / 9.52 / 12.43 / 12.39 |
| window start p99, ms | 205.08 / 97.56 / 121.74 / 125.94 | 165.41 / 136.01 / 167.59 / 175.48 |
| 100 windows: turns finished | 8370 / 8216 / 8500 / 8388 / 8179 / 8294 | 8321 / 8349 / 8376 / 8107 / 8093 / 8322 |
| scripts finished | 1017 / 984 / 1025 / 1010 / 984 / 990 | 1011 / 1007 / 1008 / 974 / 973 / 1004 |
| windows PSS, MiB | 503.4 / 504.3 / 503.6 / 503.7 / 503.4 / 504.0 | 504.6 / 504.7 / 505.0 / 505.2 / 504.9 / 504.8 |
| daemon PSS, MiB | 38.5 / 38.5 / 38.6 / 38.8 / 38.6 / 38.7 | 38.9 / 39.1 / 38.6 / 38.2 / 38.3 / 38.4 |
| key p50, ms | 2.08 / 2.48 / 2.27 / 2.13 / 2.36 / 2.3 | 1.73 / 1.59 / 1.52 / 1.93 / 2.24 / 1.6 |
| key p99, ms | 15.74 / 13.43 / 9.5 / 17.65 / 12.83 / 10.94 | 10.43 / 11.39 / 10.48 / 20.59 / 14.76 / 22.68 |
| window start p50, ms | 20.59 / 22.42 / 19.99 / 20.68 / 20.59 / 21.58 | 19.8 / 20.35 / 20.73 / 21.35 / 20.54 / 20.73 |
| window start p99, ms | 149.43 / 141.12 / 131.97 / 143.98 / 111.33 / 128.37 | 180.96 / 181.18 / 154.45 / 140.26 / 156.44 / 162.73 |
| window start p99, ms, binaries cached | 163.38 / 141.18 / 138.16 / 162.71 / 167.72 / 187.13 | 149.97 / 145.88 / 131.04 / 124.42 / 127.68 / 288.0 |

- **Turns, scripts, keys and memory are even or better.** Keys are faster
  at 100 windows (p50 1.5 to 2.2 ms against 2.1 to 2.5) and at 32 windows.
  0.10.7's fourth 32-window round ran slow throughout (6,862 turns), so it
  is left out of that comparison.
- Windows PSS reads about 1 MiB more over 32 and 100 windows (0.01 to 0.03
  MiB each); anonymous PSS at 32 windows is even, so the difference is file
  pages of the larger Sonny binary (62.7 MB against 61.6 MB).
- **The slowest window to start reads later with the binaries dropped from
  the page cache:** at 100 windows opened together, p99 160 ms against 137
  (medians of six rounds; 32 windows 166 against 124), with p50 even. With
  the binaries cached, six more alternating rounds read 0.10.8 ahead (median
  138 ms against 163), and the low end's one window starts as fast. That
  points to windows loading a bigger binary from disk, not to work a window
  does once it runs.

### Daemon and Sonny screens

Four alternating rounds of the Perf workflow's screens.

| Bench | Measure | 0.10.7 | 0.10.8 | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 42.327 | 42.471 | +0.3% |
| admission | burst submit p99, ms | 5.611 | 5.357 | -4.5% |
| completion | release to terminal p99, ms | 13.99 | 13.309 | -4.9% |
| footprint | idle RSS, MiB | 16.795 | 16.703 | -0.5% |
| footprint | per idle bot, KiB | 1.976 | 2.116 | +7.1% |
| footprint | RSS after a turn each, MiB | 33.469 | 32.615 | -2.6% |
| footprint | CPU per turn, ms | 1.0 | 0.997 | -0.2% |
| footprint | written to disk per turn, KiB | 47.288 | 46.846 | -0.9% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 50.0 | 37.5 | -25.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 8.75 | 6.875 | -21.4% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.5 | 4.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 6.815 | 6.375 | -6.5% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2095.0 | 2125.5 | +1.5% |
| sonny | lookout note p95 at 100x10, ms | 2351.0 | 2291.0 | -2.6% |
| sonny | quiet window CPU, ms/s | 0.955 | 0.765 | -19.9% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 32.2 | 32.55 | +1.1% |
| sonny | sky replay CPU per 1k lines, ms | 11.705 | 11.98 | +2.3% |
| sonny | sky replay RSS, MiB | 77.5 | 78.45 | +1.2% |
| lifecycle | CPU, s | 0.69 | 0.655 | -5.1% |
| lifecycle | p95 turn, ms | 587.429 | 586.027 | -0.2% |
| lifecycle | peak RSS, MiB | 27.209 | 27.344 | +0.5% |

- **Nothing is over the gate's 15%, and nothing reads worse beyond noise.**
  A quiet window spends a fifth less CPU, the lookout less per delta, and
  completion p99 and burst submit p99 are about 5% faster.
- Footprint per idle bot reads +7.1%; its runs overlap whole (0.10.7 1.97 to
  2.37 KiB, 0.10.8 1.83 to 2.31), noise.


## Release 0.10.9 against 0.10.8

0.10.9 is a patch release: it changes only how a shell or file call on a
linked machine is checked before its gate (#1412). This measures v0.10.8
(b88a82e) against the release commit 1f41df1. The protocol (105) and schema
(115) are the same, but each side still runs its own daemon with its own
Sonny. Release builds (glibc) on one 4-core Linux container, base and head
alternated, and each binary's page cache dropped before each `bench/ends.py`
run. The benchmark ran around the tag, as for 0.10.8.

### Low end

Three rounds each; the anonymous rows are separate runs that read `Pss_Anon`.

| Measure | 0.10.8 | 0.10.9 |
| --- | ---: | ---: |
| window start, s | 0.078 / 0.087 / 0.075 | 0.077 / 0.073 / 0.071 |
| key p99, ms | 1.31 / 1.63 / 1.36 | 1.35 / 1.27 / 1.23 |
| turn p50, ms | 47.91 / 47.97 / 47.97 | 47.91 / 47.78 / 48.08 |
| turn p99, ms | 49.06 / 59.72 / 52.45 | 49.95 / 50.48 / 51.88 |
| idle daemon PSS, MiB | 18.3 / 18.9 / 18.3 | 18.9 / 19.1 / 18.3 |
| idle daemon anon PSS, MiB | 4.9 / 4.8 / 5.0 | 5.3 / 4.9 / 5.1 |
| idle window PSS, MiB | 16.9 / 16.3 / 16.5 | 15.9 / 16.3 / 16.4 |
| idle window anon PSS, MiB | 4.7 / 4.7 / 4.6 | 4.9 / 4.7 / 4.7 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.6 | 4.6 / 4.5 / 4.5 |

### High end

10,000 stored agents, 30 busy, 8 scripts, 20 s, windows spread over folders.
32 windows four rounds, 100 windows two.

| Measure | 0.10.8 | 0.10.9 |
| --- | ---: | ---: |
| 32 windows: turns finished | 8508 / 8438 / 8576 / 8270 | 8786 / 8642 / 8341 / 8538 |
| scripts finished | 1048 / 1015 / 1048 / 1020 | 1066 / 1043 / 1010 / 1032 |
| windows CPU, % | 4.59 / 4.52 / 4.39 / 4.69 | 4.04 / 4.14 / 4.64 / 4.39 |
| windows PSS, MiB | 189.8 / 189.0 / 189.5 / 189.2 | 188.6 / 190.2 / 189.5 / 189.9 |
| windows anon PSS, MiB (2 rounds) | 167.7 / 165.9 | 167.6 / 167.8 |
| daemon CPU, % | 135.64 / 137.98 / 136.28 / 136.07 | 137.29 / 138.46 / 136.59 / 137.15 |
| daemon PSS, MiB | 37.2 / 37.0 / 37.1 / 37.1 | 37.5 / 37.5 / 37.8 / 37.1 |
| daemon anon PSS, MiB (2 rounds) | 22.8 / 22.1 | 22.1 / 22.5 |
| key p99, ms | 6.99 / 5.96 / 7.98 / 9.43 | 6.76 / 10.04 / 11.66 / 6.61 |
| window start p99, ms | 180.21 / 160.5 / 162.2 / 187.26 | 162.38 / 172.48 / 161.8 / 206.01 |
| 100 windows: turns finished | 8661 / 8607 | 8546 / 8653 |
| scripts finished | 1060 / 1036 | 1051 / 1039 |
| windows PSS, MiB | 503.8 / 504.8 | 504.1 / 505.6 |
| daemon PSS, MiB | 38.3 / 38.1 | 38.1 / 38.4 |
| key p50, ms | 1.22 / 1.25 | 1.35 / 1.3 |
| key p99, ms | 8.42 / 14.16 | 11.02 / 9.37 |
| window start p50, ms | 19.76 / 21.25 | 20.29 / 19.38 |
| window start p99, ms | 170.56 / 152.94 | 162.97 / 176.59 |

- **Everything is even.** Turns, scripts, keys, window starts and memory
  overlap round for round at both ends, as expected from a change that only
  touches a linked machine's calls, which these benches don't make. The
  binaries are within 3 KB of each other (Sonny 62,689,000 bytes against
  62,686,312).
- The daemon's PSS at 32 windows reads up to 0.4 MiB more in three of four
  rounds; its anonymous PSS is even (22.1 and 22.5 MiB against 22.8 and
  22.1), and at 100 windows PSS is even (38.1 / 38.4 against 38.3 / 38.1),
  so the difference is shared file pages, not memory the daemon holds.

### Daemon and Sonny screens

Eight alternating rounds of the admission and Sonny screens, four of the
others.

| Bench | Measure | 0.10.8 | 0.10.9 | Change |
| --- | --- | ---: | ---: | ---: |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.47 | 39.504 | +0.1% |
| admission | burst submit p99, ms | 6.097 | 5.944 | -2.5% |
| completion | release to terminal p99, ms | 13.418 | 13.427 | +0.1% |
| footprint | idle RSS, MiB | 16.564 | 16.74 | +1.1% |
| footprint | per idle bot, KiB | 2.09 | 2.094 | +0.2% |
| footprint | RSS after a turn each, MiB | 31.666 | 32.324 | +2.1% |
| footprint | CPU per turn, ms | 1.023 | 0.965 | -5.7% |
| footprint | written to disk per turn, KiB | 43.662 | 45.204 | +3.5% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 25.0 | 31.25 | +25.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 7.5 | 7.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.5 | 4.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 6.38 | 6.62 | +3.8% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2153.0 | 2154.0 | +0.0% |
| sonny | lookout note p95 at 100x10, ms | 2237.0 | 2300.0 | +2.8% |
| sonny | quiet window CPU, ms/s | 0.575 | 0.57 | -0.9% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 32.5 | 32.5 | +0.0% |
| sonny | sky replay CPU per 1k lines, ms | 12.315 | 12.41 | +0.8% |
| sonny | sky replay RSS, MiB | 73.9 | 72.5 | -1.9% |
| lifecycle | CPU, s | 0.65 | 0.65 | +0.0% |
| lifecycle | p95 turn, ms | 585.504 | 584.754 | -0.1% |
| lifecycle | peak RSS, MiB | 27.076 | 27.148 | +0.3% |

- **Nothing is over the gate's 15%, and nothing reads worse beyond noise.**
- After four rounds a quiet window's CPU read +35% (0.565 against 0.765
  ms/s). It is read in 10 ms ticks, so each run is 0.38 or 0.75: the first
  four runs were 2 and 3 of 4 at 0.75. Four more rounds make it even (median
  0.575 against 0.57 over 8 runs each).
- The lookout's CPU at 10x1 (one 10 ms tick per run, 25.0 or 37.5) is 37.5 in
  3 of 8 base runs and 4 of 8 head runs, the same tick noise. Disk written
  per turn overlaps whole (0.10.8 41.4 to 48.3 KiB, 0.10.9 42.7 to 48.6), as
  does RSS after a turn each (30.6 to 34.0 MiB against 28.7 to 34.6).

## Release 0.11.0 against 0.10.9

0.11.0 is a minor release: 50 commits since 0.10.9, protocol 105 to 107 and
schema 115 to 116. This measures v0.10.9 (1f41df1) against the release commit
f0fa2bc. Each side runs its own daemon with its own Sonny, and each made its
own 10,000-agent seed, since 0.10.9's daemon does not open a 116 store.
Release builds (glibc) on one 4-core Linux container, base and head
alternated, and each binary's page cache dropped before each `bench/ends.py`
run. The benchmark ran right after the release was published.

### Low end

Three rounds each; the anonymous rows are separate runs that read `Pss_Anon`
(six rounds for the daemon's, below).

| Measure | 0.10.9 | 0.11.0 |
| --- | ---: | ---: |
| window start, s | 0.351 / 0.097 / 0.081 | 0.06 / 0.078 / 0.046 |
| key p99, ms | 3.11 / 1.43 / 1.47 | 1.22 / 2.26 / 1.22 |
| turn p50, ms | 48.07 / 47.98 / 48.05 | 48.31 / 48.16 / 48.05 |
| turn p99, ms | 50.46 / 51.85 / 54.33 | 53.01 / 51.36 / 51.33 |
| idle daemon PSS, MiB | 18.1 / 18.9 / 18.6 | 18.4 / 19.1 / 18.2 |
| idle daemon anon PSS, MiB | 5.0 / 4.8 / 5.1 / 5.0 / 4.8 / 5.1 | 5.0 / 5.3 / 5.6 / 4.8 / 5.2 / 6.0 |
| idle window PSS, MiB | 16.2 / 15.8 / 16.2 | 16.7 / 16.5 / 16.9 |
| idle window anon PSS, MiB | 4.7 / 4.9 / 4.9 | 4.7 / 4.7 / 4.7 |
| idle window wakeups, /s | 4.4 / 4.5 / 4.6 | 4.5 / 4.5 / 4.6 |

### High end

10,000 stored agents, 30 busy, 8 scripts, 20 s, windows spread over folders.
32 windows eight rounds (the last four with head first), 100 windows two.

| Measure | 0.10.9 | 0.11.0 |
| --- | ---: | ---: |
| 32 windows: turns finished | 8771 / 9040 / 8515 / 8749 / 8399 / 8712 / 8900 / 8835 | 8725 / 8613 / 8903 / 8880 / 8535 / 8511 / 9044 / 8683 |
| scripts finished (first 4) | 1063 / 1117 / 1035 / 1077 | 1087 / 1044 / 1102 / 1086 |
| windows CPU, % (first 4) | 4.14 / 3.99 / 4.39 / 4.15 | 4.44 / 4.39 / 4.29 / 3.89 |
| windows PSS, MiB (first 4) | 189.2 / 186.5 / 189.4 / 189.4 | 189.4 / 189.2 / 187.6 / 189.2 |
| windows anon PSS, MiB (2 rounds) | 167.1 / 167.2 | 164.6 / 164.9 |
| daemon CPU, % (first 4) | 137.05 / 136.88 / 138.22 / 134.91 | 137.06 / 136.72 / 136.12 / 137.29 |
| daemon PSS, MiB (first 4) | 37.6 / 37.3 / 37.0 / 37.6 | 37.7 / 37.1 / 37.0 / 37.6 |
| daemon anon PSS, MiB (2 rounds) | 22.7 / 22.2 | 22.5 / 22.3 |
| key p50, ms | 0.96 / 0.87 / 1.15 / 0.9 / 1.24 / 1.21 / 1.1 / 0.99 | 1.04 / 1.07 / 1.0 / 0.82 / 1.06 / 1.08 / 1.1 / 1.21 |
| key p99, ms | 5.94 / 6.82 / 7.94 / 12.14 / 9.58 / 7.78 / 12.35 / 9.76 | 9.56 / 8.47 / 9.37 / 8.79 / 12.46 / 9.56 / 5.86 / 7.49 |
| window start p99, ms | 182.72 / 160.0 / 124.13 / 167.76 / 132.42 / 144.4 / 154.92 / 117.21 | 60.25 / 65.25 / 62.72 / 87.85 / 75.72 / 65.68 / 64.52 / 63.95 |
| 100 windows: turns finished | 8137 / 8474 | 8426 / 8422 |
| scripts finished | 980 / 1025 | 1026 / 1017 |
| windows PSS, MiB | 504.2 / 504.7 | 504.9 / 505.6 |
| daemon PSS, MiB | 38.4 / 38.3 | 38.2 / 38.2 |
| key p50, ms | 1.66 / 1.41 | 1.14 / 1.35 |
| key p99, ms | 11.38 / 13.15 | 8.63 / 8.96 |
| window start p50, ms | 21.11 / 20.73 | 12.14 / 12.24 |
| window start p99, ms | 181.55 / 179.67 | 63.43 / 67.57 |

- **A window draws its composer sooner, because it no longer waits for the
  conversation's read.** Since #1431 a window's start draws the composer at
  once and the conversation's place stays empty (then `reading…` after half
  a second) until its rows come; 0.10.9 drew both together. `bench/ends.py`
  times the composer, so its window start reads earlier: p50 21 to 12 ms and
  p99 about 150 to 65 ms at the high end. The conversation's own read is
  not measured here.
- **Everything else is even.** Turns, scripts, CPU and memory overlap round
  for round at both ends. The high end's key p99 at 32 windows looked higher
  after four rounds (5.94 to 12.14 against 8.47 to 9.56 ms); four more
  rounds with head first overlap whole (median 8.76 against 9.08 ms over
  eight), and at 100 windows it is lower (8.6 / 9.0 against 11.4 / 13.2).
- The idle daemon's anonymous PSS read 0.2 MiB more by median over six
  rounds (5.25 against 5.0 MiB; head 4.8 to 6.0, base 4.8 to 5.1). Its
  total PSS is even (18.2 to 19.1 against 18.1 to 18.9), as is the busy
  daemon's anonymous PSS at 32 windows (22.3 / 22.5 against 22.2 / 22.7).
- An idle window's PSS reads 0.5 MiB more with the same anonymous PSS (4.7
  MiB): Sonny's binary grew by 1.0 MB (63,748,168 bytes against 62,696,264),
  so these are shared file pages. The windows' anonymous PSS at 32 windows
  is 2.4 MiB lower (164.6 / 164.9 against 167.1 / 167.2).

### Daemon and Sonny screens

Eight alternating rounds of the admission and Sonny screens, four of the
others (`bench.perf_gate`).

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.952 | 38.232 | +0.7% |
| admission | burst submit p99, ms | 5.862 | 5.589 | -4.7% |
| completion | release to terminal p99, ms | 12.32 | 12.018 | -2.5% |
| footprint | idle RSS, MiB | 16.721 | 16.848 | +0.8% |
| footprint | per idle bot, KiB | 2.012 | 2.026 | +0.7% |
| footprint | RSS after a turn each, MiB | 33.24 | 33.418 | +0.5% |
| footprint | CPU per turn, ms | 1.008 | 0.926 | -8.1% |
| footprint | written to disk per turn, KiB | 45.27 | 43.428 | -4.1% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 37.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 7.5 | 7.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 4.5 | 4.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 6.44 | 6.25 | -3.0% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2129.5 | 2134.5 | +0.2% |
| sonny | lookout note p95 at 100x10, ms | 2298.0 | 2256.5 | -1.8% |
| sonny | quiet window CPU, ms/s | 0.75 | 0.76 | +1.3% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 28.45 | 28.95 | +1.8% |
| sonny | sky replay CPU per 1k lines, ms | 12.21 | 12.64 | +3.5% |
| sonny | sky replay RSS, MiB | 69.25 | 63.3 | -8.6% |
| lifecycle | CPU, s | 0.65 | 0.63 | -3.1% |
| lifecycle | p95 turn, ms | 587.063 | 586.572 | -0.1% |
| lifecycle | peak RSS, MiB | 27.07 | 26.895 | -0.6% |

- **Nothing is over the gate's 15%, and the gate warns on nothing.** Store
  work per turn is the same on every screen.
- The rows that moved most are lower on 0.11.0, and both overlap whole:
  footprint CPU per turn (-8.1%; 0.90 to 1.07 ms against 0.82 to 1.15) and
  the sky replay's peak RSS (-8.6%; 58.3 to 76.0 MiB against 58.1 to 78.5).

## Release 0.11.1 against 0.11.0

0.11.1 is a patch release: five pull requests since 0.11.0 (#1474, #1476,
#1477, #1478, #1479), no protocol (107) or schema (116) change. Four change
Sonny alone; the daemon's one change is a constant (#1479, the Bedrock
models that serve ultrafast). This measures v0.11.0 (f0fa2bc) against the
release commit f14dd14. Release builds (glibc) on one 4-core Linux
container, copied side by side before the first run, base and head
alternated, and each binary's page cache dropped before each run. Each side
made its own 10,000-agent seed. The benchmark ran right after the release
was published.

### Low end

| Measure | 0.11.0 | 0.11.1 |
| --- | ---: | ---: |
| window start, s | 0.046 / 0.05 / 0.052 | 0.038 / 0.042 / 0.045 |
| key p99, ms | 2.49 / 1.25 / 1.09 | 0.66 / 0.78 / 1.37 |
| turn p50, ms | 47.62 / 44.11 / 47.89 | 47.61 / 48.09 / 48.15 |
| turn p99, ms | 52.26 / 52.28 / 52.61 | 50.73 / 52.06 / 52.39 |
| idle daemon PSS, MiB | 18.4 / 18.9 / 18.6 | 18.8 / 18.6 / 18.3 |
| idle window PSS, MiB | 16.9 / 16.5 / 16.6 | 16.6 / 16.7 / 16.8 |
| idle window wakeups, /s | 4.6 / 4.5 / 4.5 | 4.6 / 4.6 / 4.6 |

### High end

| Measure | 0.11.0 | 0.11.1 |
| --- | ---: | ---: |
| 32 windows: turns finished | 8618 / 9307 / 9059 / 8897 | 8793 / 8805 / 9322 / 9242 |
| 32 windows: scripts finished | 1061 / 1152 / 1128 / 1102 | 1083 / 1082 / 1162 / 1153 |
| 32 windows: windows CPU, % | 4.99 / 4.24 / 4.54 / 4.69 | 4.54 / 4.73 / 4.14 / 4.54 |
| 32 windows: windows PSS, MiB | 189.2 / 188.6 / 187.4 / 189.2 | 189.1 / 188.9 / 188.3 / 189.0 |
| 32 windows: daemon CPU, % | 138.78 / 138.28 / 137.77 / 140.75 | 140.98 / 140.03 / 137.07 / 138.87 |
| 32 windows: daemon PSS, MiB | 37.8 / 37.9 / 37.5 / 37.7 | 38.6 / 37.4 / 37.6 / 38.0 |
| 32 windows: key p50, ms | 1.21 / 1.25 / 1.24 / 1.1 | 1.33 / 1.14 / 1.1 / 0.97 |
| 32 windows: key p99, ms | 10.63 / 10.75 / 10.72 / 10.12 | 11.94 / 8.83 / 8.94 / 6.57 |
| 32 windows: window start p50, ms | 14.37 / 13.72 / 11.43 / 13.8 | 16.23 / 12.7 / 16.33 / 15.79 |
| 32 windows: window start p99, ms | 65.22 / 55.88 / 54.69 / 54.33 | 49.41 / 50.98 / 50.59 / 53.42 |
| 100 windows: turns finished | 9338 / 9048 | 9499 / 9244 |
| 100 windows: scripts finished | 1171 / 1136 | 1190 / 1143 |
| 100 windows: windows CPU, % | 10.29 / 11.41 | 9.82 / 10.82 |
| 100 windows: windows PSS, MiB | 505.2 / 504.0 | 504.7 / 503.7 |
| 100 windows: daemon CPU, % | 136.14 / 133.34 | 135.2 / 134.56 |
| 100 windows: daemon PSS, MiB | 38.6 / 38.5 | 39.0 / 39.0 |
| 100 windows: key p50, ms | 1.04 / 1.4 | 1.08 / 1.33 |
| 100 windows: key p99, ms | 10.02 / 13.36 | 7.51 / 11.78 |
| 100 windows: window start p50, ms | 11.72 / 11.22 | 11.27 / 14.75 |
| 100 windows: window start p99, ms | 64.8 / 55.91 | 57.04 / 65.42 |


- **Even at both ends.** Turns, scripts, CPU and memory overlap round for
  round. The 32-window key p99 reads lower on 0.11.1 (6.6 to 11.9 against
  10.1 to 10.8 ms) and its window start p50 a little higher (12.7 to 16.3
  against 11.4 to 14.4 ms); both overlap, and at 100 windows they go the
  other way or overlap whole. Sonny's binary is 13 KB larger (63,761,368
  bytes against 63,748,064).

### Going to another lead

`bench/lead_switch.py` at 50, 5,000 and 10,000 agents, two rounds of six
laps from Projects each (median ms from Enter).

| Agents | Step | Measure | 0.11.0 | 0.11.1 |
| --- | --- | --- | ---: | ---: |
| 50 | lead_again | conversation | 34.5 | 33.5 |
| 50 | lead_again | left | 1.1 | 33.5 |
| 50 | lead_back | conversation | 37.8 | 35.5 |
| 50 | lead_back | left | 1.0 | 35.5 |
| 50 | lead_new | conversation | 39.2 | 34.5 |
| 50 | lead_new | left | 0.9 | 34.5 |
| 5000 | lead_again | conversation | 52.3 | 58.6 |
| 5000 | lead_again | left | 3.0 | 58.6 |
| 5000 | lead_back | conversation | 54.2 | 57.0 |
| 5000 | lead_back | left | 3.0 | 57.0 |
| 5000 | lead_new | conversation | 54.8 | 50.2 |
| 5000 | lead_new | left | 3.2 | 50.2 |
| 10000 | lead_again | conversation | 47.6 | 49.5 |
| 10000 | lead_again | left | 5.6 | 49.5 |
| 10000 | lead_back | conversation | 50.8 | 55.5 |
| 10000 | lead_back | left | 6.0 | 55.5 |
| 10000 | lead_new | conversation | 53.6 (5/6) | 47.2 |
| 10000 | lead_new | left | 5.4 | 47.2 |

- **Projects stays on the screen until the new lead's window draws** (#1478):
  `left` now equals `conversation`, where 0.11.0 took Projects off within
  1 to 6 ms and drew its opening. The new conversation shows as soon as
  before, 33 to 59 ms at every size, and `reading…` never showed on either.
- One switch of 24 on 0.11.0 at 10,000 agents (round 2, Projects to p1)
  never drew p1's conversation or status bar while the bench waited, with
  1.7 s of the window's CPU, and the lap back to p0 drew its status bar
  after 54 s. No switch on 0.11.1 did. It was seen once and not investigated
  here.

### Daemon and Sonny screens

Four alternating rounds (`bench.perf_gate`).

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.022 | 35.946 | +5.7% |
| admission | burst submit p99, ms | 4.115 | 4.391 | +6.7% |
| completion | release to terminal p99, ms | 10.776 | 10.703 | -0.7% |
| footprint | idle RSS, MiB | 21.781 | 21.777 | -0.0% |
| footprint | per idle bot, KiB | 1.492 | 1.432 | -4.0% |
| footprint | RSS after a turn each, MiB | 36.535 | 37.266 | +2.0% |
| footprint | CPU per turn, ms | 0.843 | 0.856 | +1.6% |
| footprint | written to disk per turn, KiB | 45.224 | 46.58 | +3.0% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 37.5 | 37.5 | +0.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 6.875 | 7.5 | +9.1% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 3.875 | 4.0 | +3.2% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 5.875 | 5.69 | -3.1% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2132.0 | 2112.0 | -0.9% |
| sonny | lookout note p95 at 100x10, ms | 2313.0 | 2302.5 | -0.5% |
| sonny | quiet window CPU, ms/s | 0.58 | 0.775 | +33.6% |
| sonny | quiet window reads, KiB/s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window requests, /s | 0.0 | 0.0 | +0.0% |
| sonny | quiet window RSS, MiB | 28.2 | 28.55 | +1.2% |
| sonny | sky replay CPU per 1k lines, ms | 10.59 | 10.13 | -4.3% |
| sonny | sky replay RSS, MiB | 79.75 | 76.5 | -4.1% |
| lifecycle | CPU, s | 0.555 | 0.525 | -5.4% |
| lifecycle | p95 turn, ms | 581.848 | 579.746 | -0.4% |
| lifecycle | peak RSS, MiB | 29.973 | 29.953 | -0.1% |

- Every row is within the runners' spread. Admission reads 6 to 7% higher
  by median, but its runs overlap whole (lone submit CPU 29.8 to 50.9 ms
  against 28.9 to 40.7, burst p99 3.5 to 6.7 against 3.5 to 6.0), and the
  daemon's only change is a constant table. The quiet window's CPU is one
  clock tick per run: 0.39 or about 0.78 ms/s, and head drew three of the
  higher reading where base drew two.

## Release 0.11.3 against 0.11.2

0.11.3 is a patch release: 26 pull requests since 0.11.2. Two change
the daemon: the model's window as the input limit (#1495) and the agent
tools as code-mode steps (#1511, protocol 107 to 108). The rest change
Sonny, most of them the lookout (#1490, #1500, #1507, #1509). No schema
change (116). This measures v0.11.2 (ffa85f4) against the release commit
25a65e8. Release builds (glibc) on one 4-core Linux container, each side
its own daemon and Sonny, base and head alternated, and the page cache
dropped before each run. Each side made its own 10,000-agent seed. The
benchmark ran right after the release was published.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.11.2 | 0.11.3 |
| --- | ---: | ---: |
| window start, s | 0.098 / 0.09 / 0.099 / 0.089 / 0.116 / 0.088 | 0.12 / 0.092 / 0.098 / 0.11 / 0.096 / 0.093 |
| key p99, ms | 2.71 / 3.18 / 1.46 / 1.19 / 0.94 / 1.54 | 1.78 / 1.87 / 1.29 / 0.88 / 0.91 / 1.02 |
| turn p50, ms | 48.5 / 48.98 / 48.05 / 48.09 / 48.04 / 48.02 | 49.27 / 48.1 / 48.09 / 48.07 / 48.14 / 48.2 |
| turn p99, ms | 52.46 / 53.87 / 53.05 / 53.91 / 50.59 / 48.85 | 60.1 / 89.61 / 51.82 / 49.43 / 58.21 / 60.59 |
| idle daemon PSS, MiB | 18.1 / 18.7 / 18.9 / 18.4 / 18.5 / 18.1 | 18.4 / 18.8 / 18.3 / 19.0 / 18.4 / 18.4 |
| idle window PSS, MiB | 16.6 / 16.9 / 16.3 / 16.8 / 16.7 / 17.3 | 16.6 / 17.0 / 17.1 / 16.6 / 17.0 / 17.1 |
| idle window wakeups, /s | 4.5 / 4.5 / 4.6 / 4.5 / 4.5 / 4.6 | 4.6 / 4.6 / 4.5 / 4.6 / 4.5 / 4.7 |

- **Turn p99 is the slowest of 30 turns**, so one slow turn sets it. Four
  of 0.11.3's first six read above every one of 0.11.2's, so six more
  rounds a side ran, with each half of the change alone: 0.11.2's Sonny on
  #1495's daemon (b442af9), and #1507's Sonny (c16597b8) on 0.11.2's
  daemon. Over twelve rounds 0.11.2 read 48.9 to 69.1 ms (median 53.1) and
  0.11.3 49.4 to 89.6 (median 57.0); Mann-Whitney z = 1.44, p about 0.15,
  so within noise. The daemon alone read 51.6 to 53.8 (median 52.4) and
  the Sonny alone 51.7 to 56.0 (median 54.8) over six rounds. Turn p50 is
  48 ms on every build.

### High end

`bench.ends --end high --windows 32 --layout spread`, two rounds a side.

| Measure | 0.11.2 | 0.11.3 |
| --- | ---: | ---: |
| turns finished | 8036 / 7983 | 7837 / 8141 |
| scripts finished | 957 / 945 | 936 / 973 |
| windows CPU, % | 4.79 / 4.94 | 5.28 / 4.54 |
| windows PSS, MiB | 188.1 / 189.6 | 190.5 / 190.5 |
| daemon CPU, % | 135.47 / 135.36 | 131.44 / 134.44 |
| daemon PSS, MiB | 37.9 / 36.7 | 36.9 / 37.6 |
| key p50, ms | 1.35 / 1.2 | 1.27 / 1.24 |
| key p99, ms | 9.58 / 10.24 | 11.34 / 8.18 |
| window start p50, ms | 17.17 / 13.49 | 15.56 / 15.21 |
| window start p99, ms | 87.25 / 90.18 | 90.05 / 76.09 |

Even: every pair overlaps the other side's.

### Lookout

`bench/lookout_scale.py --phases idle,load,restart --load-s 20 --deltas 10
--delta-ms 50`, as projects x tasks: 5x9 (50 agents), 100x49 (5,000) and
200x49 (10,000).

| Size | Measure | 0.11.2 | 0.11.3 |
| --- | --- | ---: | ---: |
| 5x9 | start, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | lookout CPU over load, s | 0.21 / 0.21 | 0.22 / 0.21 |
| 5x9 | note delay p95, ms | 1965 / 2079 | 2085 / 1922 |
| 5x9 | restart replay, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 100x49 | start, s | 0.7 / 0.7 | 0.7 / 0.8 |
| 100x49 | lookout CPU over load, s | 3.17 / 3.19 / 2.88 / 2.93 / 3.22 | 3.26 / 3.21 / 3.12 / 2.79 |
| 100x49 | note delay p95, ms | 3039 / 3032 / 3471 / 3548 / 3385 | 3541 / 3344 / 3690 / 3519 |
| 100x49 | restart replay, s | 0.34 / 0.34 | 0.35 / 0.34 |
| 100x49 | daemon CPU over load, s | 33.21 / 33.44 | 32.68 / 32.86 |
| 200x49 | start, s | 1.91 / 2.02 | 2.01 / 2.01 |
| 200x49 | lookout CPU over load, s | 2.68 / 3.74 | 2.75 / 2.78 |
| 200x49 | note delay p95, ms | 4048 / 3704 | 3734 / 3775 |
| 200x49 | restart replay, s | 1.16 / 0.68 | 1.2 / 1.16 |
| 200x49 | load peak RSS, MiB | 98.0 / 98.0 | 98.0 / 98.7 |
| 200x49 | daemon CPU over load, s | 26.84 / 38.28 | 26.56 / 27.05 |

- No note went untold on either side.
- At 100x49 the first two rounds put 0.11.3's note delay p95 above
  0.11.2's, so three more ran a side (one of 0.11.3's stopped at setup
  with `bot_exists` and is left out). The ranges overlap (3032 to 3548
  against 3344 to 3690), and each run's submit p95, the load's own wait on
  the daemon, is within 25 ms of its delay: the delay is the load's
  submits, not the lookout's telling.
- These runs never lag, so they don't show #1507's checkpoint or #1509's
  paced replay: a fresh lookout keeps up, and the restart here replays a
  log it wrote itself. Their own PRs measure them (#1509: 84 reconnects in
  178 s to none in 7 s on a 500,000-event replay with slow reads).

## Release 0.11.2 against 0.11.1

0.11.2 is a patch release with one Sonny change (#1481): a lookout's
reconnect goes on after the newest event it handled. Before, it went back
to before the oldest turn under way, and a replay that lagged looped
there. No protocol (107) or schema (116) change, and the daemon is built
from the same sources as 0.11.1's. This measures the lookout, the one
process the change runs in, at the low and high ends. 0.11.1's side is main
at b1d1112, whose Sonny is 0.11.1's (#1480 added only a fixture and docs).
0.11.2's side is #1481's head 089cf3c, which merged unchanged as ffa85f4.
Release builds on one 4-core Linux container, with the same daemon for
both sides. Both Sonny binaries were copied at the same time, and each
one's page cache was dropped before each run. Rounds ran 0.11.1, 0.11.2,
0.11.2, 0.11.1.

`bench/lookout_scale.py --phases idle,load,restart --load-s 20 --deltas 10
--delta-ms 50`, as projects x tasks: 5x9 (50 agents), 100x49 (5,000) and
200x49 (10,000). The restart replays the whole log.

| Size | Measure | 0.11.1 | 0.11.2 |
| --- | --- | ---: | ---: |
| 5x9 | start, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | lookout CPU over load, s | 0.19 / 0.19 | 0.20 / 0.17 |
| 5x9 | note delay p95, ms | 2171 / 2077 | 2088 / 2080 |
| 5x9 | restart replay, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 100x49 | start, s | 0.71 / 0.80 | 0.70 / 0.70 |
| 100x49 | lookout CPU over load, s | 2.62 / 2.78 | 2.63 / 2.72 |
| 100x49 | note delay p95, ms | 3837 / 4210 | 3832 / 3999 |
| 100x49 | restart replay, s | 0.72 / 0.34 | 0.22 / 0.33 |
| 200x49 | start, s | 1.30 / 1.40 | 1.41 / 1.40 |
| 200x49 | lookout CPU over load, s | 3.42 / 3.58 | 3.46 / 3.46 |
| 200x49 | note delay p95, ms | 4905 / 4905 | 5347 / 4282 |
| 200x49 | restart replay, s | 0.95 / 0.56 | 1.05 / 0.58 |
| 200x49 | load peak RSS, MiB | 132.1 / 131.0 | 130.7 / 130.4 |

- **Even at every size.** Every pair overlaps the other side's, and no
  note went untold on either.
- At 100x49, idle CPU read 0.01 and 0.11 s on 0.11.1 and 0.17 and 0.15 s
  on 0.11.2 over 10 s. Six more alternating 20 s idle runs read 0.10, 0.02
  and 0.02 s on 0.11.2 and 0.03, 0.02 and 0.10 s on 0.11.1. The 0.1 s runs
  are the same shape on both sides (peak RSS 70 MiB against 54), so this
  is noise.
- None of these runs lags: a fresh lookout keeps up with its replay. The
  loop is shown by the test the change adds. With 0.11.1's start rule, a
  replay that a lag cuts short every 150 events asks to follow from 100,
  100, 100, 100 and never goes live. With 0.11.2's it asks from 250, 400,
  550, 700 and goes live past the news mark.

The Perf workflow's screen of #1481 against main (`bench.perf_gate`,
GitHub runner): store work per turn is the same. Sonny's lookout rows are
even or lower: CPU per 1k deltas is 9.4 to 7.5 ms at 10x10 and 5.8 to
5.4 ms at 10x100, and note p95 is 2156 to 2102 ms at 10x100 and 2195 to
2312 ms at 100x10. Its one warning, the footprint bench's RSS after a turn
(41.4 to 50.5 MiB), runs only the daemon binary, which is the same on both
sides.

## Release 0.12.0 against 0.11.3

0.12.0 is a minor release, because `sonny automation ls` and `rm` became
`list` and `remove` (#1514). It holds 17 pull requests since 0.11.3. Five
change the daemon:

- `mcp exec` runs in the agent's sandbox (#1527, protocol 108 to 109,
  schema 116 to 117)
- the loop no longer waits on claims (#1519)
- writable folders are taken per command (#1520)
- backups are packed with zstd (#1522)
- `context_limit` (#1526)

The rest change Sonny. #1531 retires the 17 upgrade steps that ended at
0.12.0.

This measures v0.11.3 (25a65e8) against the release commit e651aca. The
build measured was 5b59f34, the same code apart from
`bench/lookout_scale.py`. #1531 also fixed that script to write `agents`
instead of the `bots` key from before 0.10.0, because without the retired
migration head would read no follows. Setup:

- release builds (glibc) on one 4-core Linux container
- each side its own daemon and Sonny, with its own 10,000-agent seed
- base and head alternated
- the page cache dropped before each run

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.11.3 | 0.12.0 |
| --- | ---: | ---: |
| window start, s | 0.099 / 0.111 / 0.104 / 0.107 / 0.115 / 0.121 | 0.096 / 0.124 / 0.084 / 0.106 / 0.085 / 0.075 |
| key p99, ms | 1.21 / 1.74 / 1.15 / 3.7 / 3.37 / 1.93 | 1.18 / 1.38 / 2.67 / 1.75 / 1.07 / 1.71 |
| turn p50, ms | 50.97 / 48.51 / 52.04 / 52.1 / 51.42 / 51.44 | 51.85 / 51.96 / 51.99 / 48.59 / 51.72 / 51.74 |
| turn p99, ms | 55.65 / 56.04 / 57.14 / 59.75 / 53.3 / 53.02 | 63.36 / 56.35 / 56.98 / 55.9 / 55.72 / 55.69 |
| idle daemon PSS, MiB | 18.3 / 18.4 / 18.6 / 18.3 / 18.0 / 18.7 | 18.7 / 18.5 / 18.4 / 19.2 / 18.6 / 18.9 |
| idle window PSS, MiB | 17.1 / 16.4 / 16.8 / 16.7 / 16.8 / 16.9 | 16.7 / 16.8 / 16.8 / 16.4 / 16.8 / 16.8 |
| idle window wakeups, /s | 4.6 / 4.5 / 4.5 / 4.5 / 4.5 / 4.5 | 4.5 / 4.5 / 4.7 / 4.5 / 4.6 / 4.7 |

Even.

- Turn p99 is the slowest of 30 turns. Its median is 55.8 ms on 0.11.3
  and 56.1 ms on 0.12.0, and five of 0.12.0's six readings fall within
  0.11.3's range.
- Idle daemon PSS is about 0.3 MiB higher on 0.12.0, and the two sides'
  ranges overlap.

### High end

`bench.ends --end high --windows 32 --layout spread`, two rounds a side.

| Measure | 0.11.3 | 0.12.0 |
| --- | ---: | ---: |
| turns finished | 7764 / 7491 | 7641 / 7660 |
| scripts finished | 919 / 880 | 902 / 910 |
| windows CPU, % | 5.54 / 6.39 | 5.59 / 5.47 |
| windows PSS, MiB | 189.9 / 190.0 | 172.0 / 171.6 |
| daemon CPU, % | 130.8 / 130.14 | 131.69 / 132.0 |
| daemon PSS, MiB | 37.3 / 37.6 | 37.1 / 37.1 |
| key p50, ms | 1.58 / 1.86 | 1.64 / 1.64 |
| key p99, ms | 10.51 / 11.64 | 13.18 / 12.56 |
| window start p50, ms | 15.29 / 14.48 | 13.95 / 14.46 |
| window start p99, ms | 132.77 / 115.91 | 112.0 / 90.69 |

The 32 windows hold 18 MiB less, about 0.6 MiB each. This is most
likely #1524, which lays out only the changed rows instead of
everything beneath them. Everything else is even. Key p99 is the
slowest key in a run, and 0.11.3's own earlier section read 8.18 to
11.34 ms.

### Lookout

`bench/lookout_scale.py --phases idle,load,restart --load-s 20 --deltas 10
--delta-ms 50`, as projects x tasks: 5x9 (50 agents), 100x49 (5,000) and
200x49 (10,000). Two rounds a side.

| Size | Measure | 0.11.3 | 0.12.0 |
| --- | --- | ---: | ---: |
| 5x9 | start, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | lookout CPU over load, s | 0.27 / 0.24 | 0.26 / 0.24 |
| 5x9 | note delay p95, ms | 2089 / 2079 | 2010 / 2108 |
| 5x9 | restart replay, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | daemon CPU over load, s | 2.38 / 2.47 | 2.33 / 2.31 |
| 100x49 | start, s | 0.8 / 0.8 | 0.8 / 0.8 |
| 100x49 | lookout CPU over load, s | 3.49 / 2.91 | 2.71 / 3.38 |
| 100x49 | note delay p95, ms | 3773 / 3708 | 4040 / 3438 |
| 100x49 | restart replay, s | 0.34 / 0.33 | 0.33 / 0.33 |
| 100x49 | load peak RSS lookout, MiB | 59.9 / 60.1 | 60.4 / 60.1 |
| 100x49 | daemon CPU over load, s | 33.13 / 27.52 | 26.74 / 32.36 |
| 200x49 | start, s | 1.51 / 2.01 | 1.51 / 1.4 |
| 200x49 | lookout CPU over load, s | 4.32 / 4.49 | 4.13 / 4.01 |
| 200x49 | note delay p95, ms | 4704 / 4189 | 4243 / 4353 |
| 200x49 | restart replay, s | 1.06 / 1.06 | 1.06 / 1.06 |
| 200x49 | load peak RSS lookout, MiB | 104.1 / 103.8 | 104.4 / 104.6 |
| 200x49 | daemon CPU over load, s | 38.66 / 39.92 | 36.47 / 36.22 |

- No note went untold on either side.
- Every pair overlaps the other side's.
- Each run's submit p95 is within 80 ms of its note delay p95, so the
  delay comes from the load's own submits.

### First start after the upgrade

#1522 packs the copies kept before a migration with zstd, and checks each
one before the store changes. Its PR measured this on a 1.37 GB store with
5,000 agents:

- the start that migrates takes 10.1 s instead of 5.8 s
- packing uses about 100 MiB during those seconds only
- the copy kept is 382 MB instead of 1,361 MB

Later starts are as before.

## Release 0.12.1 against 0.12.0

0.12.1 is a patch release. It holds every pull request since 0.12.0
(#1532 to #1549 and #1552, #1554, #1544). Protocol goes from 109 to 112
and the schema from 117 to 118. The step to 118 only adds two tables
for script steps (#1544), so no store copy is taken before it (#1537).

This measures v0.12.0 (e651aca) against v0.12.1 (9bb2325). Setup:

- release builds (glibc) on one 4-core Linux container, both sides built
  with `cargo build --release --locked --workspace --bins`
- each side its own daemon and Sonny, with its own 10,000-agent seed
- base and head alternated
- the page cache dropped before each run

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.0 | 0.12.1 |
| --- | ---: | ---: |
| window start, s | 0.051 / 0.052 / 0.043 / 0.042 / 0.043 / 0.052 | 0.057 / 0.063 / 0.043 / 0.044 / 0.049 / 0.048 |
| key p99, ms | 1.1 / 6.57 / 3.08 / 1.07 / 1.2 / 1.28 | 1.36 / 1.2 / 1.68 / 1.32 / 2.97 / 0.95 |
| turn p50, ms | 47.98 / 48.02 / 47.99 / 47.91 / 48.32 / 48.08 | 47.99 / 47.98 / 47.98 / 47.95 / 47.98 / 47.8 |
| turn p99, ms | 51.56 / 51.99 / 50.09 / 50.14 / 52.35 / 52.85 | 51.93 / 51.31 / 48.96 / 49.78 / 50.59 / 48.74 |
| idle daemon PSS, MiB | 18.5 / 18.7 / 18.9 / 18.8 / 18.2 / 19.3 | 19.1 / 19.0 / 18.6 / 18.7 / 18.8 / 18.8 |
| idle window PSS, MiB | 16.7 / 16.6 / 16.0 / 17.0 / 17.0 / 16.3 | 16.7 / 16.5 / 16.6 / 16.4 / 16.5 / 16.7 |
| idle window wakeups, /s | 4.5 / 4.5 / 4.6 / 4.5 / 4.6 / 4.5 | 4.6 / 4.6 / 4.6 / 4.6 / 4.6 / 4.6 |

Even. Every head reading falls within or near base's range; turn p99's
median is 51.8 ms on 0.12.0 and 50.2 ms on 0.12.1.

### High end

`bench.ends --end high --windows 32 --layout spread`, six rounds a side
(two in the first pass, four more alternating head first).

| Measure | 0.12.0 | 0.12.1 |
| --- | ---: | ---: |
| turns finished | 9095 / 9180 / 8920 / 8720 / 8959 / 8871 | 8887 / 9143 / 8854 / 8801 / 8576 / 8942 |
| scripts finished | 1130 / 1138 / 1104 / 1079 / 1105 / 1113 | 1090 / 1139 / 1087 / 1092 / 1039 / 1116 |
| windows CPU, % | 4.69 / 4.24 / 4.74 / 4.94 / 4.34 / 4.49 | 4.74 / 4.65 / 4.7 / 4.74 / 4.83 / 4.88 |
| windows PSS, MiB | 171.6 / 171.9 / 172.2 / 171.7 / 172.5 / 172.2 | 172.4 / 173.0 / 172.8 / 173.0 / 172.5 / 173.2 |
| daemon CPU, % | 134.94 / 135.99 / 135.95 / 133.8 / 135.48 / 135.07 | 136.32 / 136.04 / 135.54 / 135.08 / 135.29 / 134.68 |
| daemon PSS, MiB | 38.1 / 37.5 / 38.0 / 38.0 / 37.6 / 37.6 | 37.7 / 37.6 / 37.9 / 37.9 / 38.9 / 37.5 |
| key p50, ms | 1.19 / 1.05 / 1.19 / 1.32 / 1.19 / 1.21 | 1.04 / 1.16 / 1.36 / 1.29 / 1.48 / 1.18 |
| key p99, ms | 10.07 / 8.74 / 8.29 / 14.47 / 8.01 / 9.7 | 16.96 / 14.78 / 10.24 / 8.83 / 11.1 / 10.1 |
| window start p50, ms | 10.33 / 18.3 / 11.77 / 13.05 / 12.29 / 12.31 | 11.87 / 19.66 / 12.54 / 11.72 / 10.58 / 13.19 |
| window start p99, ms | 49.27 / 49.72 / 49.11 / 48.07 / 53.29 / 49.59 | 49.14 / 48.31 / 49.37 / 56.84 / 47.82 / 49.79 |

- **Key p99** read 17.0 and 14.8 ms on 0.12.1's first two rounds against
  10.1 and 8.7 ms, so four more rounds a side were run. Over six, the
  medians are 9.2 and 10.7 ms and the ranges overlap (0.12.0 reached 14.5,
  0.12.1 went down to 8.8). The 0.12.0 section above read 12.6 to 13.2 ms
  for 0.12.0 itself. Key p99 is the slowest of 300 keys in a run.
- **Windows PSS** is higher in every round, by 0.9 MiB at the median
  across 32 windows (about 27 KiB a window). Windows CPU's median is 4.74%
  against 4.59%, and the ranges overlap.
- Turns and scripts finished are 0.8% and 1.6% lower at the median, within
  each other's ranges. Daemon CPU and PSS are even.

### Lookout

`bench/lookout_scale.py --phases idle,load,restart --load-s 20 --deltas 10
--delta-ms 50`, as projects x tasks: 5x9 (50 agents), 100x49 (5,000) and
200x49 (10,000). Two rounds a side, and five at 200x49.

| Size | Measure | 0.12.0 | 0.12.1 |
| --- | --- | ---: | ---: |
| 5x9 | start, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | lookout CPU over load, s | 0.18 / 0.19 | 0.16 / 0.18 |
| 5x9 | note delay p95, ms | 2069 / 2064 | 2006 / 2108 |
| 5x9 | restart replay, s | 0.1 / 0.1 | 0.1 / 0.1 |
| 5x9 | daemon CPU over load, s | 1.74 / 1.88 | 1.79 / 1.85 |
| 100x49 | start, s | 0.2 / 0.2 | 0.2 / 0.2 |
| 100x49 | lookout CPU over load, s | 2.93 / 2.84 | 2.91 / 3.08 |
| 100x49 | note delay p95, ms | 3993 / 3357 | 3799 / 4033 |
| 100x49 | restart replay, s | 0.22 / 0.23 | 0.24 / 0.23 |
| 100x49 | load peak RSS lookout, MiB | 60.8 / 60.7 | 60.4 / 60.5 |
| 100x49 | daemon CPU over load, s | 32.9 / 30.61 | 32.81 / 33.49 |
| 200x49 | start, s | 0.4 / 0.4 / 0.57 / 0.4 / 0.4 | 0.4 / 0.5 / 0.5 / 0.6 / 0.5 |
| 200x49 | lookout CPU over load, s | 3.38 / 3.28 / 3.62 / 3.79 / 3.43 | 3.41 / 3.63 / 3.82 / 3.91 / 3.37 |
| 200x49 | note delay p95, ms | 5149 / 4338 / 5054 / 5424 / 4929 | 5408 / 4966 / 6321 / 4682 / 5188 |
| 200x49 | restart replay, s | 0.44 / 0.56 / 0.56 / 0.55 / 0.44 | 0.46 / 0.68 / 0.44 / 0.56 / 0.46 |
| 200x49 | load peak RSS lookout, MiB | 105.1 / 104.5 / 104.2 / 103.8 / 103.5 | 105.5 / 104.5 / 104.6 / 104.2 / 104.6 |
| 200x49 | daemon CPU over load, s | 32.87 / 31.59 / 33.81 / 35.5 / 33.81 | 34.07 / 34.68 / 36.06 / 37.77 / 32.93 |

- No note went untold on either side, and every load ran the same 29,400
  turns at 200x49.
- At 200x49 the daemon's CPU over the load was higher in the first two
  rounds, so three more were run. Over five, the medians are 33.8 and
  34.7 s (+2.6%), and the ranges overlap. The start's median is 0.4 and
  0.5 s, lookout CPU's 3.43 and 3.63 s, also overlapping.
- Each run's submit p95 is within 20 ms of its note delay p95, so the
  delay comes from the load's own submits.

### Store test

`tests/test_release_stores.py` with the 0.12.1 fixture
(`tests/fixtures/store-v0.12.1.sql`, made from the published daemon) and
0.12.0's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes.

## Release 0.12.2 against 0.12.1

0.12.2 is a patch release. It holds every pull request since 0.12.1
(#1557 to #1563, #1565 to #1569 and #1571). Protocol goes from 112 to 114
and the schema from 118 to 120. Both steps only add (#1565 a companion
field, #1562 the cut-reply mark), so no store copy is taken before them.

This measures v0.12.1 (9bb2325) against v0.12.2 (d567898). Setup:

- release builds (glibc) on one 4-core Linux container, both sides built
  with `cargo build --release --locked --workspace --bins`, each in its own
  worktree and target folder
- each side its own daemon and Sonny, with its own 10,000-agent seed
- base and head alternated
- the page cache dropped before each run

### Low end

`bench.ends --end low`, twelve rounds a side (six, then six more).

| Measure | 0.12.1 | 0.12.2 |
| --- | ---: | ---: |
| window start, s | 0.047 / 0.05 / 0.041 / 0.043 / 0.047 / 0.048 / 0.072 / 0.053 / 0.04 / 0.049 / 0.043 / 0.045 | 0.051 / 0.06 / 0.048 / 0.053 / 0.051 / 0.047 / 0.05 / 0.051 / 0.046 / 0.055 / 0.047 / 0.042 |
| key p99, ms | 1.37 / 2.63 / 0.95 / 0.97 / 2.21 / 1.09 / 1.13 / 1.14 / 1.05 / 1.17 / 1.15 / 1.44 | 1.05 / 2.92 / 1.35 / 1.22 / 1.73 / 1.02 / 1.36 / 1.73 / 1.41 / 0.99 / 4.85 / 0.97 |
| turn p50, ms | 48.07 / 47.99 / 47.84 / 47.82 / 47.77 / 48.0 / 48.0 / 47.99 / 47.98 / 48.02 / 48.0 / 48.06 | 48.04 / 48.13 / 48.03 / 47.99 / 48.06 / 47.84 / 48.05 / 47.98 / 48.06 / 48.01 / 47.97 / 47.92 |
| turn p99, ms | 52.05 / 60.13 / 50.41 / 53.0 / 49.82 / 52.55 / 52.59 / 49.35 / 51.05 / 51.97 / 52.47 / 56.59 | 51.68 / 66.57 / 54.64 / 52.24 / 52.17 / 70.67 / 49.4 / 48.85 / 51.06 / 48.46 / 52.96 / 51.64 |
| idle daemon PSS, MiB | 18.7 / 19.2 / 18.9 / 19.2 / 19.2 / 19.1 / 18.8 / 18.8 / 18.5 / 18.5 / 19.7 / 19.5 | 19.5 / 19.4 / 19.8 / 19.2 / 19.3 / 19.9 / 19.3 / 19.6 / 19.3 / 19.4 / 18.6 / 18.7 |
| idle window PSS, MiB | 16.5 / 16.8 / 16.7 / 16.6 / 16.4 / 16.6 / 16.6 / 16.8 / 16.7 / 16.7 / 16.1 / 16.3 | 16.9 / 16.4 / 16.3 / 16.3 / 16.9 / 17.1 / 16.2 / 17.1 / 16.7 / 16.4 / 16.7 / 16.3 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.5 / 4.6 / 4.6 / 4.5 / 4.5 / 4.5 / 4.6 / 4.5 / 4.5 / 4.5 | 4.6 / 4.6 / 4.5 / 4.6 / 4.5 / 4.7 / 4.5 / 4.5 / 4.6 / 4.6 / 4.6 / 4.6 |

- **Turn p99** read 66.6 and 70.7 ms in two of 0.12.2's first six rounds,
  so six more a side were run. Over twelve, the medians are 52.3 ms on
  0.12.1 and 51.9 ms on 0.12.2; 0.12.1 reached 60.1 itself. Turn p50 is
  48.0 on both.
- **Idle daemon PSS** reads 19.0 and 19.35 MiB at the median (+0.35 MiB);
  the ranges overlap (18.5 to 19.7 against 18.6 to 19.9).
- Key p99's medians are 1.15 and 1.35 ms, with overlapping ranges; one
  0.12.2 round read 4.85 ms. Window start and the idle window are even.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.1 | 0.12.2 |
| --- | ---: | ---: |
| turns finished | 8481 / 8593 / 8548 / 8740 | 8687 / 8513 / 8491 / 8441 |
| scripts finished | 1029 / 1037 / 1044 / 1065 | 1050 / 1041 / 1039 / 1025 |
| windows CPU, % | 4.69 / 5.13 / 5.09 / 4.9 | 4.99 / 4.95 / 5.28 / 5.08 |
| windows PSS, MiB | 171.2 / 171.7 / 173.0 / 172.4 | 172.9 / 172.7 / 172.9 / 173.5 |
| daemon CPU, % | 141.28 / 139.69 / 139.9 / 138.28 | 141.45 / 138.51 / 139.95 / 139.62 |
| daemon PSS, MiB | 38.2 / 37.9 / 37.4 / 37.1 | 38.2 / 37.7 / 37.2 / 37.9 |
| key p50, ms | 1.33 / 1.63 / 1.83 / 1.5 | 1.62 / 1.37 / 1.67 / 1.51 |
| key p99, ms | 11.49 / 17.38 / 11.96 / 10.58 | 13.04 / 13.04 / 11.28 / 13.25 |
| window start p50, ms | 17.4 / 11.4 / 11.45 / 14.29 | 13.09 / 11.21 / 12.41 / 11.86 |
| window start p99, ms | 48.37 / 50.11 / 50.19 / 47.07 | 55.77 / 49.8 / 49.38 / 48.13 |

- **Windows PSS** is 172.05 and 172.9 MiB at the median, +0.85 MiB across
  32 windows (about 27 KiB a window), the same step 0.12.1 measured.
- Key p99's medians are 11.7 and 13.0 ms; 0.12.1 reached 17.4. Turns,
  scripts, daemon CPU and PSS, and window start are even.

### Lookout

`bench/lookout_scale.py --phases idle,load,restart --load-s 20 --deltas 10
--delta-ms 50`, as projects x tasks: 5x9 (50 agents), 100x49 (5,000) and
200x49 (10,000). Three rounds a side.

| Size | Measure | 0.12.1 | 0.12.2 |
| --- | --- | ---: | ---: |
| 5x9 | start, s | 0.1 / 0.1 / 0.1 | 0.1 / 0.1 / 0.1 |
| 5x9 | lookout CPU over load, s | 0.18 / 0.18 / 0.19 | 0.18 / 0.19 / 0.17 |
| 5x9 | note delay p95, ms | 1927 / 2140 / 2142 | 1952 / 2120 / 2068 |
| 5x9 | restart replay, s | 0.1 / 0.1 / 0.1 | 0.1 / 0.1 / 0.1 |
| 5x9 | daemon CPU over load, s | 1.82 / 1.99 / 1.78 | 1.87 / 1.9 / 1.73 |
| 100x49 | start, s | 0.2 / 0.2 / 0.2 | 0.2 / 0.3 / 0.2 |
| 100x49 | lookout CPU over load, s | 3.16 / 3.08 / 2.89 | 2.66 / 3.05 / 2.9 |
| 100x49 | note delay p95, ms | 3984 / 3763 / 4073 | 3802 / 3862 / 3872 |
| 100x49 | restart replay, s | 0.34 / 0.34 / 0.23 | 0.23 / 0.23 / 0.34 |
| 100x49 | load peak RSS lookout, MiB | 60.6 / 61.0 / 60.3 | 60.9 / 60.3 / 60.5 |
| 100x49 | daemon CPU over load, s | 35.06 / 33.74 / 30.63 | 28.63 / 33.45 / 30.74 |
| 200x49 | start, s | 0.5 / 0.5 / 0.4 | 0.4 / 0.4 / 0.4 |
| 200x49 | lookout CPU over load, s | 3.84 / 3.79 / 3.52 | 3.88 / 3.72 / 3.9 |
| 200x49 | note delay p95, ms | 4946 / 4744 / 5341 | 5391 / 5341 / 4954 |
| 200x49 | restart replay, s | 0.56 / 0.55 / 0.46 | 0.57 / 0.55 / 0.57 |
| 200x49 | load peak RSS lookout, MiB | 104.5 / 104.2 / 105.1 | 103.8 / 104.4 / 104.6 |
| 200x49 | daemon CPU over load, s | 36.25 / 36.55 / 35.06 | 37.05 / 36.14 / 37.83 |

- No note went untold on either side; every 200x49 load ran 29,400 turns.
- At 200x49 the daemon's CPU over the load is 36.25 and 37.05 s at the
  median (+2%), with overlapping ranges; at 100x49 it is 33.7 and 30.7 s.
  Everything else is even.

### Store test

`tests/test_release_stores.py` with the 0.12.2 fixture
(`tests/fixtures/store-v0.12.2.sql`, made from the published daemon) and
0.12.1's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes.

## Release 0.12.3 against 0.12.2

0.12.3 is a patch release. It holds every pull request since 0.12.2
(#1570, #1574 to #1584, #1586 to #1591, #1593 to #1595, #1597 to #1604
and #1607 to #1614). Protocol goes from 114 to 117 and the schema from 120
to 123. Step 122 (#1581, long-context pricing) changes rows, so the daemon
copies the store before migrating; 121 (#1570, tool sets) and 123 (#1578,
a turn's end by an act) only add.

This measures v0.12.2 (d567898) against v0.12.3 (3edcefd). Setup:

- release builds (glibc) on one 4-core Linux container, each side built
  with `cargo build --release --locked --bin agent`, then `-p sonny --bin
  sonny`, in its own worktree and target folder; the binaries differ
- each side its own daemon and Sonny, with its own 10,000-agent seed
- base and head alternated, both sides' binaries copied fresh and the page
  cache dropped before each run

The wider pre-release review (main edd24c2 against v0.12.2, same method,
the lookout and tool host counted as their own processes) is summarized
under "Before the release" below; the commits after edd24c2 (#1607 to
#1614) touch none of its measured paths except the ask reads of #1607 and
#1613, which the low and high ends here cover.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.2 | 0.12.3 |
| --- | ---: | ---: |
| window start, s | 0.125 / 0.048 / 0.044 / 0.047 / 0.043 / 0.042 | 0.057 / 0.052 / 0.044 / 0.042 / 0.057 / 0.052 |
| key p99, ms | 1.56 / 1.87 / 1.83 / 1.53 / 1.64 / 1.14 | 2.34 / 2.92 / 1.93 / 1.52 / 1.87 / 1.92 |
| turn p50, ms | 48.04 / 48.03 / 48.03 / 47.98 / 48.01 / 48.03 | 47.97 / 47.99 / 48.01 / 47.88 / 47.99 / 47.94 |
| turn p99, ms | 51.87 / 48.53 / 48.98 / 52.75 / 52.43 / 48.77 | 51.9 / 53.83 / 50.08 / 50.43 / 51.82 / 49.15 |
| idle daemon PSS, MiB | 18.3 / 18.7 / 18.5 / 18.5 / 18.0 / 18.0 | 17.6 / 17.7 / 17.9 / 18.2 / 18.3 / 18.2 |
| idle window PSS, MiB | 16.3 / 16.9 / 16.4 / 16.7 / 16.4 / 16.2 | 16.4 / 16.6 / 16.6 / 16.2 / 16.4 / 16.2 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.5 / 4.6 / 4.6 / 4.6 | 4.5 / 4.6 / 4.5 / 4.6 / 4.5 / 4.6 |

- **Window start** is 45 and 52 ms at the median (+7 ms). The window draws
  its composer before any daemon reply, so this is Sonny's own start work;
  the pre-release review measured the same +3 to +6 ms on the composer's
  first draw.
- Key p99's medians are 1.6 and 1.9 ms, with overlapping ranges. Turns,
  the idle daemon and the idle window are even.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.2 | 0.12.3 |
| --- | ---: | ---: |
| turns finished | 8808 / 9177 / 9355 / 9402 | 8780 / 8894 / 9214 / 9329 |
| scripts finished | 1075 / 1121 / 1154 / 1175 | 1063 / 1092 / 1131 / 1159 |
| windows CPU, % | 4.68 / 4.09 / 4.24 / 3.89 | 4.69 / 4.44 / 4.14 / 3.79 |
| windows PSS, MiB | 172.9 / 171.9 / 172.6 / 172.5 | 154.8 / 154.5 / 154.2 / 155.1 |
| daemon CPU, % | 139.32 / 140.21 / 139.76 / 140.24 | 139.06 / 137.86 / 139.44 / 141.67 |
| daemon PSS, MiB | 37.2 / 36.9 / 37.0 / 37.0 | 36.4 / 37.5 / 36.1 / 38.4 |
| key p50, ms | 1.17 / 0.95 / 0.9 / 0.97 | 1.31 / 1.08 / 0.89 / 0.97 |
| key p99, ms | 8.63 / 9.42 / 7.64 / 7.77 | 9.77 / 8.52 / 7.21 / 9.79 |
| window start p50, ms | 21.52 / 11.3 / 14.05 / 24.75 | 18.11 / 16.89 / 20.49 / 16.81 |
| window start p99, ms | 48.88 / 48.14 / 49.03 / 49.97 | 51.31 / 53.92 / 49.31 / 52.04 |

- **Windows PSS** is 172.55 and 154.65 MiB at the median: 32 windows use
  18 MiB (10%) less.
- Turns finished are 9,266 and 9,054 at the median (-2%), with overlapping
  ranges; both sides rose round by round. Over eight rounds the pre-release
  review found turns and scripts within 1%. Daemon CPU and PSS, key times
  and window start are even.

### Before the release

From the pre-release review (main edd24c2 against v0.12.2), better past
noise unless marked:

- **Memory**: the tool host 80 to 42 MiB under load (-47%), all windows
  -10 to -12% at 32, 100 and 200 windows; daemon PSS +0.4 to +1.7 MiB
  (small); idle lookout +0.45 MiB (#1579 keeps agent events in memory).
- **Daemon**: agent listing at 1,000 / 5,000 / 10,000 agents 11 / 55 / 107
  to 6 / 26 / 55 ms (#1598); `ask` list page 184 to 117 ms at 5,000
  agents; /switch and Projects cost the daemon 68 to 73% less CPU.
- **Sonny at 10,000 agents**: conversation shown at start 123 to 72 ms,
  Projects first open 213 to 132 ms (Projects open p99 -19 to -46% with
  hub windows), tool host restart 9.9 to 7.7 s.
- **Lookout** (watch): CPU under 200x49 load 5.82 to 6.30 s for the same
  work (+8%), from #1579 and #1587 over several code paths; note delay p50
  / p95 3.05 / 4.19 to 3.28 / 4.33 s with overlapping ranges; start and
  restart 25% faster.
- **Watch, small**: /usage first window CPU +14%, the sky's window CPU
  +11% with overlapping ranges, composer first draw +3 to +6 ms.

### Store test

`tests/test_release_stores.py` with the 0.12.3 fixture
(`tests/fixtures/store-v0.12.3.sql`, made from the published daemon) and
0.12.2's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. A store already on tool sets (schema 121
and later) keeps them, so the check that going back past sets turns each
agent's choice into its own list now runs only for older fixtures.

## A faster tier falls back to standard on capacity errors

Measured 2026-11-28 in a 4-CPU cloud container, as the Perf workflow runs
it (`bench/perf_gate.py`): main at 98d7abc against this branch, two
alternating rounds each of `bench.admission_burst` (5 runs),
`bench.completion_burst` (5), `bench.footprint` (2) and `bench.lifecycle`
(32-bot socket echo). The Sonny screen was left out: the change is the
daemon's alone. Both binaries were built from one target folder and
checked to differ.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 37.768 | 38.667 | +2.4% |
| admission | burst submit p99, ms | 5.521 | 5.427 | -1.7% |
| completion | release to terminal p99, ms | 12.962 | 13.343 | +2.9% |
| footprint | idle RSS, MiB | 17.91 | 17.992 | +0.5% |
| footprint | per idle bot, KiB | 2.08 | 1.97 | -5.3% |
| footprint | RSS after a turn each, MiB | 34.115 | 33.336 | -2.3% |
| footprint | CPU per turn, ms | 0.968 | 0.918 | -5.2% |
| footprint | written to disk per turn, KiB | 45.22 | 46.2 | +2.2% |
| lifecycle | CPU, s | 0.625 | 0.585 | -6.4% |
| lifecycle | p95 turn, ms | 596.684 | 586.147 | -1.8% |
| lifecycle | peak RSS, MiB | 27.668 | 27.744 | +0.3% |

- **Store work per turn is the same** (the gate counts it: no failure), and
  nothing is past the gate's 15%; every change is within run-to-run noise.
- A call at standard, as every bench bot's, adds one check of the bot's
  speed per attempt and takes no lock. A call at a faster tier takes one
  uncontended lock per attempt to read its tier's cooldown, and one when it
  is served, to start the ladder over; the cooldowns are a map by model,
  kept in memory and shared by the provider's clones, holding only models
  whose tier capacity refused.

## A command step hands its script each stream whole

2026-11-29, Linux container, release builds of main 98d7abc and this
branch, alternating. A foreground `shell` step's reply now carries each
stream whole, up to what one reply line carries, where main's carried the
model's 64 KiB start and end; past that a stream is `null` and named.
Objective: a script reads a command's output as data, whole. Guardrails:
echo steps and fleet step throughput unchanged; the store unchanged (2.0
store jobs a step, as before); memory bounded by the 1 MiB reply.

`bench.big_steps` (new), one bot, 30 steps a case after 3 warm-ups, two
rounds each side (p50 ms, peak RSS MiB, reply bytes):

| Case | main p50 | head p50 | main peak | head peak | main reply | head reply |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| echo | 0.87 to 0.93 | 1.03 to 1.26 | 20.5 | 20.7 | 81 | 81 |
| `seq 1 60000` (349 KB) | 6.8 to 8.0 | 12.5 to 14.5 | 24.0 | 25.6 | 90,342 | 469,099 |
| 700 KB stdout | 6.4 to 7.1 | 12.8 to 14.7 | 22.7 | 24.5 | 65,868 | 700,205 |
| 700 KB each stream | 10.5 to 11.2 | 17.7 to 20.1 | 24.0 | 25.6 | 131,556 | 700,275 |
| 3 MB stdout, no outputs folder | 74.0 to 76.6 | 76.8 to 77.8 | 30.5 | 27.7 | 65,929 | 278 |
| 349 KB, outputs folder | 6.6 | 11.9 to 12.9 | 21.6 | 22.9 | 90,423 | 469,180 |
| 3 MB, outputs folder | 81.0 to 81.4 | 79.5 to 81.4 | 26.4 | 26.3 | 65,950 | 372 |

- **A step that now carries 5 to 10 times the bytes takes about 5 to 7 ms
  more through this Python harness,** whose stdio client parses and
  queues every line. Peak memory is up 1 to 2 MiB while one runs: the
  whole copy taken before the store packs it.
- **Where the time goes,** timed on a bare socket (send to first byte,
  first to last byte, the client's `json.loads`, `bench.step_stages`; medians of six
  alternating rounds, 30 steps each, after the two changes below):

  | Step | Daemon, main to head | Transfer, added | Client parse, main to head |
  | --- | ---: | ---: | ---: |
  | 349 KB stdout (`seq`) | 6.96 to 8.88 ms (+1.92) | +0.23 | 0.39 to 2.00 (+1.62) |
  | 700 KB stdout | 6.94 to 8.61 ms (+1.67) | +0.47 | 0.14 to 1.52 (+1.39) |
  | 10 KB stdout | 4.42 to 4.19 ms (-0.23) | 0 | 0 |

  What the daemon adds is copying and escaping the bytes: the whole copy
  taken before the store packs it (0.04 to 0.15 ms for 470 KB), the
  output's JSON text (0.5 ms), and that text escaped into the reply line
  (0.6 ms), since the protocol carries a tool's output as a string.
- **Two changes made it faster** (George, 11-29: "if we can do faster,
  let's do faster"). The reply's size is counted from a byte table
  (`escaped_twice`, 0.33 to 0.06 ms for 470 KB). The reply line is written
  off the runtime thread in one pass (`framed`: the output serialized
  straight into the line's escaping writer) and sent as a ready frame,
  where before it was a value the session copied twice and encoded on
  the runtime thread every bot shares. Together they took the daemon's
  share from about +3 ms to about +1.8 ms.
- **Past the reply, no cost:** a 3 MB stream replies in a few hundred
  bytes, naming its file or its store copy, as fast as main.
- **Echo steps are unchanged.** `bench.steps_fleet` at 1,000 bots, 5
  steps each, six rounds each side: step p50 145 to 172 ms (main) against
  141 to 177 (head), p99 170 to 203 against 171 to 213, peak RSS 88 to 93
  MiB against 87 to 92, daemon thread CPU share 0.38 to 0.52 against 0.40
  to 0.49, 2.0 store jobs a step on both.

The four matched screens, as the Perf workflow runs them (`bench.perf_gate`
over two alternating rounds, admission four), main 98d7abc against this
branch:

| Bench | Measure | main | head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 31.58 | 35.805 | +13.4% |
| admission | burst submit p99, ms | 3.948 | 4.668 | +18.3% |
| completion | release to terminal p99, ms | 12.342 | 11.303 | -8.4% |
| footprint | idle RSS, MiB | 17.971 | 18.082 | +0.6% |
| footprint | per idle bot, KiB | 2.022 | 1.696 | -16.1% |
| footprint | RSS after a turn each, MiB | 38.24 | 35.777 | -6.4% |
| footprint | CPU per turn, ms | 0.796 | 0.852 | +7.0% |
| footprint | written to disk per turn, KiB | 48.672 | 47.164 | -3.1% |
| lifecycle | CPU, s | 0.625 | 0.58 | -7.2% |
| lifecycle | p95 turn, ms | 586.463 | 585.551 | -0.2% |
| lifecycle | peak RSS, MiB | 27.873 | 27.598 | -1.0% |

- **Store work is the same on every screen** (the gate's one failing
  measure), and the gate warns on nothing: no head median past 15% has its
  best run worse than main's worst.
- Admission (creates and submits, no tool runs, so none of this code) moves
  most with the shared container: its lone-submit CPU spans 24 to 46 ms on
  main and 25 to 54 on the branch over 20 runs each, and after two rounds
  read +20% and +32%, after four +13% and +18%.

## Blank text left out inside tool results

The request filter from #1147 now also leaves whitespace-only text blocks
out of a `tool_result` block's content array, where a tool's words sit
beside its pictures. A result left with nothing goes as `""`. The quick
search for text that could be blank now runs on each block too, so a
picture is never parsed. Microbenchmark of `without_blank_text` per item,
release build, main (98d7abc) against the head in the same binary, median
of 5 runs of 20,000 calls, Linux x86_64, 2026-11-29:

| Item | Bytes | Main | Head |
| --- | ---: | ---: | ---: |
| Text, nothing that could be blank | 4,058 | 3,268 ns | 3,260 ns |
| Tool result as a string | 4,081 | 3,268 ns | 3,247 ns |
| Text starting with a space, and a tool call | 4,115 | 1,642 ns | 1,613 ns |
| Tool result: words starting with a space, a 40 KB picture | 44,186 | 12,698 ns | 15,720 ns |
| Tool result: blank words, a 40 KB picture | 40,186 | 11,751 ns (sent, refused) | 18,327 ns (left out) |

Only a tool result with pictures and words that could be blank pays for
the extra read, about 3 µs per item. A result whose words are blank costs
more because it is rewritten, and main sent it as it was, which the API
refused.

The matched screen from the CI Perf job (`bench/perf_gate.py`), base main
(98d7abc) against the head (1c01189, the same code as here), release build,
synthetic model, the CI runner, 2026-11-29:

| Screen | Row | Main | Head | Change |
| --- | --- | ---: | ---: | ---: |
| `bench.admission_burst` | Lone submit CPU | 26.371 ms | 26.490 ms | +0.5% |
| `bench.admission_burst` | Burst submit p99 | 2.907 ms | 2.917 ms | +0.3% |
| `bench.completion_burst` | Release to terminal p99 | 7.000 ms | 7.120 ms | +1.7% |
| `bench.footprint` | Idle RSS | 17.949 MiB | 18.076 MiB | +0.7% |
| `bench.footprint` | Per idle bot | 1.998 KiB | 2.064 KiB | +3.3% |
| `bench.footprint` | RSS after a turn each | 43.215 MiB | 50.520 MiB | +16.9% |
| `bench.footprint` | CPU per turn | 0.640 ms | 0.671 ms | +4.9% |
| `bench.lifecycle` | Daemon CPU | 0.365 s | 0.370 s | +1.4% |
| `bench.lifecycle` | Turn p95 | 573.013 ms | 574.558 ms | +0.3% |
| `bench.lifecycle` | Peak RSS | 27.527 MiB | 27.738 MiB | +0.8% |

Store jobs per turn are unchanged on every screen, and the gate passed with
no warning. The gate warns only when the head's median is 15% past the
base's and its best run is worse than the base's worst. "RSS after a turn
each" moved +16.9% with no warning, so its runs overlap the base's. The same
row moved -10.2% on #1147's screen. None of these screens' requests holds a
tool result with pictures, so the filter takes its quick search and copies
every item as before.

## OpenAI's speed tiers from the provider's listing (#1445)

The Perf workflow's screen on e818263 (main at 9674986 against this
branch, on a GitHub runner, as `bench/perf_gate.py` runs it), which passed:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 32.07 | 31.189 | -2.7% |
| admission | burst submit p99, ms | 3.361 | 3.382 | +0.6% |
| completion | release to terminal p99, ms | 9.011 | 8.888 | -1.4% |
| footprint | idle RSS, MiB | 18.299 | 18.164 | -0.7% |
| footprint | per idle bot, KiB | 1.94 | 2.006 | +3.4% |
| footprint | RSS after a turn each, MiB | 38.322 | 52.539 | +37.1% |
| footprint | CPU per turn, ms | 0.762 | 0.816 | +7.1% |
| footprint | written to disk per turn, KiB | 49.328 | 54.844 | +11.2% |
| sonny | quiet window CPU, ms/s | 0.2 | 0.585 | +192.5% |
| lifecycle | CPU, s | 0.475 | 0.455 | -4.2% |
| lifecycle | p95 turn, ms | 577.262 | 577.824 | +0.1% |
| lifecycle | peak RSS, MiB | 27.646 | 27.986 | +1.2% |

(The Sonny rows not shown are within 10%, most of them lower.)

The footprint rows were measured again, 2026-11-29 in a 4-CPU cloud
container: the same two commits, built from one target folder and checked
to differ, three alternating rounds of `bench.footprint --repeat 2` (6 runs
each):

| Measure | Base median (range) | Head median (range) | Change |
| --- | ---: | ---: | ---: |
| idle RSS, MiB | 18.10 (16.62 to 18.21) | 18.11 (17.86 to 18.22) | +0.1% |
| RSS after a turn each, MiB | 34.31 (32.64 to 51.11) | 34.64 (32.43 to 38.35) | +1.0% |
| CPU per turn, ms | 0.944 (0.881 to 1.027) | 0.953 (0.883 to 1.076) | +1.0% |
| written to disk per turn, KiB | 48.13 (44.06 to 64.20) | 47.06 (45.03 to 51.01) | -2.2% |

- **The footprint rows are runner noise.** Head's whole range lies inside
  base's, and one base run read 51.1 MiB after its turns and 64.2 KiB a
  turn, the size of the runner's head read. Main's own screens on other pull
  requests the same night read 37.4 to 57.5 MiB after a turn and 49.5 to
  71.6 KiB a turn. Store work per turn is the same (the gate counts it).
- **Quiet window CPU is the 10 ms tick.** Other screens that night read
  0.195, 0.385, 0.39, 0.58 and 0.6 ms/s on either side.
- A turn that asks a model's tiers with no listing that named any reads one
  relaxed atomic before the daemon's list, as before. Once a listing has
  named tiers, it takes an uncontended read lock and a map lookup by model
  id: about 10 to 25 ns more per lookup, timed on `speed_for` in a release
  build. The listing keeps one tier set per offered model, replaced whole
  when a listing answers, and nothing reaches the store.

## Bedrock GPT is asked for a reply without maxLength (#1470)

The Perf workflow's matched screen on d7fb03c against its base 3845c7b
(2026-11-29, GitHub `ubuntu-24.04`, two alternating rounds per side) passed:

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.706 | 39.241 | -1.2% |
| admission | burst submit p99, ms | 4.756 | 4.831 | +1.6% |
| completion | release to terminal p99, ms | 12.243 | 11.96 | -2.3% |
| footprint | idle RSS, MiB | 17.76 | 18.07 | +1.7% |
| footprint | per idle bot, KiB | 1.994 | 1.958 | -1.8% |
| footprint | RSS after a turn each, MiB | 42.436 | 39.297 | -7.4% |
| footprint | CPU per turn, ms | 1.054 | 1.03 | -2.2% |
| footprint | written to disk per turn, KiB | 53.482 | 46.518 | -13.0% |
| lifecycle | CPU, s | 0.6 | 0.595 | -0.8% |
| lifecycle | p95 turn, ms | 581.282 | 579.804 | -0.3% |
| lifecycle | peak RSS, MiB | 27.84 | 27.656 | -0.7% |

(The Sonny rows are within 3%, apart from quiet-window CPU, the 10 ms tick,
lower on head.)

- None of these workloads goes to a Bedrock endpoint or asks for an output
  schema, so on them `prefix()` reads one bool more per round. The footprint
  rows that moved lower are runner noise, as the screens above found.
- On Bedrock's OpenAI routes a round whose turn has an output schema parses
  that schema (at most `MAX_OUTPUT_SCHEMA_BYTES`) and walks it once, copying
  only nodes it changes. It is the request's own schema, which the same
  round already copies into the body, and nothing reaches the store.

## The model's window is the input limit (#1495)

2026-12-01, a 4-CPU cloud container, release builds of main (22cfd15) and
this change (f6094c3), each run alternating with the other, synthetic model.
Medians, with the range of the runs.

`bench.fleet_screen` (create, a burst through `--max-active 1024` with 500 ms
replies, half the agents parked on one anchor, then a kill and restart),
three rounds at 50 agents and six at 5,000 and 10,000:

| Agents | Measure | Main | This change |
| --- | --- | ---: | ---: |
| 50 | turns/s | 80.8 (78.6 to 82.0) | 81.3 (80.5 to 82.0) |
| | turn p95, ms | 516 (516 to 518) | 516 (516 to 521) |
| | RSS parked, MiB | 22.4 (22.2 to 22.7) | 22.7 (22.4 to 22.9) |
| | restart settled, s | 0.42 (0.41 to 0.42) | 0.41 (0.41 to 0.42) |
| 5,000 | turns/s | 414 (386 to 422) | 400 (373 to 422) |
| | turn p95, ms | 516 (516 to 555) | 517 (516 to 518) |
| | RSS parked, MiB | 43.4 (42.5 to 47.4) | 43.8 (41.8 to 45.6) |
| | parked drain, s | 2.71 (2.52 to 2.86) | 2.88 (2.69 to 3.64) |
| | restart settled, s | 2.51 (2.17 to 2.74) | 2.61 (2.38 to 2.82) |
| 10,000 | turns/s | 390 (374 to 409) | 412 (402 to 436) |
| | turn p95, ms | 518 (516 to 518) | 517 (516 to 517) |
| | RSS parked, MiB | 43.9 (43.4 to 45.5) | 45.4 (44.4 to 46.8) |
| | parked drain, s | 5.69 (5.51 to 6.57) | 5.36 (5.06 to 5.82) |
| | restart settled, s | 2.56 (2.30 to 3.00) | 2.38 (2.04 to 2.83) |
| | RSS settled, MiB | 38.7 (33.2 to 40.7) | 34.6 (29.6 to 46.0) |

`bench.long_history --items 10000` (64 KiB window), three rounds: a turn
13.9 ms (13.1 to 14.4) on main, 12.9 ms (10.8 to 15.3) here; a forked turn
50.9 (50.0 to 51.3) and 51.7 (49.9 to 53.4); the history read 120.1 (120.1
to 124.1) and 111.4 (111.3 to 117.8).

The Perf workflow's screen passed. Its completion p99 (+6.6%) and written
to disk per turn (+5.6%) rows were measured again here, three alternating
rounds of `bench.completion_burst --repeat 5` and `bench.footprint --repeat 2`:

| Measure | Main | This change |
| --- | ---: | ---: |
| release to terminal p99, ms | 15.65 (11.00 to 20.77) | 16.04 (11.10 to 23.22) |
| idle RSS, MiB | 16.16 (16.00 to 16.56) | 16.62 (16.02 to 16.68) |
| RSS after a turn each, MiB | 33.09 (30.77 to 39.47) | 31.79 (31.00 to 33.95) |
| CPU per turn, ms | 1.049 (0.933 to 1.191) | 1.077 (0.984 to 1.146) |
| written to disk per turn, KiB | 48.90 (47.28 to 52.92) | 46.99 (44.61 to 48.32) |

- Every range overlaps main's, and the rows that moved went opposite ways
  at the two large sizes (turns/s 3% lower at 5,000, 6% higher at 10,000;
  drain and restart likewise), though the turn's path is the same at both.
  Store work per turn is unchanged (the gate counts it).
- What a round adds: one uncontended mutex to store the bot's estimate and
  one to read it with each limit check, and a few integer operations. A
  running turn holds 40 bytes more; a parked one holds nothing, so the
  parked RSS at 10,000 (+1.5 MiB median, ranges overlapping) is not this
  field, which would be at most 0.2 MiB for every parked agent at once.
- The cut search reads, at candidate cuts only, whether an item is the
  model's output beside whether it is a tool result, from the item it
  already read.

## Agent tools run as script steps (#1511)

2026-12-01, Linux container (4 cores), release builds of main 9243672 and
this branch, alternating. `send_message`, `list_agents`, `pause_agents`,
`spawn_agent` and `close_agent` now run as steps. Every step's task holds
one more `Arc` (the providers map), and an agent tool step's call is boxed,
so it does not grow every other step's future. Objective: a script reaches
the agent tools as its direct calls do. Guardrails: echo steps and fleet
step throughput unchanged; the store unchanged; the perf gate set even.

Perf gate set, two alternating rounds per side (medians):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 38.688 | 37.845 | -2.2% |
| admission | burst submit p99, ms | 6.186 | 4.982 | -19.5% |
| completion | release to terminal p99, ms | 12.128 | 13.967 | +15.2% |
| footprint | idle RSS, MiB | 17.725 | 17.932 | +1.2% |
| footprint | per idle bot, KiB | 1.952 | 1.882 | -3.6% |
| footprint | RSS after a turn each, MiB | 34.062 | 34.348 | +0.8% |
| footprint | CPU per turn, ms | 0.92 | 0.936 | +1.7% |
| footprint | written to disk per turn, KiB | 44.904 | 46.206 | +2.9% |
| lifecycle | CPU, s | 0.62 | 0.59 | -4.8% |
| lifecycle | p95 turn, ms | 594.239 | 581.137 | -2.2% |
| lifecycle | peak RSS, MiB | 27.961 | 27.867 | -0.3% |

`bench.steps_fleet`, 5 echo steps an agent (medians, per-run range):

| Agents | Measure | Main | Head |
| ---: | --- | ---: | ---: |
| 50 | step p50 / p99, ms | 11.0 / 25.0, 9.4 / 25.9 | 9.5 / 26.4, 10.9 / 24.8 |
| 5,000 | step p50, ms (12 and 8 runs) | 779 (716 to 898) | 791 (728 to 886) |
| 5,000 | step p99, ms | 1,025 (921 to 1,209) | 1,077 (980 to 1,168) |
| 5,000 | steps/s | 5,935 (5,272 to 6,322) | 5,711 (5,236 to 6,372) |
| 10,000 | step p50 / p99, ms (4 runs) | 1,524 / 1,710 | 1,553 / 1,764 |
| 10,000 | steps/s | 6,145 | 6,068 |

- **The completion and disk rows are noise:** their per-run ranges overlap
  (completion p99 10.8 to 17.2 on main, 10.2 to 19.1 on head; written per
  turn 43.4 to 46.0 against 44.2 to 47.2), the store's size is the same,
  and neither path changed.
- **The fleet's lean toward main is noise too.** Two copies of the same
  main binary, alternated with head, four rounds each at 5,000 agents, read
  p50 816 and 782 ms, p99 1,072 and 997 ms, 5,725 and 6,060 steps/s; head
  read 764, 1,077 and 5,875, between the two copies on every measure. The
  run is bound by the store thread (75% of a core in every run, both
  sides), which does the same 2.0 store jobs a step on both; the runtime
  thread's share is 36 to 39% on both.

## The copy taken before a migration is kept packed

2026-12-02, Linux container (4 cores), release builds of main b775bb4 and
this branch, alternating, three rounds each. Before it migrates, the daemon
now packs its `VACUUM INTO` copy as one zstd frame (level 3, with its
checksum, on every core as `zstd -T0` does), reads it back against the
copy, and keeps only `<store>.schema-N.backup.zst`. Objective: the two
copies kept beside the store take a fraction of the disk. Guardrails:
nothing lost (the packed copy reads back byte for byte before the plain
one goes, and `store_down.py --restore` checks it again); the first start
after an upgrade stays within seconds per GB; no change on any turn's path.

The store: 5,000 agents, 38,277 coding-shaped turns grown by
`bench.grow_store` (1.37 GB), taken back to schema 115 with
`release/store_down.py`, so each start migrates one step.

| Measure | Main | This change |
| --- | ---: | ---: |
| Copy kept beside the store | 1,361 MB (`.backup`) | 382 MB (`.backup.zst`, 3.6x smaller) |
| First start after the upgrade, ready | 5.8 s (5.7 to 6.1) | 10.1 s (9.5 to 10.2) |
| Daemon CPU over that start | 4.0 s | 11.0 s |
| Peak RSS over that start | 22 MiB | 100 MiB |
| RSS 12 s after ready | 22 MiB | 27 MiB |
| Bytes written over that start (`wchar`) | 1,362 MB | 1,744 MB |

- **Where the 4.3 s go:** packing this copy alone takes 1.4 s on four
  workers and 4.9 s on one, and unpacking it 1.9 s (Python's `zstandard`
  on the same file, same level); the rest is reading the plain copy beside
  it to compare, and writing. A first build that packed on one worker
  started in 14.3 s. At these rates a 17.7 GB store's first start after an
  upgrade takes about a minute more on four cores, less with more of them.
- **Memory:** the packing workers hold their buffers only while they pack,
  about 19 MiB each here (78 MiB over four), so the peak grows with the
  cores (about 1.2 GB on 64, extrapolated, for those seconds); 12 s after
  ready the daemon holds 5 MiB more than main, kept by the allocator until
  it restarts.
- **Disk:** while the copy is packed the plain one is still there, so the
  peak during the start is the store, the plain copy and the packed one;
  after it, only the packed copy stays. Copies older releases kept plain
  stay as they are and count toward the two kept, so they go as packed
  ones replace them; packing them too would add their whole read and pack
  to the next start, for space the next two upgrades free anyway.
- `zstd` gains its `zstdmt` feature (libzstd's own threads); no new
  dependency. Item packing (`pack::pack`) stays on one worker.
- **Packing after the start instead** (the plain copy kept until its
  packed one reads back), measured as a separate process packing and
  reading back the same 1.37 GB copy 20 s into a run with 40 agents' turns
  back to back (2 rounds each, alternating; turn time less the model's
  delays, for turns finished while it packed, against the same seconds
  with nothing packing):

  | packing beside turns | lasted | turns/s | p50 | p99 |
  | --- | --- | --- | --- | --- |
  | nothing | | 97-105 | 84-94 ms | 367-380 ms |
  | 1 worker | 7.2-7.7 s | 69-76 | 172-202 ms | 736-857 ms |
  | 4 workers | 4.4-4.5 s | 61-62 | 218-237 ms | 698-742 ms |

  The start would be back to main's, and the same seconds of work would
  land on the first turns after it instead, at about twice their p99. On
  this box the synthetic model shares the four CPUs, which makes turns
  more sensitive to it than turns waiting on a real model.


## The loop never waits on a parked turn's claim (Dec 1 feedback, item 11c)

2026-12-02, a 4-CPU cloud container, release builds of main (b775bb4) and
this change, each run alternating with the other, synthetic model.

Held writer: `tests/test_daemon.py`
`test_a_claim_on_a_slow_disk_holds_only_the_requests_that_look_at_its_turn`
with `bench/held/slow_sync.c` holding every sync for 1 s or 3 s. A gated
call is answered, its turn's claim goes to the store, and one session sends
`interrupt` (which looks at every running turn) while the claim's commit is
on its way. Another session's `inspect` sent 0.2 s later, three runs each:

| Sync held | Main | This change |
| --- | ---: | ---: |
| 1 s | 1,605 to 1,606 ms | 1 ms |
| 3 s | 5,606 to 5,609 ms | 2 ms |

On main the read waits for the claim to land and then for the interrupt's
own write; here the interrupt is set aside until the claim lands, the read
is answered at once, and the interrupt still finds the claimed turn running
and stops it, as on main. The interrupt's session's next request and a
`stats` sent after it from a third session are answered after it, in order.

`bench.fleet_screen --max-active 32` (create, a burst, half the agents
parked on one anchor then drained through their claims, a kill and
restart), five rounds at each size:

| Agents | Measure | Main | This change |
| --- | --- | ---: | ---: |
| 50 | turns/s | 47.9 (47.8 to 48.1) | 47.9 (47.3 to 48.1) |
| | turn p95, ms | 508 (508 to 509) | 509 (508 to 514) |
| | RSS parked, MiB | 24.1 (24.0 to 24.5) | 24.0 (23.9 to 24.1) |
| | restart settled, s | 0.37 (0.36 to 0.39) | 0.37 (0.36 to 0.38) |
| 5,000 | turns/s | 62.9 (62.8 to 62.9) | 62.8 (62.8 to 62.9) |
| | turn p95, ms | 508 (508 to 509) | 508 (508 to 508) |
| | RSS parked, MiB | 28.8 (28.5 to 29.2) | 28.4 (28.4 to 28.8) |
| | park, s | 4.07 (4.04 to 4.13) | 4.08 (4.03 to 4.10) |
| | parked drain, s | 4.07 (3.92 to 4.09) | 4.10 (4.00 to 4.25) |
| | restart settled, s | 0.37 (0.37 to 0.37) | 0.37 (0.37 to 0.38) |

The Perf workflow's four daemon benches, two alternating rounds, medians:
admission lone submit CPU 29.6 and 30.5 ms, burst submit p99 3.70 and 3.67
ms; completion p99 8.71 and 9.40 ms; idle RSS 18.2 and 18.1 MiB, per idle
bot 1.84 and 2.05 KiB, CPU per turn 0.750 and 0.757 ms, written per turn
46.4 and 45.2 KiB; lifecycle CPU 0.505 and 0.470 s, p95 turn 579 and 577
ms. Store work per turn is the same (the gate counts it).

- Nothing a bot holds changed: an idle bot keeps nothing new (the per-bot
  row moves with the runner, as earlier screens found). What is set aside
  is one queue entry per request or timer while a claim is on its way.
- The checks on the hot path read the claims on their way (a handful at
  most) and the work set aside, empty but for a stalled writer.

## Writable folders kept as named, taken per command (#1520)

2026-12-02. A writable folder not made yet is kept as named instead of
refused, and each command takes its roots as it finds them: on Linux one
not there is skipped (one `lstat`, which main already did for a root gone
since it was named), on macOS it is a Seatbelt rule all the same; one that
has turned into a link since is refused on both, as main refused it. Each
command's policy does the same file system work as main's. Objective: a
folder missing when an agent's sandbox was set is written once it is made,
with no reconfigure. Guardrails: the perf gate set even; the store
unchanged.

Perf gate set, the Perf workflow on GitHub's runner, base main b775bb4
against head 52e28ea, alternating rounds (medians):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 26.763 | 26.548 | -0.8% |
| admission | burst submit p99, ms | 2.783 | 2.721 | -2.2% |
| completion | release to terminal p99, ms | 6.493 | 6.733 | +3.7% |
| footprint | idle RSS, MiB | 18.303 | 18.361 | +0.3% |
| footprint | per idle bot, KiB | 1.946 | 1.944 | -0.1% |
| footprint | RSS after a turn each, MiB | 47.256 | 46.494 | -1.6% |
| footprint | CPU per turn, ms | 0.618 | 0.63 | +1.9% |
| footprint | written to disk per turn, KiB | 55.872 | 53.512 | -4.2% |
| lifecycle | CPU, s | 0.37 | 0.335 | -9.5% |
| lifecycle | p95 turn, ms | 833.215 | 574.341 | -31.1% |
| lifecycle | peak RSS, MiB | 27.914 | 26.645 | -4.5% |
| sonny | quiet window CPU, ms/s | 0.585 | 0.78 | +33.3% |

- **The gate passed with no warning**, so on every row the head's best run
  is within the base's runs. The completion and per-turn CPU rows move by
  under 4% with overlapping runs; neither path changed.
- **Sonny's quiet window** (0.2 ms/s apart, overlapping runs) is noise:
  the only Sonny code changed runs when an agent's permissions are set or
  checked (`approvals::regate`, `sandboxed_as`), never in a quiet window.
- An earlier build of this change resolved each root to its real path on
  Linux and then looked again for a link, which cost about 2 µs a policy
  with one root and 35 µs with 20 (`Policy::new` timed alone, release,
  2,000 builds a sample). The build measured here does main's work.

## `sonny mcp exec` through the agent's own exec (#1527)

2026-12-02, Linux container (4 cores), release builds of main 53d5bec and
this branch, alternating. A command an agent's sandbox runs in the
foreground of a call now reaches the daemon by sessions bound to that
call, and `sonny mcp exec` in it runs its script as the agent's own
`exec` (the daemon's `call`), in the tool host, on the servers the host
keeps warm. Objective: a sandboxed command's script reaches its agent's
MCP servers at all, gated and recorded as the model's `exec` is, and no
slower than the command starting them itself. Guardrails: the perf gate
set even, the store's work per turn unchanged.

`bench.mcp_exec_through`: one sandboxed bot's foreground `shell` call
runs a one-call script (`mcp__test__echo`) 20 times each way, alternating,
timed inside the sandbox from the command's start to its exit. Through:
the agent's `exec`. Own: `AGENT_SOCKET_FD` unset, so the command starts
the test server itself and lists from the listing it keeps, as
`sonny mcp exec` did before. The first run of each way warms what it
keeps and is not counted.

| Idle agents beside it | Way | p50, ms | p90, ms | Range, ms |
| ---: | --- | ---: | ---: | ---: |
| 0 (3 runs) | through | 20.4, 20.5, 22.6 | 21.7, 23.3, 25.7 | 17.8 to 42.8 |
| 0 (3 runs) | own | 36.7, 38.4, 37.7 | 45.3, 43.8, 48.7 | 33.0 to 59.9 |
| 5,000 (2 runs) | through | 16.7, 16.8 | 19.9, 21.1 | 14.4 to 30.5 |
| 5,000 (2 runs) | own | 36.5, 36.4 | 46.4, 47.8 | 32.0 to 57.9 |

- **Through is about half the own run's time**, and 5,000 idle agents
  beside it change neither (the faster through runs at 5,000 are the
  machine, not the fleet: no step of the path looks at other bots).
- **The own run here is the best case.** The test server is a Python
  script that answers at once. A real server's start (an `npx` package,
  a Python virtualenv, a container) is paid by every own run, and by the
  through run only when the host first starts it; the round trip through
  the agent stays where it is.
- What a through run is: the `sonny` process, one byte on the broker and
  a session the daemon opens for it, `call` decided and recorded (one
  `answers` row and one audit row, deleted and kept as a step), the host's
  take, its script on its warm server, a `call_output` relayed to the
  command, the answer.

Perf gate set, two alternating rounds per side (medians):

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 48.947 | 47.693 | -2.6% |
| admission | burst submit p99, ms | 6.334 | 5.728 | -9.6% |
| completion | release to terminal p99, ms | 14.01 | 15.56 | +11.1% |
| footprint | idle RSS, MiB | 18.223 | 18.355 | +0.7% |
| footprint | per idle bot, KiB | 1.768 | 1.884 | +6.6% |
| footprint | RSS after a turn each, MiB | 33.166 | 33.719 | +1.7% |
| footprint | CPU per turn, ms | 0.961 | 0.972 | +1.1% |
| footprint | written to disk per turn, KiB | 43.05 | 44.312 | +2.9% |
| sonny | lookout CPU per 1k deltas at 10x1, ms | 50.0 | 37.5 | -25.0% |
| sonny | lookout CPU per 1k deltas at 10x10, ms | 9.375 | 8.125 | -13.3% |
| sonny | lookout CPU per 1k deltas at 10x100, ms | 5.25 | 4.875 | -7.1% |
| sonny | lookout CPU per 1k deltas at 100x10, ms | 7.44 | 7.56 | +1.6% |
| sonny | lookout seated at 100x10, s | 0.1 | 0.1 | +0.0% |
| sonny | lookout note p95 at 10x100, ms | 2156.5 | 2121.5 | -1.6% |
| sonny | lookout note p95 at 100x10, ms | 2166.5 | 2247.0 | +3.7% |
| sonny | quiet window CPU, ms/s | 0.58 | 0.58 | +0.0% |
| sonny | quiet window RSS, MiB | 33.35 | 32.2 | -3.4% |
| sonny | sky replay CPU per 1k lines, ms | 11.81 | 12.055 | +2.1% |
| sonny | sky replay RSS, MiB | 78.25 | 78.75 | +0.6% |
| lifecycle | CPU, s | 0.725 | 0.695 | -4.1% |
| lifecycle | p95 turn, ms | 593.949 | 593.389 | -0.1% |
| lifecycle | peak RSS, MiB | 27.752 | 27.516 | -0.9% |

- **No store work changed:** the gate's per-turn counts are equal on every
  bench. What a command that makes no call costs now: a sandboxed
  foreground command of a bot with a socket of its own carries an opener
  bound to its call and a hold on the foreground (two `Arc`s and a flag);
  an unsandboxed one, or one with no daemon socket, carries nothing new.
- **The completion, per-bot and disk rows are noise**; their per-run
  ranges overlap: completion p99 11.8 to 17.6 on main, 11.9 to 17.2 on
  head; per idle bot 1.66 to 2.04 against 1.76 to 1.95 KiB; written per
  turn 41.4 to 43.9 against 41.6 to 47.8 KiB.
- The daemon binary is 156 KiB larger (26.92 to 27.08 MB), Sonny's 66 KiB.

## Sonny link transfers (#1492)

On 2026-12-02, the [link transfer screen](../bench/link_transfer.py) compared
release binaries from `255301ac` and `038fdfa6` on the same four-vCPU x86-64
Linux host with Rust 1.100.0. The base link source matches main at `17556cc9`.
Each run used a fresh relay, one warm-up call, synthetic file contents, the
real local Unix socket and a peer on the SSH process's stdio boundary. A
separate process timed socket challenges during transfers. Each call checked
the exact bytes of both the outgoing request and the returned result.

Medians across three runs per build, ordered base/head, head/base, base/head.
The bulk run forwarded 40 MiB in each direction per call.

| Measurement | Base | #1492 |
| --- | ---: | ---: |
| Independent challenge p99 during bulk transfers | 1.88 ms | 0.63 ms |
| Longest challenge in a bulk run | 141 ms | 32 ms |
| Wall time for five bulk calls | 4.19 s | 3.95 s |
| Relay CPU for five bulk calls | 2.15 s | 2.02 s |
| Relay peak RSS during bulk transfers | 135.2 MiB | 96.9 MiB |
| Wall time for 10,000 calls carrying 1 KiB each way | 2.54 s | 2.57 s |
| Relay CPU for those 10,000 calls | 1.47 s | 1.46 s |
| Independent challenge p99 during those calls | 0.49 ms | 1.34 ms |

Small-only challenge latency increased on this host. A shorter screen of 1,000
small calls took 0.252 s on base and 0.291 s on head. The longer run above
repeated the same workload to reduce the effect of host timing variation.

The release integration test also ran eight 1 MiB replies over a 2 MiB/s
simulated link. An unrelated approval arrived in 0.09 s and the eight replies
finished in 3.85 s. The screen measures one local relay and includes the
synthetic peer's copy and validation time in elapsed time.

A second matched run carried the same bulk frames through OpenSSH over loopback
TCP. The benchmark launched each relay through an SSH client and kept the
Unix-socket caller and challenge probe on the relay host. Median independent
challenge p99 was 2.54 ms on base and 0.78 ms on head. Five calls took 4.47 s
and 4.33 s respectively. CPU and RSS in that setup belong to the SSH client,
so only latency and elapsed time are compared. WAN latency, multi-link scaling
and live heap allocations were outside these measurements.

## Sonny small calls during concurrent link transfers

On 2026-12-02, the [multi-link benchmark](../bench/link_fanout.py) drove one
release Sonny tool host and one real relay per link on a four-vCPU Linux x86-64
host (glibc). The Sonny build was `038fdfa6`. Its link implementation matches
the merge of #1532 at `de8e91cf`. Each bulk client uploaded a synthetic 30 MiB
PDF through `open`, fetched the resulting file with `file` and verified its
complete base64 reply. The desktop viewer was a stub. Each cycle carried 40 MiB
of base64 in each direction. A local pipe in place of SSH capped the first
receiver at 8 MiB/s from lender to relay. The reverse direction and other
links ran at local speed.

The probe fetched and verified a separate 1 KiB file over the local socket,
relay and lender. It waited 10 ms after each completed call. Its p99 therefore
measures completed round trips for one caller. In the one-link run it shared
the throttled wire. In both four-link runs it had a dedicated link to the same
tool host. The four-link, one-bulk case isolates that change in routing. The
other four-link case adds two continuously active, unthrottled bulk peers.

Each topology ran three times, rotating its position in the run order, with
fresh processes, a warm-up call per relay, four seconds of idle probes and six
slow-peer cycles per run. The fast peers finished their in-flight cycles at
the end. Aggregate throughput counts verified raw file bytes in both directions
through the last completion. RSS was sampled every 10 ms. The relay column
sums all relays at each observation and excludes the tool host, daemon and
benchmark clients.

| Median across three runs | Idle probe p99 | Loaded probe p99 | Bulk MiB/s | Peak host RSS | Peak relay RSS, summed |
| --- | ---: | ---: | ---: | ---: | ---: |
| One link, one throttled bulk peer, probe on same link | 5.93 ms | 5,176 ms | 10.0 | 185 MiB | 94 MiB |
| Four links, one throttled bulk peer, probe on separate link | 4.90 ms | 4.33 ms | 10.0 | 244 MiB | 129 MiB |
| Four links, three bulk peers, probe on separate link | 3.53 ms | 9.19 ms | 117.8 | 341 MiB | 266 MiB |

A 40 MiB line takes at least five seconds on the throttled wire. Moving the
small call to its own link removed that wait. With two more bulk peers,
independent-call p99 rose in every run (8.48–9.82 ms under load). Those runs
each completed more than 3,000 probes. The proposed 5 ms local target remains
open for sustained concurrent transfers.

A longer four-link run completed 225 verified cycles (13.2 GiB of raw
payload) in 112 s. Across successive groups of six slow-peer cycles the host
RSS peaks were 323, 334 and 321 MiB. The corresponding summed relay peaks
were 243, 239 and 238 MiB. Memory leveled off over this run. RSS includes
allocator retention and counts shared pages in each process that maps them.

A separate GNU gprofng run sampled CPU every 5 ms and traced allocations of
at least 8 MiB in the host and one unthrottled relay. That relay carried 19 bulk
cycles. Of 6.09 sampled CPU seconds, 1.90 s (31%) were in the JSON decoder
and 1.93 s (32%) in the encoder, including their callees. This makes forwarding
validated raw JSON at the relay worth a measured prototype. Its effect on
end-to-end throughput and independent-call latency is still unknown.

The host profile also showed two 40 MiB allocations in the file reply worker
per bulk fetch. In `link::handed`, base64 encoding creates a string that
`json!` copies into the reply. Moving that string into the JSON value is a
smaller experiment than streaming base64. The concurrent screen alone gives
no reason to change file decoding or the wire protocol.

To repeat the three topologies with the defaults and release binaries in
`.local/target/release`, install `bench/requirements.txt` and run these commands.

```sh
python -m bench.link_fanout --links 1
python -m bench.link_fanout --links 4 --bulk 1
python -m bench.link_fanout --links 4 --bulk 3
```

## No copy before steps that only add (Dec 2 feedback, item 8)

2026-12-03, Linux container (4 cores), release builds of main f9be242 and
this branch with the same command, alternating, three rounds each. Each run
starts `agent serve` on a fresh copy of the store (the copy is outside the
measurement) and times it to its `ready` line. Objective: the first start
after an upgrade whose steps only add a column, table or index is as fast
as any start. Guardrails: a step that does more is copied exactly as
before, and every step taken with no copy has its way back in
`release/store_down.py`.

The store: 5,000 agents, 38,277 coding-shaped turns grown by
`bench.grow_store` with main (1.38 GB), taken back with
`release/store_down.py`.

| From | Measure | Main | This change |
| --- | --- | ---: | ---: |
| 116 (117 adds two columns) | Ready | 8.6 s (8.59 to 8.64) | 0.01 s (all three) |
| | Daemon CPU to ready | 9.8 s | 0.01 s |
| | Bytes written to ready (`wchar`) | 1,748 MB | under 0.1 MB |
| | Copy kept beside the store | 382 MB `.backup.zst` | none |
| 113 (114 moves texts) | Ready | 8.1 s (7.8 to 8.9) | 8.5 s (8.4 to 9.0) |
| | Daemon CPU to ready | 9.3 s | 9.4 s |
| | Copy kept beside the store | 382 MB `.backup.zst` | the same, byte for byte in size |

- From 113 both copy, pack and check the same store; the ranges overlap,
  and the only difference on that path is the one line before the copy:
  `agent: copying the store (1.4 GB) before migrating it from schema 113 to 117`.
- A reported 0.12.0 upgrade (20.4 GB store, two empty columns added) spent
  333 s in this copy; with this change a step like it takes none.

## Slow store jobs name the bot and program that asked (Dec 2 feedback, item 17)

2026-12-03, a 4-CPU cloud container, release builds of main (f9be242) and
this change, each `cargo build --release --locked --bin agent`, synthetic
model. A store job now carries who asked (the bot its request names and the
session's program: one allocation per request, one reference count per job)
and reads it only when the job takes a second or more.

`bench.held_reads --agents 5000 --busy 30 --scripts 4 --sync-ms 0
--seconds 20` (a window polling `approvals`, `inspect` and `bots`, a new
connection each second, 30 bots running turns and 4 running code-mode
scripts), six rounds rotating main, an A/A copy of main and this change.
Medians, with each side's range:

| Measure | Main | Main again (A/A) | This change |
| --- | ---: | ---: | ---: |
| turns finished | 7550 (7392 to 7623) | 7421 (7288 to 7705) | 7418 (7340 to 7539) |
| `approvals` p50 / p99, ms | 1.3 / 15.7 | 1.35 / 14.8 | 1.4 / 14.5 |
| `inspect` p50 / p99, ms | 0.9 / 12.4 | 1.0 / 14.4 | 1.05 / 11.1 |
| `bots` p50 / p99, ms | 2.4 / 20.0 | 2.5 / 15.6 | 2.4 / 19.2 |
| `ready` p50 / p99, ms | 1.75 / 18.7 | 1.9 / 15.8 | 1.6 / 17.1 |
| `tool_calls` p50 / p99, ms | 0.95 / 12.2 | 1.0 / 13.3 | 1.0 / 13.4 |
| `step_result` p50 / p99, ms | 4.65 / 18.0 | 4.65 / 20.0 | 4.7 / 21.4 |
| `tool_result` p50 / p99, ms | 4.4 / 20.7 | 4.35 / 20.0 | 4.55 / 20.8 |
| reader time per `approvals` read, µs | 176 (157 to 186) | 176 (160 to 187) | 168 (167 to 187) |
| reader time per `inspect` read, µs | 121 (118 to 126) | 119 (117 to 139) | 127 (116 to 151) |
| reader time per `list` read, µs | 750 (715 to 767) | 763 (681 to 770) | 756 (729 to 806) |

Even: every median of this change falls inside the range main's two copies
span between them (the A/A pair itself differs by up to 4.5 ms at p99), and
each side's ranges overlap.

`bench.fleet_screen --bots 5000 --max-active 32 --parked 2500`, three
alternating rounds (on the first build, before the lookup below moved out
of line):

| Measure | Main | This change |
| --- | ---: | ---: |
| turns/s | 62.5 / 62.5 / 62.5 | 62.5 / 62.5 / 62.5 |
| turn p50 / p95, ms | 507-508 / 511-512 | 507-508 / 511-512 |
| create, s | 6.82 / 6.60 / 6.83 | 6.58 / 7.20 / 6.91 |
| park, s | 6.12 / 5.16 / 5.15 | 5.98 / 5.11 / 5.13 |
| parked drain, s | 4.61 / 4.69 / 4.89 | 4.90 / 4.82 / 4.74 |
| RSS parked, MiB | 28.3 / 28.7 / 28.8 | 28.8 / 28.4 / 29.4 |
| restart settled, s | 0.41 / 0.42 / 0.40 | 0.42 / 0.40 / 0.42 |

`bench.footprint --repeat 2`, two alternating rounds: idle RSS 18.29 and
18.28 MiB (medians), per idle bot 1.95 and 1.81 KiB, CPU per turn 1.01 and
1.07 ms (ranges 0.97 to 1.04 and 0.90 to 1.11), store jobs per turn 6.01 on
both.

The Perf workflow's four daemon benches, on the final change against main
1de90ec (each built with the same command and checked to differ), three
alternating rounds, medians: admission lone submit CPU 41.5 and 44.0 ms,
burst submit p99 5.89 and 5.57 ms; completion release-to-terminal p99 12.7
and 15.1 ms; idle RSS 18.35 and 18.24 MiB, per idle bot 1.85 and 1.76 KiB,
CPU per turn 1.00 and 1.02 ms; lifecycle CPU 0.71 and 0.71 s, p95 turn 589
and 588 ms, peak RSS 27.7 and 28.2 MiB. Store work per turn is the same
(the gate counts it). The two that read higher were run again with an A/A
copy of main, rotating main, the copy and this change:

| Measure | Main | Main again (A/A) | This change |
| --- | ---: | ---: | ---: |
| completion p99, ms (30 runs each) | 14.4 (11.0 to 22.1) | 13.8 (9.8 to 22.8) | 13.1 (10.4 to 18.6) |
| admission lone submit CPU, ms (20 runs each) | 48.3 (39.9 to 52.4) | 46.2 (42.1 to 53.7) | 45.6 (41.3 to 51.7) |

Both are noise: this time this change reads lowest on each, and main's two
copies differ from each other by as much as the first screen's gap.

The first build put the lookup of who asked inline in every kind of job
queued, about 140 KB more code; it is out of line now, and the binary's text
is 100 KB (0.5%) larger than main's, most of it the request's dispatch now
wrapped once and each kind of job dropping its reference.

## Shrinking the store by hand

2026-12-03, Linux container (4 cores, 15 GiB RAM), release build of this
branch on main e8a0129, `bench/store_shrink.py`. Objective: a store whose
daemon never has a quiet moment can still be packed and its file made
smaller, losslessly, when someone asks (`agent store shrink`). Guardrails:
nothing changes when there isn't room for it, no turn fails, and a daemon
that is never asked does exactly what it did (`store_shrink` runs only when
asked; the Perf screen on the PR compares normal turns with main).

Stores grown by `bench.grow_store` (coding-shaped turns, 5,000 agents per
pass), every agent's last turn moved back eight days so all are due. The
1.4 and 5.5 GB rows ran while the 20.6 GB store was still being grown
beside them on the same cores; the 20.6 GB rows ran alone.

| Store | Agents packed | File before | File after | Pack | VACUUM | Estimate said |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1.4 GB, 5,000 agents, 38k turns | 4,976 | 1,375 MB | 905 MB (-34%) | 32 s | 5 s | 46 s |
| 5.5 GB, 20,000 agents | 19,895 | 5,512 MB | 3,633 MB (-34%) | 187 s | 50 s | 184 s |
| 20.6 GB, 75,000 agents, 573k turns | 73,977 | 20,607 MB | 13,605 MB (-34%) | 494 s | 279 s | 681 s |

- Packing ran at 15 to 23 MB of plain items a second; the `VACUUM` at 275
  MB of pages a second at 1.4 GB, 74 MB a second at 20.6 GB, once the store
  no longer fits the page cache. The estimate now uses 20 MB/s and 70 MB/s,
  the 20.6 GB rates: for that store it says 828 s, against 773 s taken.
- **Disk.** At 20.6 GB, free space fell by at most 26.2 GB during the
  `VACUUM` (sampled every 2 s): the 13.6 GB copy in SQLite's temporary
  folder plus the WAL, which peaked at 13.7 GB. Both went once the WAL was
  copied back and emptied. So a `VACUUM` needs about twice the size it
  leaves, and the shrink asks for twice the used bytes it starts from, the
  most that can be: 41.2 GB here. A 935 MB SQLite file that vacuumed to
  400 MB showed the same, 834 MB at its peak.
- A second shrink of a shrunk store packs nothing and leaves the file the
  same size.

With 30 agents running turns the whole time (`--active 30`; each turn's time
from its submit to its end):

| Store | Stretch | Turns | p50 | p99 | Longest |
| --- | --- | ---: | ---: | ---: | ---: |
| 1.4 GB | before | 1,204 | 119 ms | 277 ms | 391 ms |
| | packing (37 s) | 656 | 88 ms | 359 ms | 776 ms |
| | the `VACUUM` (5.5 s) and the second after | 23 | 71 ms | 5,573 ms | 5,573 ms |
| | after | 377 | 62 ms | 252 ms | 362 ms |
| 1.4 GB, no shrink (`--control 42`) | the same 42 s | 1,265 | 64 ms | 264 ms | 431 ms |
| 5.5 GB | packing (147 s) | 1,207 | 89 ms | 383 ms | 786 ms |
| | the `VACUUM` (38 s) | 10 | 107 ms | 37,727 ms | 37,727 ms |
| 13.6 GB (the 20.6 GB store, shrunk) | the `VACUUM` (218 s) | 42 | 64 ms | 218,148 ms | 218,148 ms |
| | after | 768 | 56 ms | 272 ms | 393 ms |

- **Every write waits while the `VACUUM` runs, so every turn that writes
  waits that long:** about 5 s at 1.4 GB, 38 s at 5.5 GB, 218 s for a
  13.6 GB file. No turn failed; each went on once the `VACUUM` ended, and
  the turns after it were as fast as before.
- While it packs, turns go on beside its 1 MiB batches: p99 359 to 383 ms,
  against 264 ms with no shrink; fewer turns ended in that stretch (the
  harness is one Python process, so turns per second here are not the
  daemon's).

## Shell output kept across a daemon stop or kill (Dec 2 feedback, item 23)

2026-12-03, a 4-CPU cloud container, release builds of main (2f67e9b) and
this change built with the same `cargo build --release --locked --workspace
--bins`, glibc's allocator (the shipped Linux builds use jemalloc), synthetic
model. `bench.shell_streams` runs each case on a fresh copy of one seed store
with that many stored agents, the two daemons alternated, three runs each
(flood100 at 50 agents four), medians. The agents running commands are made
beside the fleet, each with an outputs folder.

- storm, storm_quiet: 30 agents running `echo hi` (or `true`) in the
  foreground back to back for 8 s, about 2,000 commands. Short commands, the
  path that must not change.
- short_bg: 30 agents each running a 0.3 s background command and waiting
  for it, back to back.
- trickle30, trickle300, trickle1000: that many concurrent 3 s background
  commands writing a line every 0.1 s.
- medium30, medium300: 3 s commands writing 10 KiB every 0.1 s (300 KiB).
- flood30, flood100: 64 MB as fast as the pipe takes it.

CPU is the daemon's own (user and system) per command; loop p99 is the
answer to a `tools` request sent every 10 ms while the case runs; command
p50 and p99 run from submit to the turn's end.

{tables}

The slow disk is `bench/held/slow_sync.c` with `SLOW_WRITES=1` and the new
`SLOW_FILE_WRITES=1`: once the agents are made, every sync, every file
created, renamed or removed, and every write(2) or writev(2) to a regular
file waits 200 ms.

What it shows:

- Commands that end within their first second, the storms and short_bg, are
  unchanged at every fleet size: within 2% on CPU, RSS and latency, both ways
  between runs. No timer is armed for a command until it has output and a
  file to go to, and none is made for one without an outputs folder.
- A command that runs past its first second now writes its output to its
  file: once at the mark, then at most once a second, or per 256 KiB. That is
  real work main never did, and it costs 0.3 to 0.6 ms of daemon CPU per such
  command (2 to 9%), about two trips to a blocking worker and an open, a
  write or two and an unlink. Its latency, and the loop's, are unchanged. The
  files it leaves are the same (none for the trickles, whose files end within
  a preview and are removed; one per medium and flood stream, as on main).
- Past 1 MiB, writes are batched up to 256 KiB as main's buffered writer
  did, without its 256 KiB buffer per stream: floods take 15% less CPU and
  18 to 85 MiB less memory. On a slow disk a batch takes everything already
  waiting, up to 16 reads, so a flood finishes in half main's time there:
  main makes the reader wait for 256 KiB writes that each take 200 ms.
- Within 1 MiB the reader never waits for the disk: what was read waits with
  the stream's kept bytes, which hold it already, and goes when the writer has
  room. A slow disk never holds a pipe longer than main does.
- medium300's peak RSS is 6.5 MiB higher: 300 streams reach their first
  second together and each hands its first 100 KiB to its writer at once.

A clean stop with 30 running background commands, each with a few hundred
bytes of output: 32 ms on main and with this change, three runs each. Main
records each as `process_lost` with no output; this change records each as
ended by the stop with its output (`daemon_shutdown`).

Profile (`perf record` on trickle300, both daemons): the daemon's threads
take 2.6% more samples than main's, all of it opening, writing and removing
the files and waking the workers that do. An earlier cut of this change
copied each read for its writer and kept a 256 KiB buffer per file: medium300
peaked 23 MiB above main and floods were 3 to 5% slower; writing from the
kept bytes, one writev per batch and taking the first write and the last
with the open and the close removed both.

## Sky replay before the window (#598)

Measured on macOS 27.2.1 arm64 on 2026-12-03. Both daemon/client pairs were built locally with the same locked release profile and Rust 1.100.0, using main `9f3485205` as the baseline. The clock runs from Sky’s first pre-window request until it asks for the bot list. This includes the daemon read, socket transfer, and Sky building its pair state. Drawing the frame and playing the replay window are outside the measurement.

Each build opened a copy of the same persisted synthetic store with 1,010 bots and one accepted or steered event per turn. One in four events was a peer send. The dense history has enough distinct pairs to fill Sky’s 768 slots. The sparse history repeatedly uses only eight pairs. All timed events predate the requested hour. A transparent Unix-socket proxy counted reply bytes and forwarded the original traffic. The table gives medians from seven runs per build and history, alternating order after one excluded warmup per build. The benchmark also checked the returned cursors against a forward fold at the end and at a boundary inside each trace.

| Retained turns | Pairs returned | History | Before, ms | After, ms | Speedup | Bytes before | Bytes after | Read requests after |
| ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 768 | dense | 35.34 | 7.35 | 4.8× | 1,553,621 | 171,875 | 2 |
| 10,000 | 8 | sparse | 35.64 | 7.35 | 4.9× | 1,548,859 | 6,925 | 5 |
| 40,000 | 768 | dense | 146.02 | 7.35 | 19.9× | 6,388,898 | 175,970 | 2 |
| 40,000 | 8 | sparse | 145.18 | 30.35 | 4.8× | 6,369,859 | 28,073 | 20 |
| 80,000 | 768 | dense | 290.33 | 7.42 | 39.1× | 12,835,934 | 175,970 | 2 |
| 80,000 | 8 | sparse | 292.95 | 61.10 | 4.8× | 12,797,859 | 56,247 | 40 |

Sky seeks to the start of the requested window and reads older sends in descending cursor order through the existing `events_kind_cursor` index. The first send for each directed pair is its most recent. Dense histories can stop as soon as Sky has 768 pairs. Sparse histories can still require the entire retained prefix. Each reader job scans at most 2,048 candidate rows and returns up to 128 KiB of event data before releasing the reader. The change adds no schema migration, index, turn-path write, or per-bot state.

Reproduce with `python3 -m bench.sky_prior --base BASE_BIN_DIR --new NEW_BIN_DIR --out results.json`. Each directory holds its revision’s optimized `agent` and `sonny`.

The four standard daemon screens ran in two rounds with reversed build order. Admission and completion used 32 bots and three measured bursts per round. Footprint used 1,000 bots and lifecycle used 32 socket echo bots, one measured run per round. The store-operation comparisons found no increases.

| Matched daemon screen | Before | After |
| --- | ---: | ---: |
| admission, burst submit p99, ms | 2.638 | 2.633 |
| completion, release to terminal p99, ms | 5.844 | 6.024 |
| footprint, idle RSS, MiB | 14.25 | 14.156 |
| footprint, per idle bot, KiB | 2.672 | 2.848 |
| lifecycle, p95 turn, ms | 602.174 | 596.76 |

## A script's steps kept in history (Dec 2 feedback, item 10)

2026-12-03. Every step a script runs is kept beside its call: a client's as
it is decided, a daemon's held by the store's writer until its call ends and
then written with the call's end, one write for all of them. `step_open` and
`step_close` keep their savepoint statements and the turn-status read
prepared. Objective: a script's steps can be read back and drawn. Guardrails:
no step's commit grows, the store does the same work per ordinary turn, and
nothing past noise on the perf gate set or the step fleet.

Perf gate set, as the Perf workflow ran it on this change (5f3cd08) against
its base, main 05ab788: GitHub's ubuntu-24.04 runner, two alternating rounds
per side, medians.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.781 | 40.319 | -1.1% |
| admission | burst submit p99, ms | 4.912 | 4.985 | +1.5% |
| completion | release to terminal p99, ms | 12.101 | 12.335 | +1.9% |
| footprint | idle RSS, MiB | 18.371 | 18.369 | -0.0% |
| footprint | per idle bot, KiB | 2.046 | 1.932 | -5.6% |
| footprint | RSS after a turn each, MiB | 33.701 | 38.355 | +13.8% |
| footprint | CPU per turn, ms | 1.049 | 1.047 | -0.2% |
| footprint | written to disk per turn, KiB | 45.678 | 48.712 | +6.6% |
| lifecycle | CPU, s | 0.605 | 0.6 | -0.8% |
| lifecycle | p95 turn, ms | 577.6 | 578.43 | +0.1% |
| lifecycle | peak RSS, MiB | 27.328 | 27.938 | +2.2% |

- **The footprint's two rows are noise.** Its RSS after the turns is the
  allocator's high-water mark: the runner's four head runs read 34.1 to 39.9
  MiB against base's 33.4 to 34.5, and its warmups 42.1 to 46.9 on both
  sides. Written per turn follows how turns fell into group commits (0.25 to
  0.37 commits a turn), not what they wrote: store jobs per turn were 6.011
  on both, and the store grew 8 to 10 KiB a turn on both. The same screen on
  an earlier cut of this change (877248a) read RSS after the turns 10.9%
  below base and written per turn 1.5% below.
- **Rerun here,** a 4-CPU Linux container, glibc's allocator, the two
  daemons alternated three rounds of two runs each: RSS after the turns
  median 34.8 MiB on both (base 33.3 to 36.0, head 32.7 to 36.1), written per
  turn 44.0 and 44.2 KiB, CPU per turn 0.88 and 0.90 ms (ranges overlap),
  store jobs per turn 6.01 on both.

`bench.steps_fleet`, the busiest daemon-step bench: 30 agents each run a
1,000-step script of `echo` steps at once, 30,000 steps, all held until
their calls end, saturating the store's writer. Same container, rounds
alternating branch and main.

| Agents | Steps/s, branch | Steps/s, main | p50 ms, branch / main | p99 ms, branch / main |
|---|---|---|---|---|
| 50 (3 rounds) | 3,784 · 3,735 · 3,721 (avg 3,747) | 3,722 · 3,660 · 3,597 (avg 3,660) | 7.39 / 7.50 | 13.9 / 15.0 |
| 5,000 (5 rounds) | 3,620 · 3,643 · 3,651 · 3,578 · 3,706 (avg 3,640) | 3,659 · 3,716 · 3,576 · 3,569 · 3,598 (avg 3,624) | 7.61 / 7.57 | 14.2 / 14.8 |

- Daemon RSS at the fleet's peak is 33.4 MiB against main's 29.1, about
  4 MiB for 30,000 held steps (1.26 MB of their words); a first layout with
  five allocations a step peaked at 78 to 106 MiB, so each held step is one.
- The store is 1.1 MB larger, the 30,000 kept steps.
- Writing each daemon step as it ended, an earlier layout, cost 3 to 9% at
  this load, about 7 µs of writer time per extra statement.

## Replies the output limit cuts short, kept and marked (Dec 3 feedback, item 11)

A cut reply is kept, its calls answered unrun in the same commit, and the
turn counts it (`turns.cut`). On the hot path a round's commit gains one
parameter in its `turns` update and nothing else; a cut writes its mark,
answers and note only when the model's output limit cut the reply. Screened
here as the Perf workflow screens a pull request (`bench/perf_gate.py`), a
4-CPU Linux container, branch and main alternated two rounds.

| Bench | Measure | Main | Branch | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.143 | 39.401 | -1.8% |
| admission | burst submit p99, ms | 6.524 | 6.442 | -1.2% |
| completion | release to terminal p99, ms | 14.707 | 13.027 | -11.4% |
| footprint | idle RSS, MiB | 18.465 | 18.416 | -0.3% |
| footprint | per idle bot, KiB | 1.896 | 2.0 | +5.5% |
| footprint | RSS after a turn each, MiB | 36.43 | 35.879 | -1.5% |
| footprint | CPU per turn, ms | 0.885 | 0.896 | +1.2% |
| footprint | written to disk per turn, KiB | 46.096 | 43.932 | -4.7% |
| lifecycle | CPU, s | 0.6 | 0.605 | +0.8% |
| lifecycle | p95 turn, ms | 615.465 | 590.931 | -4.0% |
| lifecycle | peak RSS, MiB | 28.619 | 28.705 | +0.3% |

- Store jobs per turn are 6.01 on both, so no turn does more store work.
- Every move is inside run-to-run spread. Per idle bot reads 1.82 to 2.01
  KiB across both sides' runs.

## Tool sets a client declares once (tool ownership, part 1)

A client declares its tools once as named sets and each bot keeps its
choice of them (`bots.tool_choice`); a bot's tools are resolved where its
row becomes a record, memoized by content. A bot that follows no set reads
as before: one more column, `NULL`, and no resolution. Branch and main were
built into separate target folders with the same commands (`cargo build
--release --locked --bin agent`, then `-p sonny --bin sonny`), the branch
binary checked for a string only it holds, and the two compared unequal
before any run. A 4-CPU Linux container, branch and main alternated.

Perf workflow screen (`bench/perf_gate.py`), two rounds:

| Bench | Measure | Main | Branch | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 44.889 | 42.285 | -5.8% |
| admission | burst submit p99, ms | 6.02 | 5.822 | -3.3% |
| completion | release to terminal p99, ms | 12.675 | 12.596 | -0.6% |
| footprint | CPU per turn, ms | 0.933 | 0.954 | +2.3% |
| footprint | written to disk per turn, KiB | 44.08 | 43.808 | -0.6% |
| lifecycle | CPU, s | 0.68 | 0.71 | +4.4% |
| lifecycle | p95 turn, ms | 592.652 | 597.496 | +0.8% |
| lifecycle | peak RSS, MiB | 29.646 | 30.674 | +3.5% |

Footprint again on the final branch, four measured runs a side at 1,000
bots and two at 5,000 (medians):

| Measure | Main | Branch |
| --- | ---: | ---: |
| idle RSS, MiB | 18.50 | 18.60 |
| per idle bot, KiB (1,000 / 5,000) | 1.96 / 0.58 | 2.20 / 0.64 |
| RSS after a turn each, MiB (1,000 / 5,000) | 35.69 / 55.73 | 34.46 / 61.72 |
| CPU per turn, ms (1,000 / 5,000) | 0.939 / 1.055 | 0.941 / 1.068 |
| anonymous memory idle, MiB | 2.50 | 2.52 |
| anonymous memory with 1,000 bots, MiB | 3.54 | 3.57 |
| anonymous memory after 5,000 turns, MiB (6 runs) | 35.5 (29.4–47.7) | 35.8 (33.6–38.5) |

- RSS moves are the executable's own mapped pages, not the heap. The first
  screen read idle RSS 20.04 MiB on main and 21.85 on the branch; in
  `/proc/<pid>/smaps` the anonymous memory was 2.56 against 2.58 MiB and
  the binary's resident code 13.97 against 15.48 MiB. A one-struct change
  to the branch then read 1.5 MiB *under* main's resident code, so these
  pages follow code layout, which moves either way (as in "Sandbox (#265)" above,
  0.4 MiB there). Anonymous memory per bot is about 30 bytes
  more, inside the run spread; a kept identity grows by one pointer.
- The store is the same size: 29.4 to 29.6 MB after 5,000 turns on both.

`bench.bot_listing`, warm `bots` listing p50 in ms, five rounds a side
(medians, ranges):

| Bots | Main | Branch |
| ---: | ---: | ---: |
| 50 | 1.21 (1.01–1.51) | 1.07 (1.06–1.24) |
| 5,000 | 69.2 (64.4–73.0) | 69.2 (63.0–71.8) |
| 10,000 | 136.1 (129.3–140.1) | 139.3 (134.5–142.0) |

`bench.tool_sets`, 30 active bots, five rounds (medians; ten at 10,000
bots with own lists). Each turn is timed from the moment its batch of 30
is sent to the moment its end is read, so admission and a choice's first
resolution count. `own` gives every bot sixteen tools of about 3 KB as its
own list, which main runs too; `sets` gives the same tools as three sets
every bot follows:

| Bots | Turn p50 ms, own: main / branch | Turn p95 ms, own: main / branch | Turn p50 / p95 ms, sets | Open ms, own: main / branch | Store MiB, own / sets |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 50 | 60.7 / 59.4 | 66.4 / 65.3 | 57.6 / 62.6 | 11.4 / 10.8 | 0.7 / 1.0 |
| 5,000 | 57.6 / 57.0 | 72.6 / 74.6 | 57.8 / 69.6 | 13.3 / 13.1 | 4.3 / 4.7 |
| 10,000 | 46.4 / 50.1 | 78.7 / 84.8 | 43.7 / 72.6 | 21.7 / 19.9 | 8.0 / 7.9 |

- At 10,000 bots with own lists the branch reads 50.1 against 46.4 ms p50
  and 84.8 against 78.7 p95, inside the spread of ten rounds a side (p50
  28 to 60 ms on main, 38 to 60 on the branch; Mann-Whitney z 0.3 for
  p50, 1.0 for p95). Store jobs per turn are 6.4 to 7.4 on every row and
  store time 0.5 to 1.0 ms a turn, so a turn does no more store work with
  sets.
- A selection costs nothing measured: `remove` and exact lists turn in
  27 to 64 ms p50, as plain sets do.
- `declare_set` unchanged answers in 0.2 to 1.7 ms and changed in 0.6 to
  2.2 ms at every size, with no write to any bot.
- 300 bots with 300 distinct exact selections, sent together, take 292 to
  460 ms p50 at 5,000 bots and 505 to 816 at 10,000, from the send: the
  wait is 300 turns admitted at once, each choice resolved on its first
  read, where the rows above send 30.

## list_agents: an agent's record and its token usage (Dec 4 feedback, theme C)

2026-12-05, a 4-core x86_64 Linux cloud host, release builds of main
`d3ca5c6` (base) and the list_agents record/usage branch rebased on it.
Binaries by SHA-256:

- Base: `f75e8bd91044025d65d39dcb839f2549c864cd875afd8e8be5c45054597c468e`.
- Head: `a2e73c3941629c914d09bd9c0e076d78c4b37b52f2c19fa16a5939d4cad6ed93`.

`bench.agent_tools_scale` as before, now with one turn run on each `p.*`
bot first (so usage has a week of turns to sum, and listing rows carry
their last turn), 11 rounds, base and head alternated, two runs each.
`BINARY=` picks the build; `NEW=0` leaves out the new cases.

The same cases on both sides (`NEW=0`), medians in ms, two runs each. The
plain listing reads what it read before; nothing here moved beyond the
host's noise (the 10,000 base runs alone differ by 9 to 50 ms):


At 5,000 bots:

| Call | main d3ca5c6 | branch | answer |
| --- | --- | --- | --- |
| send_message | 20.6, 18.5 | 15.3, 17.2 | 41 B |
| agent run (shell) | 23.0, 21.4 | 16.8, 18.0 | 262 B |
| list_agents, first 50 | 36.5, 35.1 | 26.6, 32.8 | 11660 B |
| list_agents, 256 from the middle | 120.5, 118.1 | 99.2, 103.6 | 59627 B |
| list_agents, last page | 44.0, 41.3 | 34.2, 38.8 | 13766 B |
| list_agents *.lead | 18.3, 19.0 | 14.4, 17.5 | 145 B |
| list_agents running | 18.6, 17.3 | 13.7, 17.7 | 29 B |
| list_agents approvals | 17.2, 17.1 | 12.9, 14.6 | 34 B |
| agent ls, first 50 (shell) | 81.4, 76.2 | 67.0, 81.0 | 36432 B |
| agent ls *.lead (shell) | 25.0, 23.3 | 18.7, 20.1 | 677 B |
| agent ls --active (shell) | 19.6, 20.9 | 16.1, 19.7 | 75 B |
| agent approvals (shell) | 21.4, 20.5 | 15.8, 18.0 | 75 B |
| pause_agents | 14.2, 14.1 | 10.6, 9.4 |  |
| agent pause (shell) | 18.1, 17.2 | 12.6, 12.4 |  |

At 10,000 bots:

| Call | main d3ca5c6 | branch | answer |
| --- | --- | --- | --- |
| send_message | 23.0, 31.4 | 27.2, 28.5 | 42 B |
| agent run (shell) | 25.9, 36.2 | 26.0, 30.3 | 265 B |
| list_agents, first 50 | 32.5, 51.6 | 37.3, 44.1 | 11661 B |
| list_agents, 256 from the middle | 83.7, 136.3 | 93.3, 120.2 | 59623 B |
| list_agents, last page | 38.4, 57.6 | 46.0, 50.6 | 13884 B |
| list_agents *.lead | 22.2, 34.5 | 24.3, 28.3 | 145 B |
| list_agents running | 20.5, 33.9 | 22.3, 28.3 | 29 B |
| list_agents approvals | 20.5, 33.2 | 22.4, 26.5 | 34 B |
| agent ls, first 50 (shell) | 63.0, 99.3 | 75.4, 84.5 | 36433 B |
| agent ls *.lead (shell) | 27.1, 40.2 | 32.2, 33.6 | 677 B |
| agent ls --active (shell) | 24.2, 34.7 | 25.8, 30.8 | 75 B |
| agent approvals (shell) | 23.9, 33.2 | 26.2, 30.0 | 75 B |
| pause_agents | 16.4, 28.6 | 24.6, 25.9 |  |
| agent pause (shell) | 19.7, 31.7 | 30.2, 27.6 |  |

The new modes, head with every case (`NEW=1`). Compare them with the
commands they replace in the same run: in that run every call, those this
change does not touch included (`send_message`), took longer than on base
by about the same margin. The matched runs above show it is not the build;
that it is the extra cases' large answers (the synthetic model keeps every
request it is sent, up to 254 KB each) is a guess, not measured.


At 5,000 bots:

| Call | Call (same run) | main d3ca5c6 | branch | answer |
| --- | --- | --- | --- |
| send_message | 15.9, 16.3 | 20.7, 23.3 | 41 B |
| list_agents record, first 50 | — | 91.8, 101.3 | 49711 B |
| list_agents record, 256 from the middle | — | 423.2, 421.5 | 254443 B |
| list_agents record p.b1 | — | 22.2, 23.1 | 1020 B |
| agent inspect p.b1 (shell) | — | 24.3, 28.2 | 1677 B |
| list_agents usage p.*, a week | — | 44.2, 43.7 | 4909 B |
| list_agents usage p.b1, a week | — | 18.5, 20.6 | 389 B |
| agent usage p.*, a week (shell) | — | 64.1, 71.7 | 18131 B |

At 10,000 bots:

| Call | Call (same run) | main d3ca5c6 | branch | answer |
| --- | --- | --- | --- |
| send_message | 27.4, 27.4 | 53.7, 50.8 | 42 B |
| list_agents record, first 50 | — | 129.3, 109.5 | 49712 B |
| list_agents record, 256 from the middle | — | 440.3, 371.7 | 254439 B |
| list_agents record p.b1 | — | 60.9, 44.0 | 1021 B |
| agent inspect p.b1 (shell) | — | 62.9, 54.2 | 1678 B |
| list_agents usage p.*, a week | — | 92.2, 95.5 | 4915 B |
| list_agents usage p.b1, a week | — | 52.3, 42.9 | 389 B |
| agent usage p.*, a week (shell) | — | 131.0, 116.2 | 18188 B |

A record is about 1 KB where `agent inspect` prints 1.7 KB (no
instructions, client tools by name), and the page of records is read in
one statement of the listing's own index range, so it costs by its rows
like the listing: most of a 256-record page's time is the next model round
reading its 254 KB. The usage sums are the `usage` op's own; the tool's
answer keeps tokens alone, 4.9 KB where `agent usage` prints 18 KB.
## Long-context calls filed under a tier of their own (Dec 4 feedback, item 19)

Schema 122 keys each turn's spend by model, speed and `tier`, and the store
decides a call's tier where it records its usage: one cached read of the
turn's model when the bot has a `long_context` table, nothing when it has
none. 5,000 bots each take one text turn on the synthetic provider
(`bench.footprint`'s run), main and the branch alternated, three rounds a
side; the rig is `turn_screen.py` beside the pictures' rig in the project's
notes. "Tier on" gives every branch bot `long_context = {"*": 1}`, so every
call is filed `long`, the most the read and the key can cost; "tier off"
gives none, as most bots run:

| 5,000 turns | CPU ms a turn, main / branch | Store jobs a turn, main / branch | Store growth KiB a turn, main / branch |
| :--- | ---: | ---: | ---: |
| Tier on | 1.12 (1.09–1.18) / 1.14 (1.14–1.15) | 6.014 / 6.014 | 1.77 / 1.81 |
| Tier off | 1.11 (1.05–1.18) / 1.11 (1.08–1.13) | 6.014 / 6.014 | 1.79 / 1.78 |

- A turn does the same store work either way. With the tier on, its CPU
  sits inside main's range and it keeps 40 bytes more: the `long` key on
  its row and `"tier":"long"` on its usage event.
- 122 rebuilds `turn_models` with the tier in its key, so it is the one
  step since 120 that does not only add: the daemon copies the store once
  before it migrates. A 58 MiB store with a million `turn_models` rows
  opened in 1.9 to 2.1 s the first time (the copy and the rebuild) and in
  0.21 to 0.25 s after, as main opens it.


## A turn ended by a call (Dec 4 feedback, theme A)

2026-12-05. A round whose every result carries the end mark ends the turn
with no further model call; the open round's count of results still to
carry it is kept on the bot (`bots.ending`, schema 123). Objective: a turn
an agent ends by `end_turn`, or by closing itself, costs one model
request, not two. Guardrails: the store does the same operations per
ordinary turn, and nothing past noise on the standard screens or the turn
path at 5,000 agents. An ordinary turn adds one primary-key read of the
bot in its finish; the end count is written in the round's plan and result
writes that already run.

Standard screens, this container, main d3ca5c6 against head: four rounds,
alternating which side ran first, medians. Store operation counts were
equal on every screen.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 29.336 | 27.198 | -7.3% |
| admission | burst submit p99, ms | 3.676 | 3.443 | -6.3% |
| completion | release to terminal p99, ms | 9.685 | 9.276 | -4.2% |
| footprint | idle RSS, MiB | 18.701 | 18.682 | -0.1% |
| footprint | per idle bot, KiB | 1.946 | 1.934 | -0.6% |
| footprint | RSS after a turn each, MiB | 35.236 | 36.566 | +3.8% |
| footprint | CPU per turn, ms | 0.721 | 0.622 | -13.8% |
| footprint | written to disk per turn, KiB | 45.574 | 43.734 | -4.0% |
| lifecycle | CPU, s | 0.45 | 0.44 | -2.2% |
| lifecycle | p95 turn, ms | 580.736 | 577.43 | -0.6% |
| lifecycle | peak RSS, MiB | 28.58 | 28.865 | +1.0% |

The timing rows are container noise either way: an earlier run against
main 0316bd9 had head 6 to 11% slower on the same rows, and admission
never reaches the changed code.

Turn path at 5,000 agents: `bench.fleet_screen --bots 5000 --max-active 32
--parked 2500`, two rounds per side, alternated.

| Measure | Base (2 runs) | Head (2 runs) |
| --- | --- | --- |
| burst of 5,000 turns, s | 79.71, 79.74 | 79.58, 79.81 |
| turn p50 / p95 / max, ms | 506/510/515, 506/510/523 | 505/509/515, 506/510/518 |
| park 2,500 / drain, s | 4.08/4.14, 3.98/3.88 | 4.13/4.02, 3.99/3.91 |
| RSS after drain, MiB | 30.41, 30.88 | 30.72, 31.27 |
| store after drain, MiB | 37.89, 37.76 | 37.85, 37.79 |
| restart ready / settled, s | 0.013/0.371, 0.013/0.365 | 0.013/0.375, 0.017/0.376 |

## A gate may name a set (tool ownership, part 2)

A gate may name sets (`approve_sets`) as well as tools, and a declared tool
may carry `description_sandboxed`. A gate that names no set is matched as
before, by name; one that names sets checks the bot's followed sets in one
pass, with a hash set of the gate's set names. Branch and main (d3ca5c6)
were built into separate target folders with the same commands (`cargo
build --release --locked --bin agent`, then `-p sonny --bin sonny`), the
branch binary checked for `approve_sets`, which only it holds, and the two
compared unequal before any run. A 4-CPU Linux container, branch and main
alternated.

Perf workflow screen (`bench/perf_gate.py`), two rounds:

| Bench | Measure | Main | Branch | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 39.049 | 29.812 | -23.7% |
| admission | burst submit p99, ms | 4.296 | 3.583 | -16.6% |
| completion | release to terminal p99, ms | 10.102 | 10.46 | +3.5% |
| lifecycle | CPU, s | 0.445 | 0.45 | +1.1% |
| lifecycle | p95 turn, ms | 576.366 | 578.218 | +0.3% |
| lifecycle | peak RSS, MiB | 28.711 | 29.004 | +1.0% |

- Completion again, 25 measured runs a side: p99 median 10.17 ms on main
  (7.8–16.0) and 9.45 on the branch (8.4–14.8).
- Footprint moved in the screen (CPU per turn +4.9%, per idle bot +8.1%),
  so it ran six more rounds against main and an identical copy of main
  (A/A), order rotated, 12 measured runs each at 1,000 bots. CPU per turn
  (medians): main 0.677 ms, its copy 0.755, the branch 0.713; per idle bot
  2.02, 1.94 and 2.09 KiB; RSS after a turn each 36.6, 36.3 and 36.8 MiB.
  The two copies of main differ by more than the branch differs from
  either, so this is noise. Nothing on the path of a bot without gates
  changed beyond one `Option` per declared tool.
- Sonny is unchanged; its screen (five rounds) read even: quiet window
  0.40 ms/s both, the lookout at 100x10 5.1 against 5.2 ms per 1k deltas.

`bench.approval_overhead`, 100 turns, three rounds twice (medians, ranges):

| Arm | Bots | Main p50, ms | Branch p50, ms | Main CPU/turn, ms | Branch CPU/turn, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| ungated | 1 | 8.38 (5.81–10.01) | 7.40 (6.15–9.27) | 5.05 | 4.45 |
| held | 1 | 7.74 (6.97–9.69) | 7.67 (7.06–10.63) | 4.45 | 4.55 |
| parked | 1 | 9.64 (8.00–12.88) | 9.48 (8.06–11.17) | 5.80 | 5.90 |
| ungated | 30 | 64.1 (61.0–78.4) | 64.9 (60.1–69.6) | 2.91 | 2.81 |
| held | 30 | 92.4 (83.1–105.0) | 88.0 (85.5–98.9) | 4.01 | 3.95 |
| parked | 30 | 116.0 (108.3–124.3) | 109.5 (105.6–122.6) | 4.99 | 4.92 |

Store jobs per turn are the same in every arm (25.37, 27.38 and 34.4 at
one bot).

A gate that names a set against one that names the tool (new arms in
`bench.approval_overhead`): every turn one call to a declared tool
answered `allow` as soon as it is announced. `held_set` puts the tool in
one of six sets the bots follow, as Sonny's leads follow six, with the
gate naming four of them. 100 turns, three rounds twice:

| Arm | Bots | p50, ms | CPU/turn, ms | Store jobs/turn |
| --- | ---: | ---: | ---: | ---: |
| `held_declared`, main | 1 | 6.25 (5.23–7.51) | 4.25 | 27.38 |
| `held_declared`, branch | 1 | 6.21 (5.93–7.16) | 4.40 | 27.38 |
| `held_set`, branch | 1 | 5.70 (5.08–6.89) | 4.10 | 27.38 |
| `held_declared`, main | 30 | 91.0 (76.9–94.6) | 4.15 | 18.70 |
| `held_declared`, branch | 30 | 79.1 (73.1–93.6) | 3.72 | 18.67 |
| `held_set`, branch | 30 | 84.3 (73.8–100.0) | 3.85 | 18.65 |

`bench.bot_listing`, warm `bots` listing p50 in ms, two rounds a side at
50 and 5,000 bots and five at 10,000 (medians, ranges):

| Bots | Main | Branch |
| ---: | ---: | ---: |
| 50 | 0.81 (0.62–1.00) | 0.74 (0.71–0.77) |
| 5,000 | 50.0 (49.7–50.2) | 49.7 (44.4–55.1) |
| 10,000 | 100.0 (92.7–115.6) | 93.7 (84.9–127.1) |

## Sonny on tool sets (tool ownership, part 3)

Sonny declares its tools once as six sets and each agent follows its role's,
so the tool host's start no longer builds and compares every agent's tool
list. `bench/tool_host_start.py` makes N agents that each hold one of
Sonny's tools (as an agent made before this build does), then times the
tool host from spawn to its first `pass` line: the first start on the store
(on the branch, the one that moves every agent onto the sets) and three
more on the same store (median), as after a restart. Branch and main
(161244e) were built into separate target folders with the same commands
(`cargo build --release --locked --bin agent`, then `-p sonny --bin
sonny`), the branch's Sonny checked for `sonny.tasks`, which only it
holds, and the two compared unequal. A 4-CPU Linux container.

| Agents | First start, s (main / branch) | Restart, s | Restart host CPU, s | Restart daemon CPU, s | Host RSS, MiB | Daemon RSS, MiB |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 50 | 0.10 / 0.09 | 0.049 / 0.038 | 0.00 / 0.01 | 0.03 / 0.02 | 20.4 / 19.6 | 23.2 / 22.5 |
| 5,000 | 10.3 / 8.6 | 5.40 / 3.97 | 1.58 / 1.18 | 3.64 / 2.73 | 66.8 / 44.9 | 29.3 / 31.4 |
| 10,000 | 21.8 / 17.2 | 11.9 / 7.40 | 3.61 / 2.26 | 7.95 / 5.07 | 113.3 / 70.3 | 30.3 / 31.3 |

- The first start's move onto the sets (`moved_onto_sets`) took 26 ms at
  50 agents, 2.4 s at 5,000 and 4.4 s at 10,000, once a store; it is
  inside the first start above, which is still faster than main's.
- An earlier round against main 1b6d700 read the same way: restart at
  10,000 agents 14.9 against 11.3 s, host RSS 113 against 71 MiB.
- What is left of a start is the config pass, which reads every agent
  once for settings; tools no longer add to it.

## Agent listing pages written once

A `bots` page measured each row by encoding it (`encoded_len`) to keep the
page under half an event, then the whole page was encoded again to send
it. The store now writes each row's JSON as it measures it, and the reply
goes out as written (`output::Reply::Json`): the same bytes, encoded once.
A store contract test checks every page against the bytes its value
encodes to, cut by the byte budget, by the limit, last and empty.

Main 044c98f against the branch, both `cargo build --release --bin agent`
into the same target folder, a 4-CPU Linux container. Every page of 256 of
every agent (2 KB instructions each, a third closed), the binaries taking
turns on one store, four rounds of ten listings a side (client time
includes Python parsing the pages):

| Agents | Listing p50, ms (main / branch) | Fastest, ms | Daemon CPU per listing, ms |
| ---: | ---: | ---: | ---: |
| 50 | 1.7 / 0.9 | 1.3 / 0.6 | 1.2 / 0.5 |
| 5,000 | 114.0 / 73.0 | 92.4 / 49.2 | 88.5 / 34.0 |
| 10,000 | 244.2 / 133.7 | 197.0 / 105.2 | 182.8 / 69.2 |

`bench.switch_open` on the `bench.projects_open --seed` store (100
projects of 100), Sonny from main on both sides, three runs a side of
three opens each: daemon CPU per `/switch` open 0.20 to 0.24 s on main
against 0.06 to 0.11 s, the same 41 `bots` requests and 5.47 MiB back;
the window's CPU (0.15 to 0.25 s, parsing the rows) and the first rows
(0.05 to 0.06 s) unchanged.

`bench.hub_windows` on the same store, 30 busy tasks, Sonny from main,
one run a side (CPU % of a core, closed / Projects open / closed again):

| Windows | Daemon CPU, main | Branch | Windows' CPU, main | Branch | Projects open p99, s |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | 14.7 / 21.7 / 27.2 | 14.8 / 23.0 / 25.3 | 1.9 / 3.8 / 2.0 | 1.6 / 3.6 / 1.9 | 0.49 / 0.27 |
| 100 | 47.8 / 73.1 / 88.4 | 48.2 / 71.6 / 84.3 | 20.0 / 22.3 / 21.2 | 20.5 / 22.1 / 20.2 | 0.54 / 0.44 |
| 200 | 54.4 / 71.1 / 79.6 | 53.6 / 69.6 / 77.2 | 40.8 / 40.1 / 37.2 | 39.3 / 39.2 / 36.1 | 0.89 / 0.78 |

Windows' RSS at 200: 6,571 MiB on main, 6,616 MiB on the branch, the same
Sonny binary on both sides (run-to-run spread).

Every reply now goes through `output::Reply`, so the standard screens ran
too, as the Perf workflow runs them (`bench.perf_gate`, two alternating
rounds a side, main 044c98f as base, the same container):

| Bench | Measure | Main | Branch | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 42.222 | 43.556 | +3.2% |
| admission | burst submit p99, ms | 6.429 | 6.655 | +3.5% |
| completion | release to terminal p99, ms | 14.001 | 14.041 | +0.3% |
| footprint | idle RSS, MiB | 16.826 | 16.764 | -0.4% |
| footprint | per idle bot, KiB | 2.452 | 2.224 | -9.3% |
| footprint | RSS after a turn each, MiB | 33.098 | 33.049 | -0.1% |
| footprint | CPU per turn, ms | 1.075 | 1.063 | -1.1% |
| footprint | written to disk per turn, KiB | 44.222 | 46.558 | +5.3% |
| lifecycle | CPU, s | 0.635 | 0.65 | +2.4% |
| lifecycle | p95 turn, ms | 589.432 | 585.505 | -0.7% |
| lifecycle | peak RSS, MiB | 30.627 | 30.998 | +1.2% |

No measure past the gate's 15%, and store work per turn the same. A reply
that is a value is encoded as before (`Frame::encode` of the same response
object); only the listing answers with written JSON.

## Relations on history pages

Relations (schema 124, protocol 118) put each entry's relations on its
`history_items` entry, read for the whole page in one cached statement
(the page's nodes through `json_each`, each keyed through a switch's
`translated` copies, filtered to the bots the reader reads relations of),
then kept to those whose `at` the reader's history holds. Objective: an
entry carries what was said about it at no page cost a person would see.
Guardrails: no page read more than 1 ms slower than main, plain `submit`
and `tool_result` as fast as main, no store job added to a turn.

`bench.relations_ab` on stores `bench.grow_store` grew with main c3fe4a2
(5,000 agents, 38k turns, 1.4 GB; 10,000 agents, 77k turns, 2.8 GB),
both sides from one copy main prepared: ten leads switched to the other
family, five leads forked twenty times with a turn on each fork, fifty
`asker` bots declaring `ask`. The branch's copy then got ten relations on
every bot's newest page (50k and 98k relations), and each fork one more on
a node its lead's page holds. Both daemons ran at once on a 4-CPU Linux
container, each 400-node page (about 700 KB) read on one side then the
other, five times a round, three rounds, while four turns ran on each
side's other bots (the branch's sent with `relates_to`). Page latency in
ms, client side, 750 reads a side:

| Agents | Page | Main p50 / p99 | Branch p50 / p99 |
| ---: | --- | ---: | ---: |
| 5,000 | switched lead | 20.51 / 32.57 | 21.32 / 36.16 |
| 5,000 | forked lead | 19.89 / 26.03 | 20.60 / 27.64 |
| 5,000 | fork | 19.81 / 28.52 | 20.32 / 28.09 |
| 5,000 | lead | 19.84 / 26.53 | 20.26 / 30.06 |
| 5,000 | all | 20.00 / 28.49 | 20.53 / 30.95 |
| 10,000 | switched lead | 22.37 / 30.41 | 22.89 / 32.35 |
| 10,000 | forked lead | 21.39 / 28.22 | 22.51 / 30.90 |
| 10,000 | fork | 21.51 / 31.92 | 21.79 / 31.98 |
| 10,000 | lead | 21.04 / 29.85 | 22.32 / 32.57 |
| 10,000 | all | 21.42 / 31.41 | 22.19 / 32.43 |

Daemon CPU over the reads (with the writers' turns): 6.78 against 7.07 s
at 5,000, 7.54 against 7.51 s at 10,000. Under that load one group's p50
moves by up to 1.5 ms between rounds on the same side, so the daemon's own
cost was also read alone, the 10,000 store, 30 leads and 20 forks read
ten times a side with nothing else running: the storage reader's time per
page 11.72 ms on main, 11.93 ms on the branch (+0.21 ms), the daemon's CPU
per page 15.30 against 15.66 ms (+0.36 ms, the relations read and written
into the page), p50 20.27 against 20.69 ms.

Writes, one at a time on bots nothing else runs on, ms:

| Agents | Request | Main p50 / p99 | Branch, plain | Branch, with `relates_to` |
| ---: | --- | ---: | ---: | ---: |
| 5,000 | `submit` | 2.14 / 4.54 | 2.20 / 3.05 | 2.54 / 5.21 |
| 5,000 | `tool_result` | 0.78 / 2.64 | 0.77 / 1.10 | 1.64 / 2.50 |
| 10,000 | `submit` | 2.23 / 10.36 | 2.12 / 4.01 | 2.39 / 9.59 |
| 10,000 | `tool_result` | 0.75 / 1.04 | 0.74 / 0.99 | 1.64 / 2.88 |

A plain `tool_result` to a running turn writes nothing: the answer is held
until the turn's own commit. One with a relation writes it at once, so its
reply waits for a group commit (about 0.9 ms more); only results that
relate pay it. A message's relation joins the commits its submit and its
take already make.

Again with each fork reading its source's relations only up to the fork
(`forks.upto`, one more bound in the page's join), the 5,000 store, same
driver, main at c3fe4a2 (container, 12-06): all pages p50 18.44 against
19.02 ms (+0.58), p99 28.91 against 29.32; daemon CPU over the reads 5.96
against 6.06 s. Within what the first run showed (+0.53 ms p50).

## Release 0.12.4 against 0.12.3

0.12.4 is a patch release. It holds every pull request since 0.12.3
(#1615, #1616 and #1618 to #1621). Protocol goes from 117 to 118 and the
schema from 123 to 124 (#1616, relations), which only adds, so the daemon
takes no store copy before migrating.

This measures v0.12.3 (3edcefd) against v0.12.4 (ac6aeb5), with the same
setup as "Release 0.12.3 against 0.12.2": release builds (glibc) on one
4-core Linux container, each side built with `cargo build --release
--locked --bin agent`, then `-p sonny --bin sonny`, in its own worktree and
target folder; each side its own daemon and Sonny, with its own
10,000-agent seed; base and head alternated, binaries copied fresh and the
page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.3 | 0.12.4 |
| --- | ---: | ---: |
| window start, s | 0.06 / 0.045 / 0.052 / 0.046 / 0.053 / 0.048 | 0.056 / 0.059 / 0.05 / 0.046 / 0.055 / 0.049 |
| key p99, ms | 1.72 / 1.69 / 1.36 / 1.54 / 1.75 / 1.45 | 1.48 / 5.5 / 1.24 / 1.35 / 1.69 / 1.29 |
| turn p50, ms | 48.02 / 47.98 / 47.82 / 47.91 / 47.96 / 48.01 | 48.02 / 47.94 / 48.01 / 47.76 / 47.98 / 47.85 |
| turn p99, ms | 51.98 / 51.47 / 48.43 / 50.9 / 51.81 / 49.48 | 51.65 / 51.91 / 52.3 / 48.3 / 51.13 / 48.57 |
| idle daemon PSS, MiB | 18.1 / 18.1 / 18.2 / 18.1 / 17.7 / 18.0 | 18.3 / 18.2 / 18.2 / 18.2 / 18.6 / 18.2 |
| idle window PSS, MiB | 16.2 / 16.3 / 16.1 / 16.4 / 16.4 / 16.3 | 16.1 / 15.9 / 16.1 / 15.9 / 16.1 / 16.0 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.5 / 4.5 / 4.6 / 4.5 | 4.5 / 4.5 / 4.6 / 4.5 / 4.5 / 4.5 |

- Window start is 50 and 53 ms at the median, with overlapping ranges
  (45 to 60 and 46 to 59 ms).
- Key p99's medians are 1.6 and 1.4 ms (one 0.12.4 round at 5.5 ms).
  Turns, the idle daemon and the idle window are even.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.3 | 0.12.4 |
| --- | ---: | ---: |
| turns finished | 8789 / 8706 / 8438 / 8397 | 8721 / 8295 / 8603 / 8421 |
| scripts finished | 1077 / 1064 / 1026 / 1014 | 1076 / 1007 / 1062 / 1013 |
| windows CPU, % | 4.44 / 3.99 / 4.29 / 4.39 | 4.34 / 4.49 / 4.39 / 4.34 |
| windows PSS, MiB | 155.0 / 154.8 / 155.1 / 154.9 | 155.2 / 155.3 / 155.3 / 155.4 |
| daemon CPU, % | 138.04 / 138.96 / 137.4 / 136.27 | 138.06 / 136.6 / 138.27 / 136.98 |
| daemon PSS, MiB | 37.8 / 36.3 / 35.4 / 36.9 | 37.7 / 37.9 / 37.5 / 37.1 |
| key p50, ms | 1.16 / 1.16 / 1.08 / 1.19 | 1.15 / 1.25 / 1.11 / 1.18 |
| key p99, ms | 9.69 / 9.8 / 9.53 / 11.79 | 8.69 / 14.73 / 8.63 / 7.98 |
| window start p50, ms | 15.9 / 16.22 / 13.26 / 15.57 | 13.11 / 12.05 / 17.32 / 13.01 |
| window start p99, ms | 53.08 / 54.3 / 64.97 / 57.44 | 47.69 / 54.7 / 81.2 / 61.79 |

- Even. Turns finished are 8,572 and 8,512 at the median (-0.7%), with
  overlapping ranges; daemon and windows CPU, key times and window start
  are within noise.
- Daemon PSS is 36.6 and 37.6 MiB at the median (+1.0 MiB), with
  overlapping ranges (35.4 to 37.8 and 37.1 to 37.9). This bench writes
  no relations.
- The cost of reading and writing relations themselves is measured in
  "Relations on history pages" above: +0.5 to +0.8 ms per 400-node page
  under load, and about 0.9 ms on a `tool_result` that relates.
- #1621's first frame on a lead with a big gap is measured in its pull
  request (135 to about 20 ms at 5,000 agents); a plain switch is even.

### Store test

`tests/test_release_stores.py` with the 0.12.4 fixture
(`tests/fixtures/store-v0.12.4.sql`, made from the published daemon) and
0.12.3's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.2's fixture goes, keeping the last
two releases'.

## Spoken messages (schema 125, protocol 120), 2026-12-06

A message may say its words were spoken: one more column on `messages`
and `senders`, written in the same insert and read in the same selects as
before, so a turn does no more store work. Matched screen against main
df08d18 on a cloud container, two alternating rounds a side, as the Perf
workflow runs it (`bench.perf_gate`; the Sonny screen not run here).

| Bench | Measure | main | head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 46.366 | 45.263 | -2.4% |
| admission | burst submit p99, ms | 6.008 | 5.966 | -0.7% |
| completion | release to terminal p99, ms | 14.648 | 12.831 | -12.4% |
| footprint | idle RSS, MiB | 18.783 | 18.717 | -0.4% |
| footprint | per idle bot, KiB | 2.156 | 2.098 | -2.7% |
| footprint | RSS after a turn each, MiB | 35.416 | 37.611 | +6.2% |
| footprint | CPU per turn, ms | 1.077 | 1.095 | +1.6% |
| footprint | written to disk per turn, KiB | 48.354 | 48.904 | +1.1% |
| lifecycle | CPU, s | 0.705 | 0.765 | +8.5% |
| lifecycle | p95 turn, ms | 597.885 | 598.642 | +0.1% |
| lifecycle | peak RSS, MiB | 29.807 | 29.342 | -1.6% |

- Store work per turn is the same on both. Nothing passes the gate's 15%
  line; the moves either way are within run-to-run noise on one runner
  (the benches send no spoken messages, so the head writes a NULL more).

## Release 0.12.5 against 0.12.4

0.12.5 is a patch release. It holds every pull request since 0.12.4
(#1624 and #1626 to #1630). Protocol goes from 118 to 120 (#1626, #1629)
and the schema from 124 to 125 (#1629, spoken marks), which only adds, so
the daemon takes no store copy before migrating.

This measures v0.12.4 (ac6aeb5) against v0.12.5 (5d29652), with the same
setup as "Release 0.12.4 against 0.12.3": release builds (glibc) on one
4-core Linux container, each side built with `cargo build --release
--locked --bin agent`, then `-p sonny --bin sonny`, in its own worktree and
target folder; each side its own daemon and Sonny, with its own
10,000-agent seed; base and head alternated, binaries copied fresh and the
page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.4 | 0.12.5 |
| --- | ---: | ---: |
| window start, s | 0.052 / 0.047 / 0.045 / 0.06 / 0.042 / 0.05 | 0.053 / 0.05 / 0.045 / 0.042 / 0.049 / 0.048 |
| key p99, ms | 1.21 / 3.39 / 2.01 / 1.42 / 1.68 / 1.56 | 1.29 / 1.34 / 1.45 / 1.15 / 1.33 / 1.56 |
| turn p50, ms | 47.77 / 47.92 / 47.97 / 47.8 / 47.94 / 44.35 | 47.98 / 48.02 / 47.95 / 47.9 / 48.01 / 48.15 |
| turn p99, ms | 53.33 / 51.84 / 51.98 / 52.02 / 53.64 / 48.43 | 49.99 / 56.36 / 52.33 / 51.96 / 52.5 / 52.38 |
| idle daemon PSS, MiB | 18.4 / 18.4 / 18.4 / 17.7 / 18.2 / 18.1 | 18.5 / 18.5 / 18.6 / 18.6 / 18.1 / 18.5 |
| idle window PSS, MiB | 16.2 / 16.1 / 16.1 / 16.2 / 16.2 / 16.2 | 16.3 / 16.3 / 16.8 / 16.2 / 16.2 / 16.1 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.5 / 4.5 / 4.6 / 4.6 | 4.5 / 4.5 / 4.6 / 4.6 / 4.6 / 4.7 |

- Even. Window start is 48.5 ms at the median on both. Key p99's medians
  are 1.6 and 1.3 ms (one 0.12.4 round at 3.4 ms). Turns are even.
- Idle daemon PSS is 18.3 and 18.5 MiB at the median (+0.2 MiB); idle
  window PSS 16.2 and 16.25 MiB.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.4 | 0.12.5 |
| --- | ---: | ---: |
| turns finished | 8444 / 8925 / 8896 / 8640 | 8730 / 8635 / 8406 / 8965 |
| scripts finished | 1026 / 1107 / 1104 / 1053 | 1072 / 1063 / 1024 / 1118 |
| windows CPU, % | 5.63 / 4.94 / 4.75 / 4.95 | 5.03 / 4.99 / 5.14 / 4.59 |
| windows PSS, MiB | 155.4 / 155.6 / 155.3 / 155.2 | 154.8 / 154.9 / 155.1 / 155.0 |
| daemon CPU, % | 140.54 / 137.69 / 136.82 / 138.79 | 138.23 / 137.81 / 139.5 / 137.72 |
| daemon PSS, MiB | 36.8 / 37.0 / 37.3 / 37.7 | 35.2 / 37.2 / 37.5 / 37.8 |
| key p50, ms | 1.83 / 1.49 / 1.21 / 1.57 | 1.56 / 1.73 / 1.44 / 1.19 |
| key p99, ms | 15.28 / 15.11 / 13.25 / 9.99 | 8.65 / 19.11 / 12.76 / 9.57 |
| window start p50, ms | 15.78 / 15.4 / 18.67 / 15.53 | 13.74 / 19.77 / 18.48 / 18.06 |
| window start p99, ms | 54.18 / 56.75 / 56.21 / 47.64 | 59.63 / 49.1 / 53.5 / 49.12 |

- Even. Turns finished are 8,768 and 8,683 at the median (-1.0%), with
  overlapping ranges (8,444 to 8,925 and 8,406 to 8,965); daemon CPU
  138.2 and 138.0%, daemon PSS 37.2 and 37.4 MiB, windows PSS 155.4 and
  155.0 MiB.
- Window start p50 is 15.7 and 18.3 ms at the median, with overlapping
  ranges (15.4 to 18.7 and 13.7 to 19.8); its p99 is 55.2 and 51.3 ms.
  Key times are within noise.
- This bench sends no spoken messages and opens no `/voice`. The spoken
  mark's own cost is in #1629's section above, and `/voice`'s start from
  the conversation is read beside the window (#1628).

### Store test

`tests/test_release_stores.py` with the 0.12.5 fixture
(`tests/fixtures/store-v0.12.5.sql`, made from the published daemon) and
0.12.4's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.3's fixture goes, keeping the last
two releases'.

## Release 0.12.6 against 0.12.5

0.12.6 is a patch release. It holds every pull request since 0.12.5
(#1631 to #1633). Neither the protocol (120) nor the schema (125) moves:
the changes are in `/voice` (#1631, #1633) and in the release fixture and
these measurements (#1632).

This measures v0.12.5 (5d29652) against v0.12.6 (5726665), with the same
setup as "Release 0.12.5 against 0.12.4": release builds (glibc) on one
4-core Linux container, each side built with `cargo build --release
--locked --bin agent`, then `-p sonny --bin sonny`, in its own worktree and
target folder; each side its own daemon and Sonny, with its own
10,000-agent seed; base and head alternated, binaries copied fresh and the
page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.5 | 0.12.6 |
| --- | ---: | ---: |
| window start, s | 0.081 / 0.061 / 0.069 / 0.083 / 0.083 / 0.093 | 0.076 / 0.068 / 0.113 / 0.073 / 0.075 / 0.075 |
| key p99, ms | 1.83 / 1.61 / 1.79 / 1.78 / 1.67 / 1.82 | 1.7 / 1.69 / 1.74 / 1.93 / 1.77 / 3.77 |
| turn p50, ms | 48.09 / 47.97 / 47.94 / 48.1 / 47.97 / 47.96 | 47.98 / 47.95 / 47.98 / 48.04 / 47.94 / 47.9 |
| turn p99, ms | 53.08 / 48.79 / 51.34 / 51.62 / 52.46 / 52.95 | 52.62 / 52.41 / 49.07 / 52.35 / 52.15 / 53.36 |
| idle daemon PSS, MiB | 18.3 / 18.2 / 19.0 / 18.0 / 18.1 / 18.7 | 18.4 / 18.6 / 18.5 / 18.4 / 18.6 / 18.4 |
| idle window PSS, MiB | 16.5 / 16.3 / 16.2 / 16.0 / 16.3 / 15.8 | 16.3 / 16.3 / 16.4 / 16.3 / 16.5 / 16.3 |
| idle window wakeups, /s | 4.6 / 4.5 / 4.6 / 4.6 / 4.5 / 4.6 | 4.5 / 4.5 / 4.5 / 4.6 / 4.6 / 4.6 |

- Even. Window start is 82 and 75.5 ms at the median, with overlapping
  ranges (61 to 93 and 68 to 113 ms). Key p99's medians are 1.8 and
  1.76 ms (one 0.12.6 round at 3.8 ms). Turns are even.
- Idle daemon PSS is 18.25 and 18.45 MiB at the median (+0.2 MiB, inside
  0.12.5's range); idle window PSS 16.25 and 16.3 MiB.
- Window start is slower on both sides than in 0.12.5's section (48 ms):
  this container is another machine, so compare within the table only.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.5 | 0.12.6 |
| --- | ---: | ---: |
| turns finished | 8152 / 8206 / 8447 / 8401 | 8418 / 8573 / 8532 / 8336 |
| scripts finished | 978 / 981 / 1022 / 998 | 1014 / 1030 / 1022 / 985 |
| windows CPU, % | 4.33 / 4.7 / 4.29 / 4.64 | 4.49 / 4.19 / 4.53 / 4.54 |
| windows PSS, MiB | 155.3 / 155.2 / 155.5 / 155.4 | 155.4 / 156.0 / 155.4 / 155.7 |
| daemon CPU, % | 133.22 / 134.2 / 133.71 / 134.45 | 131.53 / 134.36 / 134.89 / 135.12 |
| daemon PSS, MiB | 37.3 / 37.4 / 37.4 / 37.0 | 37.5 / 36.0 / 37.8 / 36.3 |
| key p50, ms | 1.11 / 1.06 / 1.07 / 1.15 | 1.13 / 1.06 / 0.94 / 1.19 |
| key p99, ms | 8.07 / 10.11 / 13.81 / 8.46 | 12.15 / 6.19 / 7.78 / 10.07 |
| window start p50, ms | 17.66 / 18.49 / 15.5 / 16.28 | 17.03 / 18.87 / 16.98 / 16.26 |
| window start p99, ms | 79.58 / 86.65 / 78.4 / 68.47 | 87.84 / 72.46 / 74.85 / 84.03 |

- Even. Turns finished are 8,304 and 8,475 at the median (+2.1%), with
  overlapping ranges (8,152 to 8,447 and 8,336 to 8,573); daemon CPU
  134.0 and 134.6%, daemon PSS 37.35 and 36.9 MiB, windows PSS 155.35 and
  155.55 MiB.
- Window start and key times are within noise.
- This bench opens no `/voice`, the only place 0.12.6 changes what runs.
  Voice's context is now a short text (1,200 tokens at most) built beside
  the window, where 0.12.5 built a history of up to 200 KB.

### Store test

`tests/test_release_stores.py` with the 0.12.6 fixture
(`tests/fixtures/store-v0.12.6.sql`, made from the published daemon) and
0.12.5's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.4's fixture goes, keeping the last
two releases'.

## Release 0.12.7 against 0.12.6

0.12.7 is a patch release. It holds every pull request since 0.12.6
(#1634 to #1636). Neither the protocol (120) nor the schema (125) moves:
the changes are in `/voice` (#1635), in compaction's catch-up (#1636) and
in the release fixture and these measurements (#1634).

This measures v0.12.6 (5726665) against v0.12.7 (ba85ee8), with the same
setup as "Release 0.12.6 against 0.12.5": release builds (glibc) on one
4-core Linux container, each side built with `cargo build --release
--locked --bin agent`, then `-p sonny --bin sonny`, in its own worktree and
target folder; each side its own daemon and Sonny, with its own
10,000-agent seed; base and head alternated, binaries copied fresh and the
page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.6 | 0.12.7 |
| --- | ---: | ---: |
| window start, s | 0.052 / 0.053 / 0.066 / 0.051 / 0.054 / 0.048 | 0.05 / 0.048 / 0.053 / 0.05 / 0.059 / 0.057 |
| key p99, ms | 1.65 / 2.0 / 1.36 / 3.79 / 1.5 / 1.48 | 1.23 / 1.59 / 1.2 / 1.39 / 6.73 / 1.44 |
| turn p50, ms | 47.88 / 47.92 / 47.96 / 47.88 / 48.06 / 47.96 | 47.91 / 47.99 / 47.9 / 47.77 / 47.97 / 48.02 |
| turn p99, ms | 56.45 / 51.89 / 52.46 / 52.27 / 53.86 / 48.71 | 48.52 / 52.79 / 48.66 / 48.64 / 50.0 / 51.25 |
| idle daemon PSS, MiB | 18.2 / 18.4 / 18.4 / 18.4 / 18.1 / 17.7 | 18.4 / 18.6 / 18.6 / 18.3 / 17.6 / 18.7 |
| idle window PSS, MiB | 16.4 / 16.3 / 16.4 / 16.3 / 16.2 / 16.3 | 16.1 / 16.4 / 16.3 / 16.3 / 16.2 / 16.2 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.5 / 4.6 / 4.6 / 4.6 | 4.6 / 4.5 / 4.6 / 4.5 / 4.5 / 4.6 |

- Even. Window start is 52.5 and 51.5 ms at the median; key p99's medians
  are 1.58 and 1.42 ms (one round a side above 3 ms). Turn p50 is 47.94 ms
  on both sides; turn p99's medians are 52.4 and 49.3 ms, with overlapping
  ranges.
- Idle daemon PSS is 18.3 and 18.5 MiB at the median (+0.2 MiB, inside
  0.12.6's range); idle window PSS 16.3 and 16.25 MiB.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.6 | 0.12.7 |
| --- | ---: | ---: |
| turns finished | 9150 / 8664 / 8904 / 8872 | 8490 / 8919 / 9007 / 8852 |
| scripts finished | 1123 / 1065 / 1103 / 1082 | 1038 / 1101 / 1122 / 1101 |
| windows CPU, % | 4.73 / 4.98 / 5.03 / 4.93 | 5.73 / 4.68 / 4.59 / 5.34 |
| windows PSS, MiB | 154.4 / 154.4 / 154.7 / 155.4 | 154.5 / 154.6 / 154.7 / 155.3 |
| daemon CPU, % | 135.68 / 137.47 / 134.87 / 137.43 | 137.95 / 136.84 / 136.58 / 135.43 |
| daemon PSS, MiB | 36.7 / 36.1 / 37.0 / 36.1 | 36.1 / 38.9 / 36.7 / 38.1 |
| key p50, ms | 1.31 / 1.58 / 1.38 / 1.52 | 2.15 / 1.36 / 1.42 / 1.38 |
| key p99, ms | 11.53 / 9.97 / 8.64 / 13.15 | 26.78 / 10.94 / 8.34 / 10.34 |
| window start p50, ms | 22.68 / 25.89 / 17.64 / 17.28 | 24.26 / 17.94 / 14.53 / 18.59 |
| window start p99, ms | 49.71 / 51.2 / 62.94 / 50.15 | 50.91 / 49.32 / 48.97 / 52.62 |

- Even. Turns finished are 8,888 and 8,886 at the median, scripts 1,093
  and 1,101; daemon CPU 136.6 and 136.7%, windows PSS 154.55 and
  154.65 MiB.
- Daemon PSS is 36.4 and 37.4 MiB at the median, with overlapping ranges
  (36.1 to 37.0 and 36.1 to 38.9); 0.12.6's own section moved as much
  between rounds.
- Key and window start times are within noise. 0.12.7's first round, the
  one that made its seed, has the one key p99 above 14 ms (26.8 ms).
- This bench opens no `/voice` and its synthetic agents never reach a
  compaction boundary, the two places 0.12.7 changes what runs.

### Store test

`tests/test_release_stores.py` with the 0.12.7 fixture
(`tests/fixtures/store-v0.12.7.sql`, made from the published daemon) and
0.12.6's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.5's fixture goes, keeping the last
two releases'.


## Answers waiting in line (protocol 121), 2026-12-08

A message keeps the `relates_to` it was sent with until a turn takes it,
and now says it back: in its `queued`, `attached`, `accepted` and `steered`
events, and in its `messages` row (a `LEFT JOIN` on `relations(message)`,
indexed). No store job is added on a turn's path. `accepted` and `steered`
read the kept relation inside the transaction they already hold.

`bench/answers_in_line.py`, main 1738794 against the branch, both release
builds, on one synthetic store per size. Sonny opens on `p0.lead`, whose
30 tasks each asked a question and then were kept busy. The bench sends 10
answers from outside the window, takes half of them back, then lets every
turn go. Each cell is the median of four rounds, alternating which side
goes first: time, then window+daemon CPU, requests, bytes the window read,
and the window's anonymous PSS.

| agents | step | main | branch |
| ---: | --- | --- | --- |
| 50 | window opens: footer counts | 0.42 s · 0.04+0.11 s CPU · 226 req · 239 KiB · 5.2 MiB | 0.44 s · 0.06+0.11 s CPU · 258 req · 232 KiB · 5.2 MiB |
| 50 | answers sent: footer stops counting them | never · 0.11+0.02 s CPU · 21 req · 200 KiB · 5.3 MiB | 2.58 s · 0.03+0.02 s CPU · 39 req · 61 KiB · 5.3 MiB |
| 50 | half taken back: counted again | never · 0.1+0.01 s CPU · 21 req · 195 KiB · 5.3 MiB | 2.54 s · 0.01+0.01 s CPU · 41 req · 60 KiB · 5.4 MiB |
| 50 | turns take the rest: footer settles | 2.37 s · 0.03+0.08 s CPU · 233 req · 164 KiB · 5.5 MiB | 0.0 s · 0.03+0.06 s CPU · 119 req · 47 KiB · 5.4 MiB |
| 5,000 | window opens: footer counts | 0.55 s · 0.53+3.7 s CPU · 10147 req · 5929 KiB · 6.7 MiB | 0.54 s · 0.59+4.14 s CPU · 10179 req · 5932 KiB · 6.6 MiB |
| 5,000 | answers sent: footer stops counting them | never · 0.1+0.02 s CPU · 21 req · 201 KiB · 6.7 MiB | 2.37 s · 0.02+0.02 s CPU · 39 req · 62 KiB · 6.7 MiB |
| 5,000 | half taken back: counted again | never · 0.09+0.02 s CPU · 21 req · 196 KiB · 6.7 MiB | 2.51 s · 0.01+0.01 s CPU · 41 req · 60 KiB · 6.7 MiB |
| 5,000 | turns take the rest: footer settles | 2.39 s · 0.03+0.08 s CPU · 233 req · 168 KiB · 6.8 MiB | 0.0 s · 0.01+0.06 s CPU · 120 req · 50 KiB · 6.7 MiB |
| 10,000 | window opens: footer counts | 0.6 s · 1.15+8.29 s CPU · 20169 req · 11735 KiB · 8.1 MiB | 0.56 s · 1.08+7.82 s CPU · 20201 req · 11738 KiB · 8.1 MiB |
| 10,000 | answers sent: footer stops counting them | never · 0.1+0.03 s CPU · 21 req · 201 KiB · 8.1 MiB | 2.18 s · 0.01+0.01 s CPU · 39 req · 62 KiB · 8.1 MiB |
| 10,000 | half taken back: counted again | never · 0.1+0.02 s CPU · 21 req · 196 KiB · 8.1 MiB | 2.5 s · 0.02+0.02 s CPU · 41 req · 60 KiB · 8.1 MiB |
| 10,000 | turns take the rest: footer settles | 1.45 s · 0.03+0.07 s CPU · 233 req · 169 KiB · 8.1 MiB | 0.0 s · 0.02+0.05 s CPU · 119 req · 49 KiB · 8.2 MiB |

Observations:

- **Answering.** On main the footer never stops counting a question whose answer waits in line: the 30 s in the bench is its limit. Here it stops in 1.6 to 2.6 s, the time it takes a window to draw again after the event. That costs 39 small requests where main made 21 (its own redraws), and a third of the bytes.
- **Take-back.** Taken back unread, the question is counted again in about 2.5 s. On main it was never uncounted.
- **Read-in.** Once a turn takes the answer in, the footer is already right (0 s against 1.4 to 2.4 s on main). It reads half the requests and a third of the bytes, because the window settles the question where it stands instead of reading the agent's history again.
- **Window start.** Even at every size.
  - The time to the first count is within 0.05 s of main: 0.44 against 0.42 s at 50, 0.54 against 0.55 at 5,000, 0.56 against 0.60 at 10,000.
  - Window CPU, daemon CPU and the window's memory fall inside main's own spread across the four rounds. At 5,000 the daemon took 3.5 to 4.5 s on both sides; at 10,000, 7.6 to 8.1 here against 7.7 to 8.7.
  - It makes 32 more `messages` reads than main at every size, each indexed and a few hundred bytes. Thirty read the line of each busy agent with a question open, as its history is read. Two read a whole project's lines for `/status`, one per pass. Nobody else's line is read.
- **Memory.** A heap profile (`valgrind --tool=massif`) of the window at 10,000 agents right after it opens comes to 12.466 MB here against 12.462 MB on main, with a peak of 13.04 against 13.03 MB. An earlier version of this branch held 24 bytes more for every agent it had read (+0.39 MB at 10,000). The answers waiting in a line now travel beside a read and are never kept.


## Open questions read at once (protocol 122), 2026-12-09

`relations` takes a GLOB pattern in `bot`: a page reads the store's
relations newest first, by id, and lists those of every bot the pattern
names (with the forks reading each), up to 1024 looked at. No schema
change; the forks the pattern names are read whole once a page (`SCAN
forks`, listed in `bench/query_plans.py` as structural: a row a fork,
fewer than the bots a pattern names). Sonny reads every agent's open
questions from the `opened`, `answer` and `closed` relations, then each
open question whole at its call, in place of reading each agent's newest
400 history entries.

`bench/asks_at_once.py`, release builds of main b511936 and the branch,
two rounds alternating which side goes first, on one synthetic store:
5,000 agents in 50 projects (every hundredth with 120 turns, the rest
about 6), 1,000 forks, 100,000 ask relations (half answered), 22 open
questions in `p0`: 30 askers (a third answered) and the lead, which asked
once 150 turns back and once at its newest. Sonny opens on `p0.lead`,
first on a store no window has opened (cold), then again (warm), then
**Projects**.

| step | measure | main | branch |
| --- | --- | --- | --- |
| cold | every question counted | 10.34 / 11.69 s | 0.69 / 0.81 s |
| cold | counts the footer showed | 0, 21, 22 | 0, 22 |
| cold | requests / bytes read | 12,309 / 35.8 MiB | 444-455 / 18.1-19.4 MiB |
| cold | window CPU | 1.64 / 1.87 s | 0.41 / 0.61 s |
| cold + warm | daemon CPU | 21.67 / 22.43 s | 17.14 / 17.15 s |
| warm | every question counted | 3.28 / 3.57 s | 0.44 / 0.44 s |
| warm | settled | 3.78 / 4.07 s | 2.44 s (second round) |
| warm | requests / bytes read | 7,161 / 9.1 MiB | 372-387 / 18.2-19.3 MiB |
| warm | daemon CPU | 1.40 / 1.48 s | 1.02 s (second round) |
| warm | window anonymous memory | 9.3 / 10.4 MiB | 9.7 / 9.8 MiB |
| Projects | every project listed | 0.16 / 0.16 s | 0.11 / 0.11 s |

Observations:

- **Counting.** Every question is counted in under a second on a cold
  store, where main took 10 to 12 s and showed 21 before 22: its lead's
  older question came only once the store's follow read its history. The
  footer now shows no count until the window's own count lands, so the
  first number it shows is the whole one.
- **Daemon.** One read of every relation of the store takes about 0.8 s of
  daemon CPU at 120,000 listed (100,000 plus the forks' copies). An earlier
  version built the list of every named bot again for each page (3.1 s);
  the bots are now looked up as a page meets them and the forks read once
  a page.
- **Bytes.** A warm start reads twice main's bytes in a twentieth of its
  requests: every ask relation of the store, where main took the questions
  a window had kept beside the store. That keep goes; nothing is kept.
- **Cold rounds.** In the branch's first round the one-time upgrade work
  of a store no window has opened ran after the window settled, so its
  daemon CPU (14.5 s) fell in the warm step. The table gives cold and warm
  together for both sides, and the warm step of the second round.
- **Memory.** With pages of 4,096 the window's anonymous memory after a
  cold start was 20 to 23 MiB, freed pages held in other threads' arenas
  (12.3 MiB with `MALLOC_ARENA_MAX=1`). Pages of 1,024 cost the daemon
  nothing more and bring it to within main's spread warm; cold it is 9.7
  and 12.0 MiB against 9.2 and 10.2. The fold keeps only the asks still
  open and a hash for each settled one.

## Release 0.12.8 against 0.12.7

0.12.8 is a patch release. It holds every pull request since 0.12.7
(#1637 to #1659). The protocol moves from 120 to 121 (#1653, a waiting
message says what it relates to); the schema stays 125.

This measures v0.12.7 (ba85ee8) against main at 45d493f, one commit
before the v0.12.8 tag (bdf6c19): #1659 after it only changes how a
window keeps a card's waiting answer, and the daemon is the same,
with the same setup as "Release 0.12.7 against 0.12.6": release builds
(glibc) on one 4-core Linux container, each side built with `cargo build
--release --locked --bin agent`, then `-p sonny --bin sonny`, in its own
worktree and target folder; each side its own daemon and Sonny, with its
own 10,000-agent seed; base and head alternated, binaries copied fresh and
the page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.7 | 0.12.8 |
| --- | ---: | ---: |
| window start, s | 0.055 / 0.047 / 0.043 / 0.049 / 0.042 / 0.051 | 0.051 / 0.043 / 0.049 / 0.039 / 0.05 / 0.043 |
| key p99, ms | 1.35 / 4.42 / 1.64 / 1.33 / 1.62 / 1.12 | 1.44 / 1.07 / 1.26 / 1.23 / 1.61 / 1.04 |
| turn p50, ms | 48.02 / 44.47 / 45.77 / 44.81 / 44.29 / 44.44 | 47.9 / 44.09 / 48.09 / 44.04 / 47.89 / 44.77 |
| turn p99, ms | 51.72 / 49.87 / 51.34 / 48.67 / 49.99 / 49.21 | 52.2 / 47.8 / 52.14 / 107.84 / 51.96 / 58.75 |
| idle daemon PSS, MiB | 18.3 / 17.7 / 18.3 / 18.5 / 18.3 / 18.3 | 18.4 / 18.7 / 18.4 / 18.7 / 18.4 / 18.5 |
| idle window PSS, MiB | 16.1 / 16.2 / 16.3 / 16.2 / 16.5 / 16.2 | 16.7 / 16.6 / 16.8 / 16.7 / 16.4 / 16.6 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.5 / 4.6 / 4.6 / 4.6 | 4.6 / 4.5 / 4.5 / 4.6 / 4.5 / 4.6 |

- Even on speed. Window start is 48 and 46 ms at the median, key p99
  1.49 and 1.25 ms, turn p50 44.6 and 46.3 ms (both sides land on 44 or
  48 ms by round). Turn p99's medians are 49.9 and 52.2 ms; 0.12.8's one
  round at 107.8 ms is a single slow turn of 30.
- Idle window PSS reads 16.2 and 16.65 MiB at the median. Split by
  `smaps_rollup` over three more rounds a side, the window's anonymous
  memory is even (4.62 and 4.61 MiB at the median) and the difference is
  in file pages of the binary, which move by as much between rounds.
  Idle daemon PSS is 18.3 and 18.45 MiB.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.7 | 0.12.8 |
| --- | ---: | ---: |
| turns finished | 8495 / 8742 / 8594 / 8817 | 8975 / 8605 / 8556 / 8347 |
| scripts finished | 1024 / 1071 / 1047 / 1089 | 1106 / 1042 / 1031 / 1004 |
| windows CPU, % | 5.03 / 5.38 / 5.14 / 4.58 | 4.79 / 4.89 / 5.18 / 5.33 |
| windows PSS, MiB | 154.9 / 154.4 / 155.6 / 154.7 | 155.9 / 156.6 / 156.1 / 156.7 |
| daemon CPU, % | 142.34 / 140.83 / 142.18 / 140.76 | 139.68 / 143.02 / 141.56 / 143.03 |
| daemon PSS, MiB | 35.9 / 37.4 / 37.9 / 36.6 | 37.2 / 38.2 / 37.4 / 37.6 |
| key p50, ms | 1.73 / 1.57 / 1.53 / 1.48 | 1.17 / 1.42 / 1.6 / 1.63 |
| key p99, ms | 15.47 / 11.87 / 14.54 / 12.16 | 12.1 / 16.81 / 12.71 / 15.07 |
| window start p50, ms | 19.6 / 18.39 / 27.77 / 18.88 | 16.83 / 13.23 / 17.5 / 18.42 |
| window start p99, ms | 47.28 / 51.88 / 51.08 / 49.26 | 49.77 / 60.07 / 51.72 / 63.01 |

- Even. Turns finished are 8,668 and 8,581 at the median with
  overlapping ranges (8,495 to 8,817 and 8,347 to 8,975), scripts 1,059
  and 1,037 (also overlapping); daemon CPU 141.5 and 142.3%, windows CPU
  5.08 and 5.04%.
- Windows PSS over 32 windows is 154.8 and 156.35 MiB (+0.05 MiB a
  window, smaller than the low end's file-page difference for one
  window); it was not split by `smaps_rollup` here. Daemon PSS is 37.0 and 37.5 MiB, inside
  0.12.7's own range.
- Key times are within noise. Window start p99 is 50.2 and 55.9 ms at the
  median, from two rounds at 60 and 63 ms; p50 is 19.2 and 17.2 ms.

### Store test

`tests/test_release_stores.py` with the 0.12.8 fixture
(`tests/fixtures/store-v0.12.8.sql`, made from the published daemon) and
0.12.7's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.6's fixture goes, keeping the last
two releases'.

## Several accounts per provider, one account against main, 2026-12-09

Measured in a 4-CPU cloud container: main at abfdae7 against this change
(on b511936, the change's code otherwise as in the pull request), release
builds, binaries copied together, base and head alternated. Every bot runs
on one account, the shape every existing setup keeps: each call adds one
check that the provider has no other instance.

`bench.fleet_screen --max-active 32`, three rounds a side:

| Agents | Measure | Main | This change |
| --- | --- | ---: | ---: |
| 50 | turns/s | 47.8 (47.7 to 47.9) | 48.1 (47.8 to 48.1) |
| | turn p95, ms | 509 (508 to 514) | 509 (508 to 509) |
| | RSS parked, MiB | 24.9 (24.0 to 25.36) | 25.51 (25.19 to 25.52) |
| | restart settled, s | 0.385 (0.365 to 0.408) | 0.384 (0.378 to 0.389) |
| 5,000 | turns/s | 62.9 (62.9 to 62.9) | 62.9 (62.8 to 62.9) |
| | turn p95, ms | 508 (508 to 508) | 509 (509 to 509) |
| | RSS parked, MiB | 29.74 (29.61 to 29.79) | 29.99 (29.85 to 30.23) |
| | park, s | 4.12 (4.07 to 4.18) | 4.15 (4.13 to 4.22) |
| | parked drain, s | 4.34 (4.25 to 4.42) | 4.33 (4.16 to 4.49) |
| | restart settled, s | 0.407 (0.405 to 0.41) | 0.401 (0.382 to 0.402) |

Parked RSS at 5,000 read 0.25 MiB higher. Three more rounds a side with
both binaries' page cache dropped before each run read 27.18, 27.21, 27.11
against 27.39, 27.24, 27.25 MiB: the 0.07 MiB left is about the binary's
94 KiB of new code. Nothing per bot is added with one account.

`bench.perf_gate` over three alternating rounds of the Perf workflow's
benches (store work per turn counted the same on both sides):

| Bench | Measure | Main | This change |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 42.997 | 37.792 |
| admission | burst submit p99, ms | 5.552 | 4.437 |
| completion | release to terminal p99, ms | 11.54 | 10.358 |
| footprint | idle RSS, MiB | 18.885 | 19.031 |
| footprint | CPU per turn, ms | 1.05 | 0.962 |
| lifecycle | CPU, s | 0.69 | 0.68 |
| lifecycle | p95 turn, ms | 585.372 | 582.867 |
| lifecycle | peak RSS, MiB | 28.883 | 28.941 |

Even: the head's medians are lower or within 1% on every row.

## Detached commands keep their exit code across a restart, 2026-12-09

A detached command on a handle now runs under a shell that runs it as a
shell of its own would, then writes its exit status on its own output and
exits with it, as podman's conmon writes a container's for whoever manages
it later. The daemon points that output at `STORE.exits/ID` before the
spawn, so a sandbox needs no new rule: the file is open before the
sandbox starts. A daemon that found the command again, and is not its
parent, reads the file when it ends; the daemon that started it still
reaps it. The file goes once the end is recorded. Nothing changes on a
foreground, background or terminal call: only `sh`'s arguments became a
slice.

Per detached command: one more shell process while it runs (about 3.4 MiB
RSS, mostly shared pages), one small file made off the runtime thread
before it starts, one read and one remove after it ends. Daemon start
reads one file per detached row that ended while no daemon ran.

48 detached `sleep 8; exit 3` turns on one bot, then a wait on every
handle, main b511936 against the branch, release builds, Linux, four
alternating rounds (median, then range):

| | main | branch |
| --- | --- | --- |
| turn p50, ms | 94.95 (94.86–95.03) | 94.98 (94.83–95.00) |
| turn p95, ms | 97.2 (95.9–98.7) | 97.6 (95.8–99.0) |
| until every end is recorded, s | 12.52 (12.51–12.52) | 12.54 (12.52–12.54) |
| daemon CPU, s | 0.51 (0.50–0.54) | 0.54 (0.52–0.56) |
| daemon peak RSS, MiB | 23.5 (23.0–23.9) | 22.4 (22.0–22.7) |
| processes in a running command's group | 2 | 3 |

Sandboxed (bubblewrap, workspace-write), the same: turn p50 95.01 and
95.00 ms, ends recorded by 12.54 and 12.55 s, daemon CPU 0.53 and 0.54 s,
peak RSS 24.2 and 22.5 MiB. Even: every time and CPU range overlaps
main's.

## Release 0.12.9 against 0.12.8

0.12.9 is a patch release. It holds every pull request since 0.12.8
(#1657 to #1678). The protocol moves from 121 to 122 (#1676, `relations`
takes a bot pattern); the schema stays 125.

This measures v0.12.8 (bdf6c19) against main at 7b4811a, one commit
before the v0.12.9 tag (2ef6c5b): #1678 after it only changes how
`sonny acp` reads a lead's questions when a thread binds, and the daemon
is the same, with the same setup as "Release 0.12.8 against 0.12.7":
release builds (glibc) on one 4-core Linux container, each side built
with `cargo build --release --locked --bin agent`, then `-p sonny --bin
sonny`, in its own worktree and target folder; each side its own daemon
and Sonny, with its own 10,000-agent seed; base and head alternated,
binaries copied fresh and the page cache dropped before each run.

### Low end

`bench.ends --end low`, twelve rounds a side.

| Measure | 0.12.8 | 0.12.9 |
| --- | ---: | ---: |
| window start, s | 0.037 / 0.033 / 0.059 / 0.038 / 0.039 / 0.034 / 0.045 / 0.034 / 0.034 / 0.033 / 0.031 / 0.036 | 0.036 / 0.026 / 0.044 / 0.034 / 0.03 / 0.032 / 0.037 / 0.043 / 0.047 / 0.034 / 0.034 / 0.038 |
| key p99, ms | 1.37 / 1.35 / 1.46 / 3.67 / 1.04 / 0.92 / 1.29 / 1.2 / 1.21 / 2.26 / 1.37 / 2.43 | 1.3 / 2.29 / 1.55 / 2.17 / 3.68 / 1.52 / 10.43 / 1.04 / 1.25 / 3.13 / 1.45 / 0.89 |
| turn p50, ms | 44.43 / 46.38 / 44.62 / 47.73 / 44.17 / 44.18 / 45.95 / 47.02 / 48 / 47.79 / 47.63 / 47.58 | 46.09 / 47.29 / 47.99 / 44.4 / 47.74 / 47.48 / 47.53 / 46.98 / 44.44 / 44.55 / 47.96 / 45.39 |
| turn p99, ms | 48.57 / 52.5 / 48.43 / 63.9 / 48.54 / 48.16 / 48.28 / 55.86 / 50.86 / 51.91 / 52.73 / 48.74 | 52.41 / 48.62 / 52.16 / 52.8 / 51.44 / 50.13 / 51.8 / 48.36 / 48.4 / 48.59 / 53.84 / 48.34 |
| idle daemon PSS, MiB | 18.5 / 18.3 / 18 / 18.3 / 18.5 / 18.4 / 18.3 / 18.4 / 18.4 / 18.9 / 18.4 / 17.9 | 18.4 / 18.9 / 18.6 / 18.4 / 18.4 / 18.5 / 18.3 / 18.5 / 18.6 / 18.4 / 18.4 / 18.4 |
| idle window PSS, MiB | 16.5 / 16.7 / 16.8 / 16.6 / 16.3 / 16.5 / 16.2 / 16.6 / 16.5 / 16.5 / 16.7 / 16.6 | 17.1 / 16.6 / 16.5 / 16.5 / 16.5 / 16.8 / 16.4 / 16.6 / 16.5 / 16.7 / 16.8 / 16.3 |
| idle window wakeups, /s | 4.5 / 4.6 / 4.5 / 4.6 / 4.6 / 4.5 / 4.5 / 4.6 / 4.6 / 4.6 / 4.6 / 4.6 | 4.5 / 4.6 / 4.5 / 4.5 / 4.5 / 4.6 / 4.5 / 4.5 / 4.5 / 4.5 / 4.5 / 4.5 |

- Even. Window start is 35 ms on both at the median, key p99 1.36 and
  1.53 ms. Turn p50 is 46.7 and 47.1 ms: both sides land on 44 or 48 ms
  by round, as before, and six rounds a side first read 44.5 and 47.4 ms
  only because more of 0.12.9's landed on 48. Turn p99 is 49.8 and 50.8 ms.
- Idle daemon PSS is 18.4 MiB on both, idle window PSS 16.55 and 16.55
  MiB, wakeups 4.6 and 4.5 a second.

### High end

`bench.ends --end high --windows 32 --layout spread`, four rounds a side.

| Measure | 0.12.8 | 0.12.9 |
| --- | ---: | ---: |
| turns finished | 9006 / 9107 / 9120 / 8827 | 9117 / 9107 / 8435 / 8992 |
| scripts finished | 1113 / 1137 / 1128 / 1094 | 1130 / 1132 / 1019 / 1107 |
| windows CPU, % | 5.57 / 4.94 / 5.27 / 5.33 | 4.94 / 4.72 / 5.96 / 5.33 |
| windows PSS, MiB | 155.7 / 155.7 / 156 / 155.6 | 154.7 / 154.6 / 154.8 / 154.4 |
| daemon CPU, % | 146.65 / 145.73 / 144.11 / 144.63 | 145.66 / 143.98 / 145.58 / 143.69 |
| daemon PSS, MiB | 37.8 / 36.9 / 38 / 37.3 | 38.3 / 36.7 / 37.8 / 37.7 |
| key p50, ms | 1.73 / 1.52 / 1.94 / 1.87 | 1.31 / 1.49 / 2.67 / 1.74 |
| key p99, ms | 14.43 / 10.39 / 20.44 / 11.5 | 10.82 / 8.54 / 20.01 / 15.91 |
| window start p50, ms | 17.01 / 18.13 / 19.78 / 17.53 | 18.95 / 15.24 / 15.43 / 17.81 |
| window start p99, ms | 48.33 / 47.69 / 47.86 / 48 | 51.49 / 46.76 / 48.63 / 47.43 |

- Even. Turns finished are 9,057 and 9,050 at the median, scripts 1,121
  and 1,119; 0.12.9's third round (8,435) is low on both counts, and its
  other three are inside 0.12.8's range. Daemon CPU is 145.2 and 144.8%,
  windows CPU 5.30 and 5.13%.
- Windows PSS over 32 windows is 155.7 and 154.65 MiB, daemon PSS 37.55
  and 37.75 MiB.
- Key p50 is 1.80 and 1.61 ms, p99 12.96 and 13.37 ms; window start p50
  17.8 and 16.6 ms, p99 47.9 and 48.0 ms.

An earlier run on main with #1676 merged in (18b39a7, six low and four
high rounds) read the same: even at both ends.

### Store test

`tests/test_release_stores.py` with the 0.12.9 fixture
(`tests/fixtures/store-v0.12.9.sql`, made from the published daemon) and
0.12.8's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.7's fixture goes, keeping the last
two releases'.

## Flags (schema 126, protocol 123), 2026-12-10

A relation may raise or lower a named flag on the entry it is about, and
the daemon keeps each bot's flags raised now (`flags`), so `flagged` reads
what is open without reading every relation that opened or settled it.
Sonny raises `sonny.ask` with each question and lowers it with its answer
or close; its windows, Projects and `/sky` read open questions from
`flagged`. A store that never had flags gets them once, in the
background: one read of every ask relation and of every flag, the
differences raised or lowered, and the agents that changed read again.

Release builds of 0.12.8, 0.12.9 and the branch, on a copy of
`bench/lead_switch.py`'s 5,000-agent store with 400,000 settled ask
relations, 400,000 other relations, 2,000 forks and 130 open questions on
`p1.lead`. The branch's store had its flags raised beforehand (the step
below). Switch: `p1.lead` from **Projects** while three other windows sit
on `/sky`. Times in ms unless marked.

| step | measure | 0.12.8 | 0.12.9 | branch |
| --- | --- | --- | --- | --- |
| switch, busy | to the conversation | 32-52 | 292-2,382 | 31-41 |
| `/sky` | drawn | 505 | 12,268 | 625 |
| `/sky` | daemon CPU | 6.5 s | 9.9 s | 0.35 s |
| open | to the conversation | 36 | 46 | 40 |
| open | settled | 10.6 s | 8.9 s | 1.6 s |
| open | daemon CPU / MiB read | 7.2 s / 43 | 6.2 s / 84 | 0.6 s / 8 |
| Projects | listed | 2.5 | 2.6 | 2.4 |

At 50 agents a switch takes 26-27 ms on all three (new, again and back).

Observations:

- **Reads.** `flagged` reads the flags table by its `(flag, relation,
  bot_id)` index and each row's relation by id: 0.5 ms for every flag of
  the 400,000-relation store. Every statement's plan in
  `bench/query_plans.py` uses an index.
- **One-time flags.** Raising the 340 open questions' flags on that store
  took 6.2 s from the window's start, in the background. A first version
  read each agent's ask relations and flags one agent at a time, twice
  (15 to 25 s).
- **Forks.** A fork at its source's newest entry copies the source's
  flags; one further back folds the flagged relations its history holds,
  in the order they were raised and lowered.

## Going to a lead that holds asks: 0.12.8, 0.12.9 and the open-question flags, 2026-12-10

0.12.9 made switching to a lead slow on a store with many asks (#1676 read
every relation of the lead's asks, and each open one whole, before the
switch drew), and the release's comparison did not see it:
`bench/lead_switch.py` seeded no asks. It now seeds them as a long-lived
store holds them. `p1.lead`, the first lead switched to (`asks_new`, then
`asks_again`), has 1,705 settled asks (two in three answered, the rest
closed by the agent) and 130 open ones; 1,364 more settled asks are spread
over 72 agents of the other projects, 20 of their tasks forked after; the
other rich leads have two open and one answered. The 1,705 and the 72 are
George's 0.12.9 store (1,705 asks on one lead, 3,068 over 73 agents). Then
every lap runs again (`busy_…`) while three other windows sit on `/sky`.

Release builds of v0.12.8 (bdf6c19), v0.12.9 (2ef6c5b) and the
open-question flags (#1688 at 6850d93, schema 126, protocol 123), each
built with `cargo build --release --locked --bin agent`, then `-p sonny
--bin sonny`, in its own worktree, on one 4-core Linux container; two
rounds at each size, the order of the three turned each round, six laps a
round, on one seed made by v0.12.8. Main (105f936) is v0.12.9 with test
and fixture changes only (#1679, #1680), so v0.12.9 stands for it. Each
run starts on a fresh copy of the seed, a store from before the flags, so
on #1688 `asks_new` comes a few seconds after the window starts, while
its one-time flag step may still run, and `asks_again` after it. Median
ms from Enter in Projects to the lead's newest reply drawn, then the
daemon's CPU for the step, until the window and the daemon are quiet:

| Agents | Step | 0.12.8 | 0.12.9 | #1688 | CPU 0.12.8 | CPU 0.12.9 | CPU #1688 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 50 | asks_new | 37.0 | 226.6 | 41.0 | 115 | 695 | 45 |
| 50 | asks_again | 32.1 | 188.0 | 31.1 | 75 | 550 | 35 |
| 50 | busy_asks_new | 36.4 | 223.3 | 31.9 | 80 | 550 | 30 |
| 50 | busy_asks_again | 33.5 | 173.3 | 31.9 | 10 | 360 | 20 |
| 50 | lead_new | 27.6 | 30.4 | 32.2 | 75 | 165 | 30 |
| 50 | lead_back | 26.9 | 33.3 | 25.9 | 70 | 170 | 20 |
| 5,000 | asks_new | 35.5 | 186.0 | 37.8 | 400 | 585 | 90 |
| 5,000 | asks_again | 31.1 | 161.8 | 36.8 | 65 | 505 | 60 |
| 5,000 | busy_asks_new | 43.2 | 201.2 | 38.1 | 85 | 530 | 60 |
| 5,000 | busy_asks_again | 34.3 | 166.7 | 40.5 | 15 | 365 | 25 |
| 5,000 | lead_new | 30.0 | 31.8 | 29.9 | 115 | 205 | 75 |
| 5,000 | lead_back | 30.0 | 32.8 | 29.1 | 70 | 180 | 50 |
| 10,000 | asks_new | 38.8 | 186.3 | 39.0 | 700 | 6,540 | 120 |
| 10,000 | asks_again | 34.2 | 185.4 | 38.8 | 90 | 575 | 85 |
| 10,000 | busy_asks_new | 36.8 | 229.5 | 41.8 | 95 | 625 | 90 |
| 10,000 | busy_asks_again | 36.6 | 179.7 | 35.3 | 15 | 375 | 35 |
| 10,000 | lead_new | 32.9 | 36.2 | 33.8 | 145 | 250 | 105 |
| 10,000 | lead_back | 32.4 | 36.2 | 32.5 | 90 | 220 | 75 |

- The bench shows the regression and the fix's recovery. Going to the
  lead with asks takes 162 to 230 ms on 0.12.9 against 31 to 43 ms on
  0.12.8, at every size, idle and busy; on #1688 it is 31 to 42 ms, within
  7 ms of 0.12.8 either way on every row.
- The daemon's CPU comes back too. On 0.12.9 every switch to the lead
  costs 360 to 695 ms of it, and the first at 10,000 agents 0.6 s in one
  round and 12.5 s in the other (the window and Projects reading every ask
  in the store). On #1688 it is 20
  to 120 ms, against 10 to 95 ms on 0.12.8 after its first visit, whose
  first costs 115, 400 and 700 ms at 50, 5,000 and 10,000 agents (its
  newest 400 entries read once). The window's own CPU on that switch is 25
  to 85 ms on #1688, 30 to 315 ms on 0.12.8 and 115 to 415 ms on 0.12.9.
- An earlier build of #1688 (3732507) drew as fast but read every open
  ask whole again on each switch: 275 to 590 ms of daemon CPU a switch to
  the lead. 6850d93 keeps the asks a window has read whole while they stay
  open.
- Leads without many asks draw even on all three: `lead_new` and
  `lead_back` 25 to 36 ms, idle and busy. The daemon spends 70 to 145 ms
  on such a switch idle on 0.12.8, 165 to 250 ms on 0.12.9 and 20 to 105
  ms on #1688.
- What the seed holds decides the size of it. In trial runs at 5,000
  agents (one round), with 10 open asks on `p1.lead` in place of 130 the
  switch read 51 to 58 ms on 0.12.8 and 97 to 109 ms on 0.12.9; 100,000
  more settled asks spread over every agent changed neither. The open asks
  on the lead switched to drive it, so the seed keeps 130, the number the
  thread that found the freeze reproduced it with (its 3.4 to 3.9 s busy
  switches were not reproduced on this container: 166 to 493 ms with its
  own seed and driver).

## A refused call keeps its place in line, 2026-12-10

Measured in a 4-CPU cloud container: main at 105f936 against this change
(17b1ad1, whose pacer is the merged head's), release builds, one run a
side, one after the other. `bench.pace_fairness` plays Bedrock with
`bench.streaming_model`: no rate-limit headers, a tokens-per-minute quota
charged a call's input and its reserve when it starts and settled to input
and ten times its output when it ends. 100 small agents (about 500 tokens
of instructions, and as context only their newest message and the reply
before it, so their calls stay one size) take one-call turns back to back;
one lead with a history of about 100,000 tokens takes a turn 5 s after its
last one ends. 300 s measured after 20 s of warm-up. The control's lead is
one more small agent (`--lead-bytes 0`).

| Run | Quota/min, reserve | Side | Lead turns | Lead turn, s | Lead refused/sent | Small turns | Small p50 / p95 / max, s | Quota served, M tokens |
| --- | --- | --- | ---: | --- | ---: | ---: | --- | ---: |
| tight | 600,000, 4,000 | main | 5 (one open 49 s) | 19.1 to 56.3 | 5/11 | 1,160 | 25.2 / 33.6 / 48.9 | 3.62 |
| | | this change | 8 | 17.4 to 34.8 | 7/16 | 1,066 | 28.7 / 35.1 / 55.4 | 3.76 |
| big | 1,000,000, 4,000 | main | 12 | 12.5 to 41.7 | 3/16 | 1,766 | 15.7 / 25.5 / 37.5 | 6.22 |
| | | this change | 13 | 11.2 to 21.2 | 5/19 | 1,725 | 17.2 / 21.5 / 25.8 | 6.22 |
| control | 1,000,000, 4,000 | main | 16 | 9.8 to 20.1 | 0 | 2,245 | 13.0 / 18.2 / 26.2 | 6.08 |
| | | this change | 17 | 7.7 to 19.2 | 0 | 2,281 | 12.9 / 17.8 / 21.7 | 6.11 |

On main a call refused for pace hands its place on and goes to the back of
the line when it comes back, about 100 turns. The lead's call, many times
the others', is the one refused whenever the quota runs short, so it waits
the line again after each refusal: its slowest turns took 42 to 56 s, and
one was still open at the end of the tight run. With the change it goes
first for its first three tries: its slowest turn took 21 s at the normal
quota and 35 s at the tight one, and it finished more turns. The quota
served is the same within 4%; the small agents' fewer turns are the
tokens the lead's extra turns took, one lead turn costing about as much
as 50 small ones. With calls of one size nothing changes.

The gap grows as the small agents' histories do. A first run of the
bench, which let every small agent keep its whole history (from about 500
tokens to about 2,500 by the end), so that calls grew with the turns each
side finished, saw the lead finish no turn at all in 300 s at the tight
quota on main, against 6 with the change.

The Perf workflow's matched screen (`bench.perf_gate`, base against head,
alternating rounds) on this pull request counted the same store work per
turn and warned on nothing: admission, completion, footprint, lifecycle
and Sonny within its bounds. The change adds one number to a call's place
in line and a branch taken only on a full ramp, which those benches never
reach.

## Release 0.12.10 against 0.12.9

0.12.10 is a patch release. It holds every pull request since 0.12.9
(#1679 to #1691). The protocol moves from 122 to 123 and the schema from
125 to 126 (#1688, daemon flags).

This measures v0.12.9 (2ef6c5b) against the v0.12.10 commit (cda5b68),
with the same setup as "Release 0.12.9 against 0.12.8": release builds
(glibc) on one 4-core Linux container, each side built with `cargo build
--release --locked --bin agent`, then `-p sonny --bin sonny`, in its own
worktree and target folder; each side its own daemon and Sonny, with its
own 10,000-agent seed; base and head alternated, binaries copied fresh and
the page cache dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.9 | 0.12.10 |
| --- | ---: | ---: |
| window start, s | 0.031 / 0.036 / 0.028 / 0.036 / 0.039 / 0.032 | 0.029 / 0.032 / 0.033 / 0.036 / 0.028 / 0.039 |
| key p99, ms | 1.6 / 1 / 1.34 / 0.98 / 1.47 / 1.26 | 1 / 1 / 1.08 / 1.12 / 1.32 / 1.04 |
| turn p50, ms | 43.98 / 44 / 44.63 / 44.15 / 45.05 / 44.38 | 44.02 / 43.99 / 43.96 / 44.2 / 44.15 / 44.04 |
| turn p99, ms | 46.5 / 59.66 / 48.26 / 52.04 / 48.08 / 48.46 | 45.26 / 47.89 / 48 / 48.22 / 52.18 / 45.81 |
| idle daemon PSS, MiB | 17.7 / 18.9 / 19 / 18.8 / 18.7 / 18.4 | 18.7 / 18.6 / 18.7 / 18.2 / 18.9 / 18.7 |
| idle window PSS, MiB | 16.6 / 16.4 / 16.3 / 16.3 / 16.5 / 16.5 | 16.5 / 16.9 / 16.7 / 17.2 / 16.7 / 16.4 |
| idle window wakeups, /s | 4.6 / 4.6 / 4.6 / 4.6 / 4.5 / 4.6 | 4.5 / 4.6 / 4.5 / 4.5 / 4.6 / 4.6 |

- Even. Window start is 34 and 33 ms at the median, key p99 1.30
  and 1.06 ms. Turn p50 is 44.27 and 44.03 ms, turn p99 48.4 and 48.0 ms.
- Idle daemon PSS is 18.75 and 18.7 MiB, idle window PSS 16.45 and 16.7
  MiB, wakeups 4.6 and 4.55 a second.

### High end

`bench.ends --end high --windows 32 --layout spread`, three rounds a side.

| Measure | 0.12.9 | 0.12.10 |
| --- | ---: | ---: |
| turns finished | 9703 / 9529 / 9421 | 9845 / 9398 / 9465 |
| scripts finished | 1211 / 1191 / 1180 | 1269 / 1177 / 1186 |
| windows CPU, % | 4.59 / 3.85 / 4.44 | 4.04 / 4.63 / 4.44 |
| windows PSS, MiB | 154.8 / 154.4 / 155.2 | 155.5 / 155.6 / 156 |
| daemon CPU, % | 151.46 / 149.11 / 150 | 148.61 / 150.94 / 150.42 |
| daemon PSS, MiB | 37.9 / 37.4 / 36.5 | 38.3 / 38 / 37 |
| key p50, ms | 1.38 / 0.76 / 1.12 | 0.96 / 1.42 / 1.03 |
| key p99, ms | 11.86 / 6.26 / 12.4 | 14.45 / 8.45 / 11.99 |
| window start p50, ms | 20.7 / 22.86 / 18.93 | 21.73 / 16.36 / 17.31 |
| window start p99, ms | 49.69 / 48.79 / 49.47 | 47.84 / 49.72 / 67.72 |

- Even. Turns finished are 9,529 and 9,465 at the median, scripts 1,191
  and 1,186, each side's rounds inside the other's range. Daemon CPU is
  150.0 and 150.4%, windows CPU 4.44% on both.
- Windows PSS over 32 windows is 154.8 and 155.6 MiB, daemon PSS 37.4 and
  38.0 MiB.
- Key p50 is 1.12 and 1.03 ms, p99 11.86 and 11.99 ms; window start p50
  20.7 and 17.3 ms, p99 49.5 and 49.7 ms.

An earlier run on main with #1683, #1687, #1688 and #1689 merged in
(six low and three high rounds) read the same: even at both ends.

### Lead switch with asks

`bench.lead_switch --sizes 50,5000 --rounds 2` (#1686: p1.lead holds
1,705 settled and 130 open asks; `busy_` laps run with three other
windows on `/sky`), v0.12.9 against main at 671b074 (the release commit
less #1687, which changes only the pacer). Median ms from Enter to the
lead's newest reply, and daemon CPU per switch:

| Agents | Step | 0.12.9 | 0.12.10 | daemon CPU, ms |
| --- | --- | ---: | ---: | --- |
| 50 | asks lead, new / again | 412 / 462 | 74 / 68 | 1,210 / 1,220 → 100 / 90 |
| 50 | asks lead busy, new / again | 488 / 409 | 86 / 64 | 1,120 / 825 → 90 / 70 |
| 5,000 | asks lead, new / again | 528 / 360 | 123 / 71 | 1,655 / 1,120 → 300 / 130 |
| 5,000 | asks lead busy, new / again | 499 / 421 | 85 / 78 | 1,380 / 870 → 170 / 65 |
| 50 | other leads | 64-84 | 48-63 | 40-450 → 20-60 |
| 5,000 | other leads | 61-87 | 57-72 | 50-560 → 30-150 |

- Switching to the lead with many asks is five to six times faster, and
  the daemon spends a tenth of the CPU on it. Every other lead is even or
  faster.

### Store test

`tests/test_release_stores.py` with the 0.12.10 fixture
(`tests/fixtures/store-v0.12.10.sql`, made from the published daemon) and
0.12.9's: each opens on main, runs, goes down with `store_down.py` and
opens on its release. It passes. 0.12.8's fixture goes, keeping the last
two releases'.

## Compressed request bodies to OpenAI and Anthropic, 2026-12-10

What it optimizes: the time a long request takes to reach OpenAI's or
Anthropic's endpoint, and the bytes sent. Guardrails: no work on the
runtime's thread, nothing changes on any other endpoint (every Bedrock
route, OpenRouter, custom URLs and the mock providers send byte for byte
what they sent before).

A request body of 2 KiB or more is compressed whole on the blocking pool,
zstd at level 3 for `api.openai.com` (OpenAI keys and Sign in with
ChatGPT), as OpenAI documents and as Codex sends it (zstd level 3 on the
whole body, codex-rs/http-client/src/request.rs, ce060afc64), and gzip at
level 3 for
`api.anthropic.com`, the one encoding it takes. The cost is CPU before the
first byte goes out; the gain is the upload saved.

Measured on this container (4 cores) with the same crates and levels, on
Responses request bodies built from this repository's sources, docs and
tool outputs (20 runs each, release build). The last row holds one
200 KB picture of random bytes, the worst case for a picture.

| Body | zstd size | zstd time | gzip size | gzip time |
| --- | --- | ---: | --- | ---: |
| 268 KB | 81 KB (3.3x) | 1.3 ms | 80 KB (3.3x) | 4.3 ms |
| 1,045 KB | 311 KB (3.4x) | 5.7 ms | 317 KB (3.3x) | 17.6 ms |
| 4,107 KB | 1,181 KB (3.5x) | 27.2 ms | 1,213 KB (3.4x) | 69.1 ms |
| 1,068 KB with a picture | 438 KB (2.4x) | 4.5 ms | 445 KB (2.4x) | 22.0 ms |

A 1 MB body saves about 0.73 MB of upload. At a 20 Mbit/s uplink that is
about 0.29 s against 6 ms (zstd) or 18 ms (gzip) of compressing. The
compressing costs more than it saves only past an uplink of about
1 Gbit/s for zstd and about 330 Mbit/s for gzip. At 30 agents each
sending a 1 MB Anthropic call every 10 s, the compressing takes about 5%
of one core.

### The daemon with compression on

The Perf workflow's screens run against mock providers on loopback, which
take bodies as they are, so they cannot see this path. This screen can:
32 agents, each with one turn of about 900 KB of this repository's text,
then five rounds of one short turn each, all 32 at once, so every call
carries that history. The endpoint is a synthetic Responses server on
loopback reached as `api.openai.com` (an /etc/hosts line), so this
change's build sends it zstd, and main's build sends it plain JSON. The
server decodes every body to check it is whole. Medians of each run's
five rounds, two alternating runs a side, release builds, main cda5b68
against this change. The script is
agent-notes/gemini-nbr/request_compression.py in the project files.

| Link | Side | Bytes sent a round | Turn p50 / p95, ms | Daemon CPU a round, s | Daemon peak RSS, MB |
| --- | --- | ---: | --- | ---: | ---: |
| loopback | main | 29.0 MB | 56 / 65 | 0.10 to 0.11 | 36 to 38 |
| | this change | 8.3 MB | 69 / 85 to 93 | 0.31 to 0.33 | 61 to 64 |
| 100 Mbit/s, shared | main | 29.0 MB | 2,422 to 2,458 / 2,455 to 2,491 | 0.12 to 0.15 | 37 to 39 |
| | this change | 8.3 MB | 582 to 612 / 674 to 752 | 0.32 to 0.35 | 73 to 77 |

On loopback, where sending costs nothing, the change only costs: about
7 ms of CPU per MB sent (the 0.2 s a round is the 29 MB), 13 ms on the
median turn, and about 25 MB more peak memory while 32 calls of 0.9 MB
compress at once, about 0.8 MB a call in flight. The same build with the
endpoint reached as 127.0.0.1 (nothing compressed) measured as main did
(p50 56 ms, 0.10 s CPU, 39 to 41 MB), so the path costs nothing when it
does not compress. Over one 100 Mbit/s uplink shared by every call (the
server reads each 64 KB in turn at that rate) the round takes 0.8 s
instead of 2.5 s, and each turn about a quarter of the time.

Bounding the compressions at once to the machine's cores, and telling
zstd the body's size with the buffer trimmed after, each left peak memory
where it was (64 to 72 MB and 67 to 69 MB), so neither is in.

The Perf workflow's matched screen on this pull request (base cda5b68
against 779c074, alternating rounds) counted the same store work per turn.
Admission, completion and lifecycle came out within 2% (lifecycle CPU
0.375 s both, p95 turn 574 / 575 ms). Footprint: idle RSS 19.2 / 19.7 MiB,
RSS after a turn each 55.4 / 58.4 MiB (+5.5%, no warning). The one warning
was Sonny's lookout CPU per 1k deltas at 10x10, 3.75 / 5.0 ms, which this
change does not touch: the step is one tick of that counter, and 10x100
and 100x10 measured even.

## Named provider accounts and bot identity checks, 2026-12-10

Compared `cda5b6862` with the working-tree daemon after the provider account
and bot ID fixes. Both release builds ran on the same 10-core macOS arm64
machine on external power, after the builds and integration tests finished.
The head binary predates the later CLI-only stdin change. Both binaries used
the same synthetic provider and benchmark code.

The four daemon workloads from the Perf workflow ran base then head in each
of two rounds. The table gives medians over measured runs, excluding one
warmup per workload, build and round.

| Workload | Runs per build | Measure | Base | Head |
| --- | ---: | --- | ---: | ---: |
| Admission, 32 bots | 10 | Burst submit p99, ms | 2.599 | 2.614 |
| Completion, 32 bots | 10 | Provider release to terminal event p99, ms | 5.375 | 5.541 |
| Footprint, 1,000 bots | 4 | Idle KiB per bot | 2.784 | 2.784 |
| Footprint, 1,000 bots | 4 | Daemon CPU per turn, ms | 0.482 | 0.476 |
| Lifecycle, 32 socket bots, echo | 2 | Turn p95, ms | 604.178 | 600.041 |
| Lifecycle, 32 socket bots, echo | 2 | Peak daemon RSS, MiB | 30.219 | 30.273 |

`bench.perf_gate.compare` reported identical store operation counts and no
timing or memory warnings. Every admission run counted 96 store jobs for
32 lone submissions, 32 for 32 burst creates and 96 for 32 burst submissions.
Every lifecycle run completed all 96 turns. The two timing samples per build
for lifecycle limit precision. Process disk-write counts were unavailable
on this host.

Capture under `.local/audit-perf-20261210/`. Binary SHA-256 values were
`c1f06a5d6d776bc072ee478b7cc2f6cc5b813306b139f33ef6b65f883c329a3e` (base)
and `61ecf2c0755bce81be4da281a8d526b09fa0909be264d90988815aad4696b995` (head).

## Each agent's context kept on its record (schema 127, protocol 125), 2026-12-10

Each conversation round now also writes how full the bot's context is to its
row, in the transaction that already writes the round's `usage` event and
updates the bot's totals: one more `UPDATE bots` per round, no new read.

The Perf workflow's matched screen on #1712 (base `b637d63` against
`71b06de`, alternating rounds on one runner) counted the same store work per
turn. Admission, completion and lifecycle came out within 3.5% (lifecycle CPU
0.385 / 0.390 s, p95 turn 577.0 / 576.6 ms, peak RSS 29.7 / 29.6 MiB;
completion p99 7.19 / 7.44 ms). Footprint: idle RSS 19.5 / 19.4 MiB, CPU per
turn 0.729 / 0.751 ms, written to disk per turn 68.5 / 70.8 KiB (+3.5%, the
two columns' write), RSS after a turn each 57.5 / 60.8 MiB (+5.8%, no
warning). The one warning-sized step was Sonny's lookout CPU per 1k deltas at
10x1, 18.75 / 25.0 ms, which this change does not touch; 10x10, 10x100 and
100x10 measured even.

What it buys, from `bench/lead_switch.py --long 240 --cold` (two leads busy
for four minutes beside four busy tasks, the store dropped from the page
cache before each switch; 0.12.10 `cda5b68` against this branch): the last
fifth of the session's switches left Projects in 78.1 / 36.7 ms at 50 agents
and 94.5 / 41.0 ms at 5,000 (first switches 40.9 / 39.1 and 51.0 / 45.8 ms).
0.12.10 replayed the lead's newest two turns before its first frame, which
grew with the work. The standard switch steps measured even.

Bringing a store to 127 fills each bot's from its newest round still kept:
29 ms for the 5,000-agent seed (5,020 bots), by `turns(bot,id)` and
`events(turn,kind,id)`, newest turn first.

## Turn context/window reads off the writer and single-job ready starts, 2026-12-11

Moved `running_context` and steady-state `window` reads from the storage writer
onto the WAL reader pool, with running-turn tool-set pins mirrored into
`Shared` on commit before `sets_changed` and after-turn summary installs
awaited before releasing `ahead` so readers always see committed views.
`start_locked` initializes `context_start` on a bot's first prompt so turn 1's
`window_read` needs no writer update when it fits; sliding windows defer a
guarded `set_context_start` to the writer, and `window_read` projects `effort`
directly in the recursive CTE instead of querying per prompt. Ready-turn
dispatch (`start_next_ready`) finds and starts the oldest due ready message in
one writer job, deferring to `take_configure` + `start` only when the bot has a
pending `configure`. `stats` moves `store.stats()` file-size metadata calls
into the existing `spawn_blocking` bundle off the runtime thread. No schema or
protocol version change.

Measured 2026-12-11 UTC on a 2-vCPU Linux x86_64 VM, `rustc 1.100.0`,
Python 3.12.16 and psutil 7.2.2, comparing `origin/main` (`afa3d98`, base)
against this branch (head). The four daemon workloads from `.github/workflows/perf.yml`
(`bench.admission_burst --repeat 5`, `bench.completion_burst --repeat 5`,
`bench.footprint --repeat 2`, and `bench.lifecycle --transport socket --agents 32 --mode echo --tools echo,shell,read,write,edit --repeat 1`)
ran base then head in each of two alternating rounds. Values are medians over
measured runs (10 per side for admission and completion, 4 for footprint, 2 for
lifecycle), excluding warmups.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | burst_submit jobs (count) | 96 | 32 | -66.7% |
| admission | lone_submit jobs (count) | 96 | 32 | -66.7% |
| admission | lone submit CPU, ms | 57.725 | 57.513 | -0.4% |
| admission | burst submit p99, ms | 19.769 | 16.449 | -16.8% |
| completion | release to terminal p99, ms | 32.724 | 34.414 | +5.2% |
| footprint | idle RSS, MiB | 19.088 | 18.016 | -5.6% |
| footprint | per idle bot, KiB | 1.772 | 2.28 | +28.7% |
| footprint | RSS after a turn each, MiB | 31.275 | 31.406 | +0.4% |
| footprint | CPU per turn, ms | 1.345 | 1.176 | -12.6% |
| footprint | written to disk per turn, KiB | 42.814 | 31.508 | -26.4% |
| lifecycle | CPU, s | 0.97 | 0.965 | -0.5% |
| lifecycle | p95 turn, ms | 653.933 | 645.915 | -1.2% |
| lifecycle | peak RSS, MiB | 28.256 | 28.049 | -0.7% |

`bench.perf_gate.compare` across all four daemon benches reported zero failures
and zero warnings. In `admission`, writer group jobs dropped from 96 to 32 for
32 lone submits (commits 52–82 -> 32) and from 96 to 32 for 32 burst submits
(commits 4–23 -> 1–2). In `footprint`, `CPU per turn` dropped across
non-overlapping ranges (1.316–1.374 ms -> 1.154–1.234 ms), `written to disk per
turn` dropped across non-overlapping ranges (42.476–43.480 KiB ->
30.696–32.576 KiB), and WAL commits per turn dropped from 0.170–0.174 to
0.119–0.144; `bots_rss` after creating 1,000 idle bots was lower on head
(18.86–20.50 MiB vs 20.74–20.98 MiB on base), with `per idle bot` variance
coming from lower initial `idle RSS` on head. Capture under `.local/perf-screen/`.
Release binary SHA-256 values: `ee7de2239e49799f89213211dc02a0c6cb4868391cfc4d86f4c621d4bfe9f0e5`
(base) and `aa825cd72f1f15746bb8fb3657fb40731ea9bac26bff1180a25d54865c82298b`
(head).

## Messages in line by pattern from their own indexes, 2026-12-11

`messages` with `waiting` and a GLOB pattern in `bot` (what Sonny's
Projects page, sky and `/status` read for every agent's messages in line)
filtered every message from `after` up by bot and status, by rowid: with
fewer than `limit` in line, a walk of the whole table. It now reads their
ids from the partial indexes of queued and ready messages
(`messages_queued`, `messages_ready_bot`), as the one-bot form already did,
and each message by its id. Same rows and the same paging; no schema or
protocol change. `bench/query_plans.py` plans the pattern form, and
`tests/test_query_plans.py` checks it reads those two indexes.

`bench/waiting_by_pattern.py`, release builds of main ea114fc and the
branch, in a 4-CPU cloud container, one seeded store a size, copied for
each side: AGENTS agents in projects of a hundred, each with one turn
done, the store grown to MESSAGES messages taken in long ago (about 300
bytes of words each), and 20 agents, the first of each project, holding a
turn running with two messages queued behind it. The read is Sonny's
(`limit` 256), for every project (`*`) and for one (`p1.*`), ten times
each. Cold drops the store file from the page cache before each read
(the daemon's own SQLite cache stays). Median ms, and daemon CPU ms a
read:

| Agents, messages, store | Read | main warm | main cold | branch warm | branch cold | CPU main / branch |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| 50, 100,000, 48 MB | `*` (40 rows) | 11.9 | 24.4 | 0.77 | 0.75 | 12 / 0 |
| | `p1.*` (40 rows) | 12.2 | 23.3 | 0.66 | 0.68 | 12 / 0 |
| 5,000, 1,000,000, 484 MB | `*` (40 rows) | 134.1 | 268.3 | 1.13 | 1.07 | 136 / 0 |
| | `p1.*` (2 rows) | 112.6 | 249.8 | 0.24 | 0.20 | 111 / 0 |
| 10,000, 2,000,000, 971 MB | `*` (40 rows) | 264.2 | 515.7 | 0.96 | 0.79 | 261 / 1 |
| | `p1.*` (2 rows) | 226.6 | 509.8 | 0.17 | 0.17 | 225 / 0 |

On main the read grows with every message the store ever took, whichever
agents the pattern names; on the branch with the messages in line. The
store in the Dec 10 report, about 50 GB, took 9 to 28 s a read on main.
The one-bot form's statement is unchanged.

The Perf workflow's matched screen on #1717 (base `ea114fc` against
`d07f35f`, alternating rounds on one runner) counted the same store work
per turn and warned on nothing. Admission, completion and lifecycle came
out within 4% (lifecycle CPU 0.380 / 0.395 s, p95 turn 578.3 / 577.5 ms;
completion p99 7.56 / 7.46 ms). Footprint: idle RSS 19.5 / 19.4 MiB, CPU
per turn 0.723 / 0.721 ms, written to disk per turn 62.6 / 62.6 KiB, RSS
after a turn each 51.4 / 54.9 MiB (+6.7%, no warning; no turn's path reads
this statement). Sonny, which this change does not touch, measured even but
for lookout CPU per 1k deltas at 10x10, 5.0 / 5.6 ms.

## Daemon SQLite store scale (5k–50k bots), 2026-12-11

Four store changes keep the schema, protocol and SQLite page cache budgets unchanged.

- `next_expiry` (`src/store/db.rs`): replaced the combined
  `MIN(CASE WHEN expires_at>?1 ...)` / `COALESCE(MAX(expires_at<=?1),0)`
  full scan of `bots_expiring` with two O(log N) scalar index probes
  (`ORDER BY expires_at LIMIT 1` and `EXISTS(...)`) in one cached
  statement (`prepare_cached`).
- `relations_matching` (`src/store/db/relations.rs`): when the GLOB
  pattern has a literal prefix (`glob_prefix`), bound `bots(name)` with
  `b.name >= ?2 AND b.name < ?2 || CAST(x'ff' AS TEXT)` and probe
  `forks(bot_id)` by primary key instead of scanning all forks; prefixless
  patterns (`*`, `*.fork`) keep scanning `forks` directly so empty-fork
  stores do not scan all bots.
- `Database::page` (`src/store/db.rs`): deduplicate `tool_list` SQLite
  lookups by digest in a page-local map for both `records=false` and
  `records=true` so listing bots sharing `tool_choice` and declared tool
  lists reads each unique list once per page instead of once per row.
- `Identities` (`src/store/db.rs`): replaced the 8,192-entry full-table
  `.clear()` cliff with an O(1) array-backed doubly-linked LRU capped at
  8,192 entries so hot bot identities stay cached past 8,192 active bots.

### Earlier measurements with a larger cache

The following two screens measured the initial change (`f281fbbe`),
including the larger SQLite cache. The final cache decision and its
measurements follow the tables.

#### 10,000-bot scale screen (`origin/main` `7e156fb` vs `f281fbbe`)

One seeded 11.1 MiB store copied identically for each side (2-CPU Linux
container, release builds): 100 projects (`p001`–`p100`) × 100 bots
(10,000 bots total, 9,900 expiring forks), sharing one `core` tool set
and two 20-tool declared lists (`alpha`, `beta`), plus one `note` relation
on each project's source. Cold drops the store file from the OS page cache
via `posix_fadvise(POSIX_FADV_DONTNEED)`.

| Workload (10,000 bots, 9,900 expiring forks) | `7e156fb` (base) | Initial PR | Speedup |
| --- | ---: | ---: | ---: |
| `bots` full listing (`records=false`), warm client p50 | 1,222.17 ms | 251.67 ms | 4.9× |
| `bots` full listing (`records=false`), warm store `list` | 1,034.2 ms | 113.8 ms | 9.1× |
| `bots` full listing (`records=false`), cold store `list` | 1,034 ms | 125 ms | 8.3× |
| `relations` (`bot="p001.*"`, 100 rows), warm p50 | 7.90 ms | 1.78 ms | 4.4× |
| `relations` (`bot="p001.*"`, 100 rows), cold p50 | 318.46 ms | 1.85 ms | 172× |
| `relations` (`bot="*"`, wildcard), warm p50 | 98.21 ms | 85.04 ms | 1.15× |
| `next_expiry` (5 expiry sweeps, store `ran_ms`) | 9.6 ms/sweep (48 ms total) | <0.2 ms/sweep (0 ms total) | >48× |
| `next_expiry` (cold startup, store `ran_ms`) | 5 ms | <1 ms (0 ms) | >5× |

#### Matched `bench.perf_gate` screen (`origin/main` `7e156fb` vs `f281fbbe`)

Two alternating rounds on the same 2-CPU Linux container (`admission_burst`
× 5, `completion_burst` × 5, `footprint` × 2, `lifecycle` 32-bot socket
echo × 1). Same store operation counts per turn; **0 failures, 0 warnings**.

| Bench | Measure | Base (`7e156fb`) | Initial PR | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 69.555 | 76.163 | +9.5% |
| admission | burst submit p99, ms | 27.883 | 24.393 | -12.5% |
| completion | release to terminal p99, ms | 49.128 | 42.023 | -14.5% |
| footprint | idle RSS, MiB | 18.645 | 18.383 | -1.4% |
| footprint | per idle bot, KiB | 2.044 | 1.926 | -5.8% |
| footprint | RSS after a turn each, MiB | 30.445 | 30.678 | +0.8% |
| footprint | CPU per turn, ms | 1.500 | 1.448 | -3.4% |
| footprint | written to disk per turn, KiB | 43.192 | 41.772 | -3.3% |
| lifecycle | CPU, s | 1.125 | 1.020 | -9.3% |
| lifecycle | p95 turn, ms | 742.981 | 722.558 | -2.7% |
| lifecycle | peak RSS, MiB | 28.373 | 27.656 | -2.5% |

### Cache budget decision, 2026-12-11 (New York)

Keep the writer at 2 MiB and let the readers divide a single 2 MiB
budget. With eight readers, a 1 MiB minimum per reader made the pool
alone four times that size. The faster listing survived removing the
minimum and restoring both budgets.

Release builds on one Linux x86_64 machine, four CPUs, Rust 1.100.0.
The first comparison lists the same 10,000 bots by name through the
stdio client in pages of 256. All share one tool set and alternate
between two lists of 20 declared tools. Each build ran twice on fresh
copies of one store, discarding the first listing of four each time.
The table reports the median of the six warm client times. Bot names,
set membership and declared tool digests matched. These bots have no
forks, unlike the earlier screen above.

| Build | Warm listing (ms) | Peak RSS under load (MiB) |
| --- | ---: | ---: |
| Main `dd8555c9` | 217.62 | 50.88–51.41 |
| Initial PR `5be71f2a`, 4 MiB each for writer and pool with 1 MiB minimum per reader | 100.44 | 59.16–60.40 |
| 4 MiB shared pool, 2 MiB writer, no minimum | 103.36 | 54.41–55.01 |
| Selected `c42181b8`, original budgets | 91.35 | 51.47–51.82 |

Peak RSS comes from a separate workload. Each build ran twice with
`bench.store_load --point team --bots 10000 --live 32 --turns 4 --prompt-bytes 4096 --idle-s 3 --readers 8`.
The initial PR ran against main first, followed by alternating main,
2 MiB and 4 MiB pool runs. The selected build's four burst p95 turn
times ranged from 114 to 202 ms against 122 to 192 ms on main.
The median of those p95s rose from 131 to 157 ms. The runs overlap
and do not establish a latency improvement.

Two alternating rounds of the four daemon benchmarks used the Perf
workflow's repeat counts and 32-bot socket echo lifecycle. Release
binary SHA-256 prefixes were `3df62996ff52` (main) and `ac7f38ba09f7`
(selected). The earlier PR and the 4 MiB pool trial used
`2ece5dea5ca5` and `deb65fbf1f98` respectively.

The host exposes no power supply information, so the lifecycle runs
record external power as unknown. The store operation counts matched.

| Benchmark | Measure | Main | Selected | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.315 | 35.885 | +4.6% |
| admission | burst submit p99, ms | 3.951 | 4.076 | +3.2% |
| completion | release to terminal p99, ms | 10.236 | 9.793 | -4.3% |
| footprint | idle RSS, MiB | 17.094 | 18.334 | +7.3% |
| footprint | per idle bot, KiB | 2.158 | 2.288 | +6.0% |
| footprint | RSS after a turn each, MiB | 34.314 | 35.918 | +4.7% |
| footprint | CPU per turn, ms | 0.625 | 0.66 | +5.5% |
| footprint | written to disk per turn, KiB | 45.592 | 46.036 | +1.0% |
| lifecycle | CPU, s | 0.425 | 0.465 | +9.4% |
| lifecycle | p95 turn, ms | 579.703 | 582.789 | +0.5% |
| lifecycle | peak RSS, MiB | 27.629 | 29.092 | +5.3% |

## Release 0.12.11 against 0.12.10

0.12.11 is a patch release. It holds every pull request since 0.12.10
(#1695 to #1726). The protocol moves from 123 to 125 (#1705, #1712) and the
schema from 126 to 127 (#1712, each agent's context on its record).

This measures v0.12.10 (cda5b68) against the v0.12.11 commit (cefc538),
with the same setup as "Release 0.12.10 against 0.12.9" except the build:
each side built with one `cargo build --release -p agent-runtime -p
sonny` in its own worktree and target folder (the same command on both
sides); each side its own daemon and Sonny, with its own 10,000-agent
seed; base and head alternated, binaries copied fresh and the page cache
dropped before each run.

### Low end

`bench.ends --end low`, six rounds a side.

| Measure | 0.12.10 | 0.12.11 |
| --- | ---: | ---: |
| window start, s | 0.035 / 0.045 / 0.054 / 0.05 / 0.047 / 0.033 | 0.049 / 0.051 / 0.056 / 0.053 / 0.044 / 0.037 |
| key p99, ms | 2.3 / 2.44 / 1.63 / 2.17 / 2.27 / 1.83 | 3.35 / 2.2 / 3.52 / 1.74 / 2.44 / 2.2 |
| turn p50, ms | 48.17 / 47.95 / 47.92 / 47.97 / 47.97 / 48.02 | 47.83 / 48 / 47.99 / 47.98 / 47.93 / 47.82 |
| turn p99, ms | 54.44 / 50.63 / 52.72 / 50.76 / 55.58 / 56.11 | 51.06 / 51.35 / 58.58 / 54.37 / 50.88 / 53.96 |
| idle daemon PSS, MiB | 18.8 / 19.6 / 19.6 / 19.5 / 19.5 / 19.4 | 19.6 / 19.4 / 19.4 / 18.9 / 19.4 / 19.6 |
| idle window PSS, MiB | 16.7 / 17.3 / 16.7 / 16.8 / 16.9 / 16.4 | 16.8 / 16.5 / 16.8 / 16.7 / 16.9 / 16.9 |
| idle window wakeups, /s | 4.6 / 4.5 / 4.6 / 4.6 / 4.6 / 4.5 | 4.6 / 4.6 / 4.6 / 4.5 / 4.6 / 4.5 |

- Even. Window start is 46 and 50 ms at the median (33 to 54 and 37 to
  56 ms over the rounds), key p99 2.22 and
  2.32 ms. Turn p50 is 47.97 and 47.95 ms, turn p99 53.6 and 52.7 ms.
- Idle daemon PSS is 19.5 and 19.4 MiB, idle window PSS 16.75 and 16.8
  MiB, wakeups 4.6 a second on both.

### High end

`bench.ends --end high --windows 32 --layout spread`, three rounds a side.

| Measure | 0.12.10 | 0.12.11 |
| --- | ---: | ---: |
| turns finished | 8018 / 8330 / 8227 | 8233 / 8219 / 8322 |
| scripts finished | 977 / 993 / 990 | 967 / 976 / 1013 |
| windows CPU, % | 5.44 / 5.22 / 5.48 | 5.54 / 5.28 / 5.23 |
| windows PSS, MiB | 155.8 / 156 / 156.1 | 156.5 / 156.7 / 156.3 |
| daemon CPU, % | 143.36 / 148.56 / 146.63 | 149.05 / 146.61 / 148.47 |
| daemon PSS, MiB | 39.5 / 39.8 / 39.1 | 39.8 / 39.6 / 39.3 |
| key p50, ms | 1.92 / 1.85 / 1.75 | 2.31 / 1.83 / 1.81 |
| key p99, ms | 14.81 / 13.84 / 19.34 | 13.88 / 13.62 / 13.88 |
| window start p50, ms | 15.33 / 17.55 / 14.08 | 14.71 / 14.63 / 16.13 |
| window start p99, ms | 47.27 / 48.37 / 65.42 | 52.75 / 53.25 / 47.82 |

- Even. Turns finished are 8,227 and 8,233 at the median, scripts 990 and
  976, each side's rounds inside the other's range. Daemon CPU is 146.6
  and 148.5% (0.12.10's rounds 143.4 to 148.6), windows CPU 5.44 and 5.28%.
- Windows PSS over 32 windows is 156.0 and 156.5 MiB, daemon PSS 39.5 and
  39.6 MiB.
- Key p50 is 1.85 and 1.83 ms, p99 14.8 and 13.9 ms; window start p50
  15.3 and 14.7 ms, p99 48.4 and 52.8 ms.

This container ran both sides slower than the one that measured 0.12.10
(turn p50 near 48 ms, not 44), so compare the two columns here, not with
the section above.

## Responses max and explicit effort refusals (2026-12-12)

Matched `8b9e1943` and `b3d26f3a` (release SHA-256 prefixes
`09c4581105ef` and `b2c9f66ff7af`, respectively; Rust 1.100.0, arm64 macOS).
Two alternating base/head rounds on a local synthetic provider. Medians
exclude warmups (10 admission, 10 completion, 4 footprint, 2 lifecycle runs
per side). Same limits and counters on both sides. Lifecycle: 32 bots over
a socket, echo only, 96 turns per run. The sandbox denies system process
enumeration: sampled the fixture and daemon root PIDs only; the workload
runs no child tools. Disk-write bytes were unavailable.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 27.983 | 26.092 | -6.8% |
| admission | burst submit p99, ms | 2.457 | 2.584 | +5.2% |
| completion | release to terminal p99, ms | 4.798 | 4.818 | +0.4% |
| footprint | idle RSS, MiB | 14.602 | 14.609 | +0.1% |
| footprint | per idle bot, KiB | 2.84 | 2.744 | -3.4% |
| footprint | RSS after a turn each, MiB | 46.391 | 48.734 | +5.1% |
| footprint | CPU per turn, ms | 0.474 | 0.459 | -3.1% |
| lifecycle | CPU, s | 0.401 | 0.335 | -16.4% |
| lifecycle | p95 turn, ms | 605.127 | 599.041 | -1.0% |
| lifecycle | peak RSS, MiB | 34.398 | 34.453 | +0.2% |

No extra store jobs: the family list is static; provider refusal
classification runs only on errors. The screen exercises the ordinary
path, not remote inference. Peak counted store operations did not grow.
No Perf gate failures or warnings.

## GPT-6.3 Astra model options (2026-12-12)

Matched daemon screen of `8c6f029e` against its model-specific effort and
tier changes (release binaries SHA-256 prefixes `b72bcfcbff41` and
`98741efd2c5d`, Rust 1.100.0, arm64 macOS). Two alternating base/head
rounds of the Perf workflow's daemon workloads. Medians below exclude
warmups (10 admission, 10 completion, 4 footprint, 2 lifecycle runs per
side). The synthetic provider exercises the ordinary path, not Astra's
inference time. Lifecycle: 32-bot socket echo, all 96 turns per run;
process enumeration was unavailable in the sandbox, so both observers
sampled only the fixture and daemon root PIDs, with the same counters and
limits. This workload calls no child tools. No lifecycle quality warnings.
Disk-write bytes were unavailable.

| Bench | Measure | Base | Head | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 24.219 | 25.077 | +3.5% |
| admission | burst submit p99, ms | 2.12 | 2.279 | +7.5% |
| completion | release to terminal p99, ms | 4.502 | 3.57 | -20.7% |
| footprint | idle RSS, MiB | 14.641 | 14.656 | +0.1% |
| footprint | per idle bot, KiB | 2.624 | 2.76 | +5.2% |
| footprint | RSS after a turn each, MiB | 46.781 | 49.867 | +6.6% |
| footprint | CPU per turn, ms | 0.472 | 0.466 | -1.1% |
| lifecycle | CPU, s | 0.369 | 0.368 | -0.2% |
| lifecycle | p95 turn, ms | 603.733 | 601.741 | -0.3% |
| lifecycle | peak RSS, MiB | 34.305 | 33.594 | -2.1% |

No store jobs added: the existing admission/start validations use the
loaded bot and the provider's precomputed endpoint options; listing work
stays off the turn path. Peak counted store operations were identical
(`bench.perf_gate`, no failures or warnings). The completion p99 ranges
overlap (3.06–6.49 vs 3.01–5.20 ms); no speedup inferred.

## Replay and deletion ordering (2026-12-11)

Compared release builds of `365c37f0b` and the changes in `5ff72913`
before merging `dd8555c9` on the same Linux x86_64 cloud machine
(four CPUs, Rust 1.100.0, Python 3.12.14, psutil 7.2.2). The lifecycle
runner recorded battery status as unknown because the host exposes no
power supply directory. The release binary SHA-256 prefixes were
`8cb6db41aced` and `9f0d59186fc4`, respectively.

Two alternating rounds of the Perf workflow's four daemon benchmarks
used a synthetic provider. Medians exclude warmups. Each build ran ten
32-bot admission and completion bursts apiece, four 1,000-bot footprint
runs and two 32-bot socket echo lifecycle runs. The lifecycle runs used
`echo,shell,read,write,edit` and checked replay. These workloads measure
general daemon costs. The regression tests separately check lock
availability during the final SQLite read and delivery order on name reuse.

| Benchmark | Measure | Base | Updated | Change |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 33.999 | 38.654 | +13.7% |
| admission | burst submit p99, ms | 3.825 | 3.944 | +3.1% |
| completion | release to terminal p99, ms | 8.796 | 9.21 | +4.7% |
| footprint | idle RSS, MiB | 16.92 | 17.016 | +0.6% |
| footprint | per idle bot, KiB | 1.998 | 1.958 | -2.0% |
| footprint | RSS after a turn each, MiB | 32.121 | 33.744 | +5.1% |
| footprint | CPU per turn, ms | 0.715 | 0.711 | -0.5% |
| footprint | written to disk per turn, KiB | 48.316 | 46.176 | -4.4% |
| lifecycle | CPU, s | 0.495 | 0.435 | -12.1% |
| lifecycle | p95 turn, ms | 589.788 | 578.997 | -1.8% |
| lifecycle | peak RSS, MiB | 26.975 | 26.301 | -2.5% |

Counted store operations were unchanged. The final replay check still
uses one writer job. Deletion queues its notice in the last deletion
job. Only the pretty CLI requests saved items during replay.
The largest median increase was lone submit CPU (+13.7%). Runs ranged
from 27.3 to 58.7 ms on the base and 34.1 to 47.8 ms on the updated build.
The gate reported no failures or warnings.

## Move event payloads into live events and replay pages

December 11, 2026 (New York). Compared main `8c6f029e` with the change
in `src/store/db.rs`. Both were built with Rust 1.100.0,
`cargo build --release --locked --bin agent`, on Linux x86_64 with a
four-CPU quota. Binary SHA-256 prefixes were `290304f21df5` and
`565cffffd8d4`.

The store used to build a second JSON tree for the data in each event,
then another for every event on the page. It now moves both into place.
Publication and replay borrow the row's text while decoding it on the
storage thread. The number of readers, page sizes, SQLite cache budgets,
output limits and handoff to live events are unchanged.

### Socket replay

Two fresh daemon starts per build, in base, change, change, base order.
Each used eight readers and a fresh copy of the same 10,000-bot synthetic
store from the short-burst workload below. On each start a local socket
client followed all bots from cursor zero seven times, then did the same
with the kinds Sky requests (`accepted`, `steered`, `turn_finished`).
Each follow used a fresh connection. The timer ran from sending the
request through receiving `follow_live`. Event counts matched SQLite
and the SHA-256 of the event lines matched across every run of each
filter. These times cover the daemon and socket client, excluding UI
rendering.

| History | Events | Median warm time, ms (base / change) | Daemon CPU per warm replay, ms (base / change) |
| --- | ---: | ---: | ---: |
| All | 51,024 | 245.1 / 164.0 | 260.8 / 168.3 |
| Sky kinds | 20,512 | 98.7 / 76.0 | 115.0 / 107.5 |

Each median covers 12 follows after excluding the first per filter per
start. CPU is total process CPU over the same 12 follows divided by 12.

### Concurrent reads and turns

Two runs per build per reader count in the same order, using
`bench.store_load --point team --bots 10000 --live 32 --turns 4 --prompt-bytes 4096 --idle-s 3`
with `--readers 4` (this host's default) or `--readers 8`. Each run used
a fresh store. Eight short-read clients and two search clients ran
alongside both bursts. Peak RSS sampled every 50 ms covers the whole
daemon. The table gives medians across runs, across four burst p95s
for turns, short reads and searches, and across six full replays.

| Measure | 4 readers, base / change | 8 readers, base / change |
| --- | ---: | ---: |
| Peak RSS, MiB | 41.92 / 39.17 | 52.20 / 47.38 |
| Daemon CPU, s | 16.12 / 16.26 | 16.49 / 16.80 |
| Sky open, ms | 201.40 / 211.35 | 192.55 / 181.35 |
| Second Sky during turns, ms | 327.80 / 334.55 | 350.00 / 342.55 |
| Full replay beside short reads, ms | 447.90 / 479.80 | 494.20 / 467.50 |
| Total time in events_after jobs, ms | 733 / 433 | 839 / 426.5 |
| Short read p95 beside replay, ms | 4.99 / 4.25 | 6.67 / 4.67 |
| Turn p95, ms | 136.57 / 143.26 | 161.34 / 201.95 |
| Short read p95 in bursts, ms | 4.50 / 4.05 | 4.36 / 3.40 |
| Search p95 in bursts, ms | 5.61 / 4.88 | 5.61 / 4.14 |

The store spent less time reading pages, but client time also includes
Python decoding, concurrent reads and scheduling. At four readers a full
replay took 7% longer here. At eight readers the four burst p95s ranged
from 130 to 218 ms on the base and 157 to 502 ms on the change.

### Repeated bursts on the same history

To check the turn timings, each run started a fresh daemon on its own
copy of the first eight-reader baseline store after the load test.
32 pairs per reader count, reversing build order each pair. Each
opened one Sky, ran one `bench.store_load.burst` with 32 bots taking
four turns each (4,098-byte prompts), eight observers and two searchers,
and opened a second Sky halfway through. The timings are medians over
the 32 runs per build and reader count.

| Measure | 4 readers, base / change | 8 readers, base / change |
| --- | ---: | ---: |
| Turn p50, ms | 91.93 / 86.50 | 108.76 / 110.34 |
| Turn p95, ms | 141.16 / 130.89 | 194.27 / 190.31 |
| Short read p95, ms | 6.00 / 5.63 | 5.72 / 5.41 |
| Search p95, ms | 7.30 / 7.16 | 7.98 / 7.99 |
| Sky open, ms | 126.45 / 123.55 | 129.10 / 128.85 |
| Second Sky during turns, ms | 259.65 / 257.55 | 304.50 / 279.75 |
| Daemon CPU during burst and second open, s | 1.07 / 0.99 | 1.33 / 1.27 |

Turn p95 fell in 22 of 32 pairs at four readers and 17 of 32 at eight.
At eight readers the timings varied widely (111–484 ms on the base,
114–496 ms on the change). The evidence is strongest for faster
standalone replay and lower peak memory under load. It does not
establish a consistent turn latency change at eight readers.

### Daemon performance screen

Two rounds, reversing build order in the second. Per build per round,
five measured admission and completion bursts each, two footprint runs
and one 32-bot socket echo lifecycle. The host exposed no battery sensor,
so the lifecycle runner recorded external power as unknown on both sides.

| Bench | Measure | Base | Change | Difference |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 40.585 | 37.21 | -8.3% |
| admission | burst submit p99, ms | 3.826 | 4.217 | +10.2% |
| completion | release to terminal p99, ms | 8.764 | 8.585 | -2.0% |
| footprint | idle RSS, MiB | 18.105 | 18.393 | +1.6% |
| footprint | per idle bot, KiB | 2.29 | 2.15 | -6.1% |
| footprint | RSS after a turn each, MiB | 36.703 | 37.965 | +3.4% |
| footprint | CPU per turn, ms | 0.746 | 0.715 | -4.2% |
| footprint | written to disk per turn, KiB | 38.658 | 38.43 | -0.6% |
| lifecycle | CPU, s | 0.53 | 0.495 | -6.6% |
| lifecycle | p95 turn, ms | 581.356 | 586.092 | +0.8% |
| lifecycle | peak RSS, MiB | 28.74 | 29.098 | +1.2% |

Counted store work was unchanged. The daemon screen reported no failures
or warnings. Burst submission p99 rose 0.39 ms and RSS after one turn
per bot rose 1.26 MiB. The lower peak under concurrent replay does not
extend to every memory measurement.

## Steers queued behind a full daemon (2026-12-12 UTC)

With two active slots, Alice holds one while Bob parks on Alice's handle.
Carol takes the other slot. Send Bob one, two or three steers, then let
Carol finish. Bob takes all the steers and waits for Alice again. On
`8c6f029e`, before Alice finished, Bob resumed **0, 1 or 2 extra times**,
respectively, each time making an extra model call. With the fix there
were **0 extra resumptions** in each case. A separate regression test
checks that a fresh steer still ends the second wait.

Matched release builds (SHA-256 prefixes `b72bcfcbff41` and `697e17fb39f6`)
on macOS arm64, Rust 1.100.0, Python 3.15.3, psutil 7.2.2. Medians over
two alternating base/head rounds, excluding warmups: ten 32-bot admission
and completion bursts each, four 1,000-bot footprint runs and two 32-bot
socket echo lifecycle runs per build. The host denied PID enumeration,
so the lifecycle observer sampled only the known daemon and synthetic
provider PIDs, not descendants. Echo launches no tool subprocesses.
Both builds reached 32 concurrent requests, with all 96 turns and
follower/replay checks passing in every lifecycle run. Disk write
counters were unavailable.

| Benchmark | Measure | Base | Updated |
| --- | --- | ---: | ---: |
| admission | lone submit CPU, ms | 21.835 | 23.714 |
| admission | burst submit p99, ms | 2.056 | 2.068 |
| completion | release to terminal p99, ms | 4.294 | 4.215 |
| footprint | idle RSS, MiB | 14.633 | 14.695 |
| footprint | per idle bot, KiB | 2.712 | 2.792 |
| footprint | RSS after a turn each, MiB | 48.461 | 46.094 |
| footprint | CPU per turn, ms | 0.490 | 0.496 |
| lifecycle | daemon CPU, s | 0.413 | 0.419 |
| lifecycle | p95 turn, ms | 606.640 | 606.896 |
| lifecycle | peak daemon RSS, MiB | 34.367 | 34.133 |

These are general cost screens, not a measurement of steer latency.
The gate reported no failures or warnings and unchanged counted store
operations. A steer rechecks the queued messages inside the existing
resume job. Multiple steers in line for the same turn share a wake;
a stale handle wake is dropped before submitting a job.

## Agents' reads get their own seats (2026-12-12)

December 12, 2026 (New York). Compared main `d0d023f` with the change.
Both were built with Rust 1.100.0, `cargo build --release --bin agent`, on Linux x86_64
with a four-CPU quota, so four readers by default. Binary SHA-256
prefixes were `f4532aac4023` (base) and `12bc148c92c1` (change).

Every store read is now a person's or agents', as Kubernetes' API
Priority and Fairness keeps a priority level for each kind of work.
Agents' reads are a turn's own, a bot's own socket's, a session whose
`hello` says `"priority":"agents"` (Sonny's tool host) and the daemon's
chores. Agents' observation reads and replay pages keep the seats every
observation read had (all readers but one), and agents' reads together
keep every reader. A person's reads may take one seat and one reader
more, so they never wait for agents' reads to end. Nothing was taken from
agents, and no new number was chosen: the person's one is the same one
turns already keep.

The 60 s `history_search` entries in the heavy box's slow list name no
program. They are turns' own `history` tool reads, which go to the reader
pool without a lane seat. So the pool needed the levels too, not only the
lane.

### A window's read while agents search every history

`bench.fair_queuing --kinds long_search --flooders 4 --flooders-agents
--flood 10000 --probe history`, 210 bots each with 20 finished turns of
64 KiB prompts. Four sessions that say their reads are agents' each run
20 searches across every bot for words in none of them, one at a time.
A fifth session, the window, reads one bot's newest 64 history entries
every 5 ms. On main the flooders' `hello` is refused, and their reads
share the window's level, as every session's did. Runs in base, change,
change, base order.

| Run | Window read alone p50 / p95 / max, ms | Window read during searches p50 / p95 / max, ms | Window reads during searches | Searches, s |
| --- | ---: | ---: | ---: | ---: |
| base 1 | 0.6 / 0.9 / 2.5 | 0.8 / 136.8 / 152.6 | 88 | 3.72 |
| change 1 | 0.6 / 0.8 / 2.2 | 0.5 / 1.2 / 7.1 | 687 | 3.76 |
| change 2 | 0.7 / 0.9 / 2.8 | 0.5 / 0.9 / 7.2 | 703 | 3.85 |
| base 2 | 0.6 / 0.8 / 1.7 | 0.7 / 138.0 / 331.7 | 128 | 4.01 |

On main the window's read waited for a search to end, about one search's
length here, up to 60 s on the heavy box. On the change it did not wait.
The searches took as long as on main.

### Concurrent reads and turns

`bench.store_load --point team --bots 10000 --live 32 --turns 4
--prompt-bytes 4096 --idle-s 3 --readers 4`, one run per build in base,
change, change, base order. The short reads and searches come from
sessions that say nothing, so they are a person's here.

| Measure | Base 1 | Change 1 | Change 2 | Base 2 |
| --- | ---: | ---: | ---: | ---: |
| Peak RSS, MiB | 41.90 | 43.82 | 43.96 | 42.62 |
| Peak threads | 7 | 7 | 7 | 7 |
| Sky open, ms | 170.8 | 150.8 | 149.3 | 142.8 |
| Second Sky during turns, ms | 290.2 | 270.3 | 302.2 | 258.3 |
| Turn p95, first / second burst, ms | 144.2 / 95.0 | 125.7 / 120.3 | 150.0 / 113.1 | 107.3 / 125.8 |
| Short read p95, first / second burst, ms | 5.42 / 4.42 | 4.36 / 4.80 | 4.86 / 3.92 | 4.36 / 4.63 |
| Search p95, first / second burst, ms | 6.66 / 4.64 | 5.01 / 5.15 | 5.54 / 4.16 | 4.83 / 4.69 |
| Short read p95 beside a full replay, ms | 2.43 | 3.28 | 2.44 | 2.64 |

The ranges overlap. Peak RSS was about 1.5 MiB higher on the change,
inside what one run moves here but on both of its runs; a person's reads
may open one more reader while every other reader is busy.

### Daemon performance screen

`bench.perf_gate` over two rounds, the second in reverse order: five
admission and completion bursts, two footprint runs and one 32-bot
socket echo lifecycle per build per round.

| Bench | Measure | Base | Change | Difference |
| --- | --- | ---: | ---: | ---: |
| admission | lone submit CPU, ms | 34.008 | 32.793 | -3.6% |
| admission | burst submit p99, ms | 5.398 | 5.317 | -1.5% |
| completion | release to terminal p99, ms | 10.561 | 10.565 | +0.0% |
| footprint | idle RSS, MiB | 20.012 | 22.342 | +11.6% |
| footprint | per idle bot, KiB | 1.946 | 1.736 | -10.8% |
| footprint | RSS after a turn each, MiB | 41.027 | 42.461 | +3.5% |
| footprint | CPU per turn, ms | 0.841 | 0.818 | -2.8% |
| footprint | written to disk per turn, KiB | 45.646 | 40.408 | -11.5% |
| lifecycle | CPU, s | 0.545 | 0.53 | -2.8% |
| lifecycle | p95 turn, ms | 580.827 | 577.976 | -0.5% |
| lifecycle | peak RSS, MiB | 30.756 | 31.195 | +1.4% |

Counted store work was unchanged. Idle RSS is measured before any read.
The base's first round read 17.4 MiB on both runs and its second 22.6 and
23.4 MiB, against 22.3 to 23.2 MiB on all four of the change's. The base's
second round matches the change; its first, the screen's first runs,
reads low, as which binary file was written last has moved RSS here
before.
