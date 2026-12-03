# Contributor context audit

At revision `59a5a0b20595d3a160dca1654a7349f053c87c4e`, three workers using an 87-byte root scored 10, 10 and 9 on a real Perf gate change. Three using the full repository text scored 9, 9 and 10. The pre-registered rule selected the minimal root. This evaluates the **set of contributor instructions on one task**. It does not estimate the marginal value of a particular sentence, or how a Sonny lead performs when using a shipped skill.

## Scorecard

| Available contributor text | Root bytes | Replicate scores / 10 | Median | Median command log bytes |
| --- | ---: | --- | ---: | ---: |
| A · original root, nested guidance, skills, roles and all reference docs | 9,163 | 9, 9, 10 | 9 | 134,203 |
| B · root with domain and Perf guidance | 256 | 9, 9, 9 | 9 | 26,679 |
| C · minimal root | 87 | 10, 10, 9 | 10 | 24,837 |

The registered decision started at C and retained a larger set only for a gain of two median points. Every build passed all eight automated probes. The separate judge gave all nine their regression-test point. Six patches also changed the display for a negative head over a zero baseline, outside the requested change. That cost them the remaining point. It occurred in 2/3 A, 3/3 B and 1/3 C runs. The applied patch preserves that output and adds a regression case for it. Three replicates and a near-ceiling task cannot distinguish a causal effect on quality from run-to-run variation. The extra reading cost was directly observable.

[Protocol](protocol.md) · [Individual scores](scores.tsv) · [Probe code](probe.py)

## Exposure and blinding

Nine history-free worker sessions used the same task and command interface, each with its own single-commit checkout. Assignment and anonymous judge order were shuffled separately. Git tree comparison verified that all differences between starting states and the source revision were confined to Markdown. A matched the original tree. B and C omitted all other Markdown, including files consumed by Rust at compile time. The task built and exercised the Python Perf artifact. These two treatments are experimental checkouts, not releasable Rust trees.

The worker prompt explicitly directed a first read of the root file. There were no repo-file contents in the assigned task prompt. Native system prompts and hidden reasoning were unavailable for independent inspection. Workers shared a host and were instructed to use only the logged shell wrapper in their own checkout. Inspecting the command transcripts showed no sibling checkout, history, answer key or judge access. Directory separation was procedural. There were no per-worker VMs.

In A, all three workers explicitly read the 9,163-byte root, 13,094-byte README and 78,512-byte NEXT queue. All three searches returned lines from DAEMON_MEASUREMENTS. None returned prose from the other 65 Markdown files, including all 15 Sonny skills, all four roles and the nested daemon instructions. One worker used a repository-wide filename search (`rg -l`) that opened all 69 Markdown files at the filesystem level. Consequently **zero** files were physically unopened across all A runs. Two other searches opened BENCHMARKS without returning any excerpt. The raw command output may be truncated before reaching a model. Log sizes include shell commands and output and are not token counts.

The file-access table uses explicit reads, returned excerpts and filesystem open events. Watching started after snapshot creation and missed some earliest root reads, which the command transcripts independently record. B and C had no additional Markdown available. Installed platform skills were outside this repository and were not tested.

Nine path-neutral Python bytecode artifacts were compiled from the workers' edited modules. The eight probes imported those artifacts with unchanged baseline test fixtures. An independent GPT-6.2 Astra session received anonymous diffs without object IDs, built modules and probe outputs. It received no worker notes, trial labels, commit IDs or condition key. Automated scoring and the judge never used prose from the worker's final reply.

[Per-file access, including absent and search-only files](access.tsv)

## Inventory and implementation

The baseline had 69 Markdown files containing 3,107,518 bytes and no tracked Cursor rules. The inventory also names legal and attribution files. The claim ledger contains 931 groups with original line spans. It classifies 304 as code or type restatements, 225 as mechanically enforceable and 402 as judgment or historical interpretation. Adjacent claims sharing evidence are grouped. Dated measurements and externally reported observations have their provenance in the disposition column. They are retained evidence, not standing instructions. Some groups combine a checkable rule and an editorial qualification, both recorded in the disposition. The ledger distinguishes proposed enforcement from checks actually in the tree.

The implementation removes the nested daemon glossary, drops the mandatory README/NEXT read and retains the exact C root. It replaces selected repeated architecture and skill descriptions with the implementation or its existing tests. The Perf comparison now fails on missing or warmup-only paired rounds. Sonny's declared plan schema enforces the maximum step count. A runtime test checks the daemon scheduler flavor. The tests run through the existing CI entry points. The corpus shrank by 88,881 bytes across the original Markdown paths, including 5,475 bytes from shipped roles and skills. The evidence is on a separate branch so searching implementation code does not reload this audit.

The coding-task result supports removing the larger contributor context. Standalone product help, release procedures, historical evidence and Markdown compiled into the application have independent consumers. Those files were pruned where their claims had concrete replacements. Their continued presence is **not a positive ablation result**. Unimplemented conversions remain visible in the claim ledger, particularly proposed automation state machines and policies that require user or operator judgment.

[Inventory with byte sizes](files.tsv) · [Claim ledger with evidence and disposition](claims.tsv)

## Reproduction materials

The review archive contains the nine anonymous diffs, compiled Python modules, probe outputs, probe runner and a Git bundle with frozen protocol commit `62415419b48ef825240e8a9eb7d466d3e2b637f3`. The bytecode uses CPython 3.12. The per-file access table records transcript and filesystem observations. Raw command logs remain in the local audit bundle.

To replay the eight automatic checks for anonymous submission 1, unpack the archive from this directory and run these commands from a checkout containing the baseline commit. Substitute another submission number to replay it.

```sh
baseline=59a5a0b20595d3a160dca1654a7349f053c87c4e
scratch=$(mktemp -d)
git archive "$baseline" bench tests | tar -x -C "$scratch"
tar -xzf bench/context_audit/evidence.tar.gz -C "$scratch"
PYTHONPATH="$scratch/evidence/blind/1:$scratch/tests:$scratch" python3.12 "$scratch/evidence/probe.py"
```

[Anonymized diffs, builds and probes](evidence.tar.gz) · [Blind judge findings](judge.tsv)
