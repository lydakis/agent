# Historical switch control

A one-off diagnostic for #1688, not a release check. The historical-PTY
workflow runs only on opening the in-repository replay branch. The Test,
Perf and release workflows do not invoke the experiment. The job builds
Agent and Sonny **together at each pinned revision**, not two programs
mixed across protocols. It uses a new synthetic HOME, store copy and
window per trial inside a private temporary directory on the runner.
The copies use the seed's original absolute workspace. No store, HOME,
fixture archive or terminal capture is published.

The original [measurements](../docs/DAEMON_MEASUREMENTS.md#going-to-a-lead-that-holds-asks-0128-0129-and-the-open-question-flags-2026-12-10)
are a reference, not results from this instrument. One v0.12.8 seed,
nominally 50 agents, has 59 after nine task forks. Four leads get 60
more turns each. We check the 1,705 settled and 130 open questions on
p1 before copying. Plain still has 27 distinct held tasks; busy repeats
the sequence in the **same** window after three Sky windows open.
Busy-new is not a cold first visit. The OS cache is uncontrolled and
the fix can do migration work on first opening.

The job retains an ordered JSONL record per transition and a manifest
of the harness commit, run, seed and binary digests. IDs mean
round/build/phase/lap/source/destination. The two rounds reverse build
order. In each phase visit 1,2,3,1,2,3 from 0, returning to 0 every
time. Only a complete run gets a completion file: 144 transitions,
two samples per build per ask label. Missing, repeated, misattributed
or wrong paints fail the experiment. A partial artifact is not a result.

The synthetic provider now writes a receipt absent from the prompt.
Only whole synchronized terminal updates count: separately time Left
to Projects, each arrow to the highlighted project, then Enter to
the receipt in the destination conversation with Projects dismissed.
Times are monotonic nanoseconds; milliseconds use write start through
arrival of the closing marker. Decode time is recorded separately;
this is not physical display latency. CPU deltas end at the quiet check,
RSS is sampled then. The instrument differs from the old chunk watcher.
A median above 150 ms is advisory only. Compare all four labels against
both controls on this host; this does not calibrate a budget or prove
performance during a held switch, under search, or at larger scales.
