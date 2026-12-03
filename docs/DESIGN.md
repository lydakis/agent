# Design brief

Agent serves programs that run many named bots. Minimize CPU, network traffic,
live memory and tail latency across active bots. A stored conversation can be
much larger than the context sent to a model.

The September 2026 design considered adopting a native server, reusing an agent
core and writing a new loop. Rust was selected for the experiment. Reconsider
component boundaries when matched workloads justify their cost.
[Comparison contract](COMPARISON_CONTRACT.md) · [Reuse decisions](REUSE.md)

## Runtime and client

The daemon owns history, provider protocols, admission, cancellation and event
delivery. Clients choose how agents work together. A workflow can live in
Sonny without introducing a second execution model in the daemon.
[Client operations](CLI.md) · [Client boundary test](../tests/daemon_knows_no_client.rs)

A conversation fork shares history through a checkpoint. The caller supplies
the workspace appropriate to that checkpoint. Restart, replay, compaction and
forking are exercised together in the [turn acceptance suite](../tests/test_turn_acceptance.py).
[Delivery tests](../tests/test_delivery.py) cover ordering, steering and queued work.

## Initial permissions

The caller registers tools and chooses the approval policy. The host grants
access to files, processes and the network. A workspace copy alone provides no
isolation. The [approval tests](../tests/test_approvals.py) exercise tool gates,
sandbox boundaries and inheritance.

## Measuring the core

Separate idle identities, active model calls, tools and their descendants.
Charge each implementation for the components inside its measurement boundary.
The [Perf workflow](../.github/workflows/perf.yml) runs both revisions on one
runner. The [comparison code](../bench/perf_gate.py) distinguishes measured
timing regressions from increases in store work.
