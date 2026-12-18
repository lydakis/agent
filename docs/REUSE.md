# Build decision and component reuse

Decision update, 2026-09-07: George explicitly chose to build a minimal Rust
harness for the performance engineering challenge. This supersedes the earlier
requirement to prove adoption unsuitable before owning the loop. Pi and Codex
remain comparison baselines. Reuse standard transport, storage, and profilers;
own only the agent lifecycle and execution behavior being investigated.

## Baselines and implementation decision

| Candidate | Relevant evidence | What must be established before selecting |
| --- | --- | --- |
| FX native embedded core | [Pinned benchmark](FX_MEASUREMENTS.md): `libfx` 0.0.8, native addon plus Node, Gateway SSE. | Compare the same conversation workload; separately establish durability, historical forks, long histories, and total coding-tool costs before considering reuse. |
| Prime Agent / nano-rlm | [Source assessment](PRIME_INTELLECT.md): programmatic RLM context, headless operation, and explicit persistence differences. | Full process-tree costs and long-history behavior under matched contracts. Reuse design ideas; retain the selected Rust core. |
| Codex app-server | Shared services and threads in source; 0.153.1 completed the synthetic matrix through 32 simultaneous streams. Lower one-agent CPU than Pi in this setup. | History-fork granularity, unload/recovery, model coverage, and resource cost under equivalent durable/tool workloads. |
| Pi core and model packages | Published 0.85.1 completed the same matrix; lower sampled RSS and CPU at 8 and 32 streams. | Copying/allocation hotspots, backpressure, durable historical forks, and provider fidelity. |
| Pi Durable | [Lifecycle screen](LIFECYCLE_MEASUREMENTS.md#pi-durable-baseline), 2026-10-02: 1.0.0 completed Agent's durable workload (32 named conversations, tools, kill/reopen, duplicate submit, historical fork) at `synchronous=FULL`, set by the adapter. | Event-log replay (absent), per-commit event batching, the serial commit line under more conversations, crash during a turn, cancellation, long histories with compaction, and memory beyond 32 conversations, each under a matched contract. |
| Claude Code CLI | [Pinned adapter](BENCHMARKS.md#claude-code-adapter): 2.1.267 native CLI, one process per agent over stream-json, Anthropic Messages SSE; completed smoke and 32-agent 64 KiB screens on 2026-09-23 (sanity runs, not matrix results). | Per-process cost is the deployment unit; establish durable resume/fork, tools, and long-history costs, and whether any shared-process arrangement exists, before treating it as more than a measured baseline. |
| OpenCode server | Documented session and event APIs. | Ownership/isolation and resource costs for the required workload; investigate if the first two candidates leave a relevant gap. |
| New Rust core | Shared streaming core and durable Bob lifecycle implemented; see [prototype](RUST_PROTOTYPE.md) and [measurements](RUST_MEASUREMENTS.md). | Durable performance, coding tools, real providers, long-lived memory, and broader platform validation. |

Pi Durable equivalent-workload evidence, 2026-10-02: on Agent's durable
lifecycle workload at 32 conversations, both at `synchronous=FULL`, one Node
process with Pi Durable sampled 138–149 MiB RSS and 2.4–3.5 CPU seconds
without tool processes, against Agent's 21 MiB and 0.8–1.0 s, on one shared
Linux host ([results](LIFECYCLE_MEASUREMENTS.md#pi-durable-baseline)). This is
an exploratory observation: Pi Durable commits partial answers, serializes all
commits on one line, delivers events per commit, and has no event log to
replay, so the work differs. Remaining gaps before a matched comparison:
event-log replay or a stated equivalent, crash during a turn (Pi resends the
cut-off request; Agent marks the turn interrupted), cancellation, slow
consumers, long histories with compaction, and scaling past 32 conversations.
Reuse decision unchanged: Pi Durable is a measured baseline and a design
reference for checkpointed tasks and prefix-sharing forks, not a dependency.

See [runtime evidence and pinned revisions](RUNTIMES.md). Pi's human-facing
application does not disqualify its reusable core. No engine has been rejected
on measured performance yet. A managed service can also qualify if it provides
the same control, resumption/fork behavior, data handling, and acceptable total
cost; moving compute elsewhere must not be counted as eliminating its cost.

The [initial measurements](MEASUREMENTS.md) favored further Pi reuse investigation.
That recommendation is historical; the explicit project direction is now our own
loop, using Tokio scheduling, reqwest HTTP/TLS, and rusqlite/SQLite transactions.
The streaming comparison does not establish equivalent durable or tool behavior
across engines. No claim is made that existing products cannot satisfy the need.

The decision record must compare: required capabilities, equivalent-workload
results, supported auth and deployment, license/commercial terms, integration
effort, and ongoing upgrade/maintenance cost. Prefer an adapter or a small
upstream change before a long-lived fork. State unknowns and the experiment
that would resolve them. Do not declare that nothing suitable exists from this
bounded candidate review alone.

## Streaming inline Markdown in Sonny

Source review on 2026-12-18. [Pi checks the surrounding inline state](https://github.com/badlogic/pi-mono/blob/ae0b01d516105dd4b77c98b4c9f87251d24ddcae/packages/tui/src/components/markdown.ts#L258-L291)
before reusing tokens from an unchanged block and processes the last
block again. [Codex bounds the temporary preview](https://github.com/openai/codex/blob/0fc835be7b8dc3d381674ac11816ffc5c6010f17/codex-rs/tui/src/streaming/prose_preview.rs#L34-L114)
of an unfinished line and commits from the original source. Sonny
already hands off settled rows. An edit inside the unfinished line
can still change where a style starts and how earlier words wrap.

The [terminal fixture](BENCHMARKS.md#typing-while-inline-markdown-streams)
varies the size of that line independently of the conversation length.
Check the absolute savings on shorter paragraphs before adding another
cache. A long unbroken paragraph exaggerates the benefit of avoiding
repeated layout. The fixture makes no cross-client speed comparison.

## Measurement tools

2026-09-26 follow-up: the completion-burst probe reuses the existing synthetic
provider, JSONL client, and psutil. It isolates release-to-terminal latency
under the same full-flush durability contract. [The paired measurements](DAEMON_MEASUREMENTS.md#completion-scheduling-and-macos-flush-attribution)
support task-owned completion batching; ordinary-stream latency and long-run
capacity remain separate questions. No runtime dependency or custom profiler
was added.

The [storage experiments](STORAGE_GROWTH.md) reuse SQLite's `dbstat` for page
attribution. miniz_oxide 0.8.9 stays in the isolated benchmark; its partial-read
cost ruled out blanket compression. The runtime reuses lz4_flex 0.14.0 for
large artifacts only, with bounded independent blocks in one BLOB. Transcript
JSON remains unchanged. The component screen and matched daemon measurements
separate codec costs from lifecycle costs. No custom compressor or replacement
database is proposed.

Primary documentation checked 2026-09-07. These are capability assessments,
not comparative performance measurements of the tools themselves.

| Tool | Use | Decision for this slice |
| --- | --- | --- |
| [Verifiers v1](PRIME_INTELLECT.md#reuse-evaluation-infrastructure) | Tasksets, custom harness adapters, scoring, and per-call model traces. | Candidate reuse for task-quality evaluation outside the runtime. Validate the adapter after provider/usage contracts; retain separate host-resource profiling. |
| [psutil 7.2.2](https://pypi.org/project/psutil/7.2.2/) | Process identities, CPU and memory counters across platforms. | Adopt for measurement only. Replaced the prototype's custom macOS/Linux counter readers. |
| [Hyperfine](https://github.com/sharkdp/hyperfine) | Repeated command timing, warmups, parameter sweeps, and result export. | Reuse for standalone command/startup timing when an engine command is ready. Do not interpret timing a whole orchestration script as target-only timing. |
| [Samply](https://github.com/mstange/samply) | Sampling CPU profiles on macOS and Linux, including symbolized native code. | Use for hotspot investigation after a target exists. No custom stack sampler. |
| [Heaptrack](https://github.com/KDE/heaptrack) | Allocation tracing and allocation hotspots on Linux. | Use for allocation investigations on a compatible runner; validate allocator coverage for the selected engine. No custom heap profiler. |

These tools cover counters and profiling. The remaining project-specific glue
is a deterministic workload, target/provider separation, event and byte-count
validation, and comparison metadata. The initial `bench` package implements
that bounded experiment using psutil. It is not a general profiling framework
or evidence that a new agent engine is necessary. Its small repeat/summary loop
keeps resource samples, fixture counters, and validated events in one run record;
it does not attempt statistical significance testing or replace Hyperfine.

Before extending this package, check whether an existing tool can supply the
measurement. Planned historical-fork/resumption scenarios need engine adapters;
the current engine matrix exercises neither feature. No paid
service purchase, global profiler installation, or model API run is part of this
initial tooling slice.
