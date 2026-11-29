---
name: automation
description: Set up a job that runs on a schedule or when something happens (a daily brief, a check on a queue), and a lead's own check-in. Use when asked for one, and when a lead sets its check-in
---

# Automations

An automation wakes an agent later, repeatedly, or when a file or a
repository changes, even with Sonny closed: the automations tool adds,
changes, runs and removes them. Each run is a new turn in that agent's own
conversation, starting with a line that names the automation, the time and
why it ran. Over many runs the conversation is compacted, and a summary is
not exact about ids and times, so a job that must remember something
exactly between runs keeps it in a file.

Automations need the system's scheduler to keep the time: launchd on
macOS, systemd's user manager on Linux. Without one `add` is refused with
`automations_unsupported`; say so rather than presenting a job as set up.

## News from outside

What a channel, an inbox, a queue or CI says reaches agents through the
person's sources, which the lookout runs: a source keeps its own place in
what it read, says each item once, and tells its followers when its reads
fail. A job or a lead hears one with its follows tool, and reads one now
with `source`. A source is the person's to add, in their settings, as the
sonny-config skill says; when the news they want has none, tell them what
it would read. A job's reply reaches a lead that follows the job with its follows
tool; a run that ends with nothing to say tells it nothing.

## What the tool does

- `start` (`name` and `model`) makes the job's agent at the first run, in
  your folder, with your folder's rules and skills. `"$SONNY_STATE"` is a
  folder you, your tasks and the agents you make all write, and it
  outlives them.
- `if` runs a shell command in your folder, in your sandbox, before each
  run: exit 0 runs it, exit 1 skips it with no model call, and any other
  exit, or one past a minute, is a failed run that the automations list
  shows. The command gets `HOME`, `SHELL`, the `PATH` it was added with and
  the daemon's socket, not the daemon's environment. `read` NAME shows
  when the `if` last ran and what it said. An `if` past its minute is a
  failed run with no turn: the job hears of it once, and once when it
  works again, and misses every run in between.
- `live` makes the message a template filled as each run starts, with the
  blanks a live memory fact takes (`source(...)`, `file(...)`, `now()`),
  so a run starts with that data and spends no calls fetching it. A
  message whose blanks do not fill goes as written, with why under it.
- `add` again with the same name and `replace` changes one in place and
  keeps its record. `run` NAME runs it now and returns its `outcome` and
  the `handle` of its turn, for `wait`; `pending` when it has not answered
  within 90 seconds.

Every agent's shell sees the daemon's environment and your files, so a job
cannot be given credentials of its own: where it only reads, use
credentials that can only read. Leaving write tools out of its list does
not make it read-only; its shell can still change things. Agent is not a
sandbox against what a source anyone can write to may carry, such as
public issues or inbound mail: before a job runs unattended on one, tell
the person that isolation, such as a separate macOS user or a virtual
machine, has to come from outside Agent.

## A lead's own check-in

A lead keeps one automation that wakes it to look over what it holds,
named with its name and `.next`, such as `web.lead.next`. It repeats with
`every`, set to how long until the lead would next look, so a look skipped
while the person writes comes again. Give it this `if`, which skips the
look while the person wrote in the last twenty minutes, and fails, rather
than skipping, when it cannot read what they wrote:
`said=$(~/.agent/memory said $(( $(date +%s) * 1000 - 1200000 ))) || exit 2; case "$said" in *'"said":[]'*) exit 0;; *'"said":'*) exit 1;; *) exit 2;; esac`.
Each look ends by setting it again with `replace`, at the time of the next
look, or by removing it once nothing is open.
