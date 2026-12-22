# Releasing

Main's manifests always say `0.0.0`, as Codex's do. A release is a tag on
main; nothing is bumped in a pull request. The release workflow writes the
tag's version into the manifests and `Cargo.lock` of its own build tree
([stamp_version.py](stamp_version.py)) before it tests or builds, and the
source archive Homebrew builds from carries those stamped manifests.

A build from main says `0.0.0 (COMMIT)` to `--version`, so it never passes
for a release, and `sonny upgrade` sees every release as newer than it.

## Checklist

1. Check that nothing retires at this release: one-off upgrade work names
   the release it is deleted in, and the release build's tests fail on any
   left. In a clean checkout of main:

   ```sh
   python3 release/stamp_version.py X.Y.Z
   cargo test --locked -p sonny nothing_outlives_its_release
   git restore -- Cargo.toml Cargo.lock client/Cargo.toml sonny/Cargo.toml voice/Cargo.toml
   ```

2. Tag main's commit and push the tag: `git tag -m vX.Y.Z vX.Y.Z COMMIT &&
   git push origin vX.Y.Z`. A machine that signs its tags refuses one with no
   message. The Release workflow makes a draft release with the source
   archive, all three formulas, and the Linux and macOS builds (about 25
   minutes).
3. Write the release notes on the draft, then publish it. Publishing runs
   Publish Homebrew, which updates the tap (about 20 minutes).
4. After tagging, regenerate the release store fixture from the tag
   (`python3 release/make_store_fixture.py vX.Y.Z`, which writes
   `tests/fixtures/store-vX.Y.Z.sql`) and add it in the next PR, keeping the
   last two releases' fixtures. `release/test_store_down.py` keeps its own
   store (`release/fixtures/store-v0.10.2.sql`), which does not move with them.

## Optional macOS workspace

The stable tap publishes `agent`, `sonny` and then `sonny-mac`. All three
use the same stamped archive. Publication verifies checksums, attestation
and the tagged generator for each formula. It installs and tests the
terminal packages and publishes both before checking the [Mac app](../sonny/mac/README.md).
Only the app formula builds Swift. It checks the helper version, signs
the local bundle ad hoc and verifies it. No app binary or Apple signing
credentials are needed in the release.

## Benches

Every release is measured against the last one, release builds of both
on one machine, each side its own daemon and seed, alternating which goes
first, with the results in a "Release X against Y" section of
[DAEMON_MEASUREMENTS.md](../docs/DAEMON_MEASUREMENTS.md):

- `bench.ends --end low`, twelve rounds a side, and `bench.ends --end high
  --windows 32 --layout spread`, four rounds a side.
- `bench.lead_switch`, two rounds at 50, 5,000 and 10,000 agents: Enter on
  a lead in Projects until its conversation shows, the lead switched to
  holding the asks of a months-old store, and again while three other
  windows sit on `/sky`. The last release first: the seed is made by the
  first build given, and an older daemon cannot open a newer store.

A tag the workflow refused, or a draft that failed, is deleted with its tag
and made again from main; main itself never changes for a release.
