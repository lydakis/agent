# Sonny reference

For installation and your first task, start with the [Sonny quickstart](README.md).
This reference covers everyday controls, views, settings, live margin templates, terminal layouts, and ACP integration. Each section leads with an overview; open its **Full details** for every rule, limit, and screenshot.

Sonny is a terminal client for the daemon that lays its work out in Rex, Herdr, or cmux. It speaks the daemon's socket protocol through `agent-client`; nothing in the daemon or CLI knows it exists.

For background capabilities (automations, memory, commons & boards, workflows, MCP, remote links), see [docs/SONNY.md](../docs/SONNY.md). For event routing and external sources, see [docs/LOOKOUT.md](../docs/LOOKOUT.md). For feature history, see [FEATURES.md](FEATURES.md).

[Installation](#installation) · [Projects & leads](#projects-and-leads) · [Setup & backup](#provider-setup) · [Profiles & settings](#profiles-for-leads-and-tasks) · [Terminal layout](#terminal-layout) · [ACP clients](#acp-clients) · [Writing messages](#writing-messages) · [Commands](#commands) · [Agent tools](#agent-tools) · [Display & margin](#conversation-display)

---

## Installation

See [README.md#install](README.md#install) for full install instructions and [docs/SONNY.md#upgrading](../docs/SONNY.md#upgrading) for zero-downtime upgrades.

```sh
brew install lydakis/agent/sonny             # Sonny + matching agent daemon (macOS / Linux)
brew install lydakis/agent/sonny-nightly     # Track main directly (brew unlink sonny first)
curl -fsSL https://raw.githubusercontent.com/lydakis/agent/main/install.sh | sh  # Static Linux release
sonny upgrade                                # Upgrade Sonny, daemon, companions, and open windows
sonny agent ls --pretty                      # Run the exact daemon CLI Sonny uses
```

- **Cargo source installs:** Build both `agent` (`--path .`) and `sonny` (`--path sonny`) and set `AGENT_BIN="$HOME/.cargo/bin/agent"`. Sonny never resolves `agent` from `PATH` to avoid colliding with unrelated binaries.
- **No CLI taught to agents:** Sonny's agents coordinate through built-in and Sonny-served tools (`send_message`, `wait`, `history`, `list_agents`, `pause_agents`, `start_task`, etc.), never by shelling out to `agent`.

<details>
<summary><strong>Full details: installation</strong></summary>

    brew install lydakis/agent/sonny         # Sonny, and the daemon's `agent` formula with it
    brew install lydakis/agent/agent         # just the daemon
    sonny agent ls --pretty                  # the daemon's CLI, as Sonny runs it

Both formulas build from the release's source on your machine (macOS or
Linux), so nothing is signed; Sonny starts the `agent` formula's daemon by its
`opt` path. On Linux, each release also has
`sonny-VERSION-linux-ARCH.tar.gz` (x86_64 and aarch64): static builds of
Sonny in `bin/` and its daemon in `libexec/`. Unpack it anywhere and run
`bin/sonny`, or let [install.sh](../install.sh) fetch, check and link the
latest one into `~/.local`:

    curl -fsSL https://raw.githubusercontent.com/lydakis/agent/main/install.sh | sh

`sonny upgrade` upgrades either install to the latest release, replaces the
running daemon with the new one (its running turns continue on it) and has
open windows reopen on it ([docs/SONNY.md](../docs/SONNY.md#upgrading)).

For main without a version tag, `brew install lydakis/agent/sonny-nightly`
fetches current main and builds Sonny and its matching daemon together. If
stable Sonny is installed, run `brew unlink sonny` first. Upgrade with
`brew update` and `brew reinstall lydakis/agent/sonny-nightly`: a reinstall
fetches the latest main commit even when the formula's version is unchanged.
No `--HEAD` or wait for a scheduled build is needed. `sonny --version` and
`sonny agent --version` name the built commit. The
[nightly workflow](../.github/workflows/nightly.yml) tests and installs the
recipe at 07:17 UTC before updating the tap, and can also be run manually
from main. Both channels build from source on macOS and Linux; stable
`sonny` and `install.sh` continue to install versioned releases.

With `cargo install`, build both (`--path .` for `agent` and
`--path sonny`) and set `AGENT_BIN` to that `agent`; Sonny never takes an
`agent` from `PATH`, which may be another program. `sonny agent ARGS` runs
the one Sonny uses, whatever else is called
`agent` on your `PATH`. Agents are told of no command line: they reach
each other and the daemon through their tools (`send_message`, `wait`,
`history`, `list_agents`, `pause_agents`, and Sonny's own).

</details>

---

## Projects and leads

```sh
sonny                              # Open what [sonny] opens says: this folder's last-messaged lead (creates one if needed), the default, or one agent from any folder
sonny . | sonny DIR                # Open that folder's lead, whatever [sonny] opens says
sonny --model PROVIDER/MODEL       # Same, choosing the model on first creation
sonny --lead NAME                  # Open a specific peer lead in this folder
sonny --new-lead [NAME]            # Create a new peer lead (auto-numbered as lead.2 if omitted)
sonny --agent NAME                 # Open any specific agent directly
```

**How folders map to projects:**

- **Git repositories:** Sonny resolves the nearest `.agents/project.toml` in the repo (or creates one at the repo root), so running inside `src/` or a task worktree reaches the main checkout's lead. Subfolders become separate projects once they have their own `.agents/project.toml` (created by `new_project`).
- **Outside git:** The current directory is its own project.
- **Umbrella folders:** Setting `subfolders = "project"` in `.agents/project.toml` routes subfolders without their own project file (including nested git repos) to that parent lead.
- Sonny refuses to create a lead inside `~/.sonny` task folders, or in your home folder itself (`home_folder:`); a lead made there before still opens, and the folders below are folders like any other.
- `[sonny] opens = "work.lead"` (or picked in `sonny setup` or `/config`) makes a bare `sonny` open that agent from any folder, making nothing; one that is not there is said in one line and nothing opens. `"folder"`, the default, is this folder's lead.

<details>
<summary><strong>Full details: projects and leads</strong></summary>

    sonny                                    # this folder's lead, the one last written to, or what [sonny] opens names
    sonny . | sonny DIR                      # that folder's lead, whatever [sonny] opens says
    sonny --model PROVIDER/MODEL             # the same, making the project the first time
    sonny --lead NAME                        # another of the folder's leads
    sonny --new-lead [NAME]                  # a new lead for the folder
    sonny --agent NAME                       # any one agent

Opened in a folder, Sonny is that project's lead, `<project>.lead`, made by
Sonny in its `lead` role, with the folder's
`.agents/project.toml` written when it had none. Every folder can have a
lead: outside git, the folder Sonny opens in is its own project, whatever
project holds the folder above it. In a git repository, Sonny opens the
nearest project in that repository, else makes the repository's top one,
so `src` reaches the repository's lead and a task's worktree its main
checkout's; a subfolder of a repository is its own project once it has a
file, which a lead makes with its new_project tool. A project whose file says
`subfolders = "project"` keeps the folders below it: Sonny opened in any of
them that has no project file of its own, a repository among them, opens
that project's lead (the nearest project above decides; the home folder's
file never does). A lead made below another project's folder says which
lead holds the folder above. Sonny refuses to make a lead in a task's own
folder under `~/.sonny`, and in the home folder itself, whose `.agents` is
your own (skills, profiles, memory), as git makes no repository outside
one: `home_folder: ~ is your home folder, not a project`. A lead made there
before still opens, and the folders below it are folders like any other;
the new_project tool refuses the home folder too.

A bare `sonny` opens what `[sonny] opens` says, as a browser's "on
startup" setting picks its first page: `"folder"`, the default, the lead of
the folder it runs in, as above; or an agent by its whole name, such as
`"work.lead"`, from any folder, making nothing, as `sonny --agent NAME`
does. An agent named that is not there is said
(`work.lead is not there; sonny . opens this folder's lead`) and nothing
opens: it never falls back to the folder. `sonny .` or `sonny DIR` opens
that folder's lead whatever the setting, as `code .` does; `--lead` and
`--new-lead` are the start folder's leads either way, and a folder named as
one of Sonny's commands is `./status`. Interactive `sonny setup` asks after the model
(this folder's lead, each lead on the daemon, or a name typed), `sonny
setup --opens folder|AGENT` sets it without asking, and `/config` steps it
between the folder and the agent its window shows.

</details>

### Switching agents

A folder can host multiple peer leads (`<project>.lead`, `<project>.lead.NAME`) sharing the same checkout, rules, skills, and memory; each lead tracks only its own tasks and leaves other leads' edits and branches alone.

- `/switch` opens a fuzzy picker over the composer (this folder's leads → this project's agents → other leads → remaining agents; agents waiting on you show `? TITLE  NAME  needs you`).
- `/switch NAME` jumps directly (you can omit the current project prefix).
- Typing `/switch` inside a task open in the side pane switches only the pane. Click `↗` or press `Ctrl+G` to promote the pane's agent into the main window.
- Clicking an agent's name inside the side pane opens it beside that agent when the pane is wide enough for a pane of its own (a large screen), else shows it in the pane in its place, `‹` going back to the agent before (in Rex, Herdr or cmux, its tab when it has one).

![/switch listing every agent, then narrowed by typing fix, in Flexoki dark and light](../docs/sonny/switch-picker.png)

<details>
<summary><strong>Full details: switching agents</strong></summary>

A folder can have several leads, each with its own conversation and tasks:
the first is `<project>.lead`, and another is `<project>.lead.NAME`, a peer
of the first rather than above it. `sonny` opens the one last written to in
that folder, else the first. `--lead NAME` opens another (`--lead lead` the
first), and `--new-lead NAME` makes one (numbered, as `lead.2`, with no
name). In a window, `/switch` lists every agent the daemon keeps over the
composer, found by typing as every list is: the folder's leads first, then
the project's other agents, then other projects' leads, then the rest, the
one beside the conversation picked to start. Each row leads with the
agent's title, then its name, as `/status` does. An agent that needs you, a
question open in its last turn, reads `? TITLE  NAME  needs you`.
Enter opens the pick in the
window. `/switch NAME` opens that agent at once (a name in this project may
leave out the project), or lists what NAME narrows to. The `↗` beside the
name of an agent open in the pane, or Ctrl+G, moves that agent into the
window. `/switch` typed in a task's Sonny drawn in the pane, or a click
on an agent's name there with no tab for it, swaps the pane to that agent
instead, its title, `↗` and Ctrl+G following it and ‹ going back to the
agent before, as a browser's tab does; only the agent in view runs, one
gone back from starting again when gone to. An agent drawn in the pane
that is wide enough for its conversation and the margin side by side opens
its own pane as a window does: views, its margin, and an agent clicked
there, beside it. The main window stays as it is, and
picking the main window's own agent goes back to the conversation, the
pane put aside for Ctrl+]. A side
chat keeps to its agent, and `/new` is for the main window only.

When you open or switch chats, the whole window appears at once: its
composer, and its footer with the folder (the model and the counts join
it once read). Type, paste, use history and press Enter as soon as it
appears: the message shows under the conversation at once like any sent
message, and goes to the agent as soon as its settings are read. Past half a second the conversation's
last row says `reading…`, then its time, and the newest messages draw in
its place, older pages above them. Esc while the new chat is read goes
back to the previous agent, with only the draft you brought, until you
send something there.

![The pane after /switch tally.docs typed in it: its title docs ↗ with ← back, the docs task's conversation under it](../docs/sonny/pane-switch.png)

![shop.refunds clicked in shop.webhooks in the pane: refunds in its place, ‹ back to webhooks](../docs/sonny/pane-link-in-place.png)

![On a 270-column screen, shop.refunds clicked in shop.webhooks opens beside it](../docs/sonny/pane-link-wide.png)

</details>

### Projects

Press `/projects` (or `←` on an empty composer) to browse all projects in place, with the side pane previewing the selected project's agents:

- Rows stay in stable title order; nested projects indent beneath parent folders; projects inactive for 7+ days fold into `▸ N idle projects`.
- A muted `superlead` or `superfan`, two spaces after the title or name, shows the selected lead profile. It is never part of the name: an untitled named lead reads `shop lead ops  superfan`. On a narrow screen it gives way first, then the counts, then the title is cut. An ordinary lead shows no role.
- A project is a folder's own lead (`shop.lead`). A folder's other leads (`shop.lead.billing`), whatever made them, are listed apart under `▸ N other leads`, between the projects and the idle fold; folded by default, opened and closed like the idle fold, with those quiet for 7+ days folded inside it to `▸ N idle leads`.
- **Keys:** `↑`/`↓` select, `Enter`/`→` open lead, `←` jump to parent project, `Ctrl+F` filter, `Esc` return.
- **Pinned agents:** `/pin` in any agent's window (or `p` on a project's row, or on an agent picked in the pane's list) pins it at the top of Projects, numbered; `←` then its number (`1`–`9`) opens it from anywhere. The same again unpins; nine at most.
- **Fast switching inside a project (empty composer):**
  - `Alt+←` / `Alt+→` (or `Ctrl+←` / `Ctrl+→`): step through agents in this project.
  - `→` (or `Tab`): move keyboard focus to the side pane (`←` returns from page 1).
  - `Alt+N` (or click `← ? N` in the footer): jump to the next agent needing your approval or answer across **any** project, landing on its card.

![Projects at 44 and 24 columns: each role a muted word after its name, shop lead ops  superfan among the other leads; at 24 Efficiency keeps its count when its role no longer fits](../docs/sonny/projects-lead-roles.png)

![Projects at 150, 120, 60 and 44 columns: a superlead with two projects under it, a third outside it, four idle projects folded; the pane shows the picked project's agents where there is room](../docs/sonny/projects-projects.png)

![Projects with four other leads of folders opened below the projects, one of them quiet and folded inside, at 150, 120, 60 and 44 columns; the pane shows the picked lead's agents where there is room](../docs/sonny/projects-other-leads-dark.png)

![Projects with three agents pinned above the projects, one of them not there any more, and none, at 150, 120, 60 and 44 columns](../docs/sonny/projects-pinned.png)

<details>
<summary><strong>Full details: projects</strong></summary>

`/projects`, or `←` with nothing typed, shows every project in the
conversation's place, and the pane beside it shows the picked project's
agents, so you go from one lead to another without a multiplexer. A row is
a project, and a project is its lead: the mark of its most pressing agent,
its title (its name where it has none), and its counts as the footer writes
them. The project you are in is bold. A project whose folder is inside
another's hangs under it. Profile hints come from the lead's own pick,
otherwise the project's setting, then the configured default. They are
read afresh when Projects opens, not restored from cached counts.
Rows keep the order of their titles, so none moves when an agent starts or
ends a turn. Projects none of whose agents had a turn in seven days fold to
`▸ N idle projects`. A project is a folder's own lead; the folder's other
leads (`shop.lead.billing`), whatever made them, are not projects: they are
listed apart, folded to `▸ N other leads` between the projects and the idle
ones, each row the lead as it is (its title, else `shop lead billing`),
its mark and counts, with those quiet for seven days folded inside it to
`▸ N idle leads`. `enter` or `→` opens a fold and `←` or `enter` folds it
again; the window's own lead opens the folds it is in, and `ctrl+f` finds
the other leads too, under their fold standing open. `↑` `↓` pick, `enter` or `→` goes to the picked
project's lead as `/switch` does, `←` goes to the project that holds it,
`ctrl+f` narrows the rows by title and name, in the find field on the
row under the page's title, and `esc` puts back the
conversation and what the pane showed. The empty composer says
`← projects`. Zen, a side chat and an agent shown beside keep you where you
are: `←` there does nothing.

**Pinned agents** are the few you want closer than their project: a lead
or a task from any project. Each is a numbered row at the top of
Projects, under a muted `Pinned`: its number, its state mark, its title
and its name, a link. `1` to `9` go to that agent at once, wherever the
pick is, by the name the pin holds, so `←` then a number works before
Projects has read anything (on the agent you are on, the view closes;
while you find, a number is typed). `↑` from the first project goes into
Pinned and the pane follows to that agent's project; `enter` or `→` goes
to it. `/pin` in any agent's window pins that agent (`pinned as 3 · ← 3
opens it`), and reads "Unpin this agent" while it is pinned; `p` on a
project's row in Projects pins its lead, `p` on a pinned row unpins it,
and `p` on the agent picked in the pane's list of agents pins it there,
its row unchanged. Nine at most (`9 pinned · unpin one first`). Numbers
are the order you pinned in and move only when you unpin. Nothing pins or
unpins for you: a done agent keeps its row and mark, and one not there any
more keeps its row in muted words, its number answered `NAME is not
there`, until `p` clears it. With nothing pinned the section is not drawn.
The pins are one small file beside the store (`STORE.pinned`, a name a
line), shared by every window and replaced whole by a rename under a
lock beside it; a window
reads it as it starts and as Projects opens, and writes it, beside the
window, never while drawing or taking a key. Their marks and titles come
from what Projects already reads.

Inside a project, with nothing typed, `→` gives the keys to the pane as
`tab` does, and `←` at the pane's first page, with nothing left to close,
gives them back. `alt+←` and `alt+→` (or `ctrl+←` and `ctrl+→`) go to the
agent above or below in the pane's list of the project's agents, around
its ends, as a multiplexer's previous and next tab: the window becomes that
agent's, and from one the list does not show they go to the lead. With
words typed, all of them move the cursor.

`ctrl+6` (or `ctrl+^`, as some terminals report it) makes the window the
agent it showed before, as `/switch` makes it, and pressed again comes
back, as vim's `ctrl+^` and tmux's `last-window` do. Before is whatever
the window showed last, however it went: `/switch`, a click, `enter`,
`alt+n`, `alt+←` and `alt+→`, or `ctrl+6` itself. Each window has its own,
and none is kept past the window. It types nothing, so with words typed it
goes too and takes them along, as `alt+n` does. With none before it says
`no agent before this one`; an agent removed since is named with `is not
there`, and the window stays. Zen, a side chat and an agent shown beside
keep you where you are: there it does nothing.

The footer says `← ? N` for what waits on you in every other project:
an agent's call held for your approval, or each question still open. The
muted `←` is the key that shows them, and tells this `?` from the
project's own; it is drawn whatever is typed. It is not there at none, it
gives way whole, and a click on it opens **Projects**. `alt+n`, typed or
not, goes to the next agent that needs you: this project's first, then
the other projects' in the order **Projects** lists them, from the one
after this project's around to the one before it, in each its lead first
and then by name, so from any agent it reaches every one; at none it says
`no one needs you`. It lands on what that agent needs: the approval that
waits, else the card of the question the composer answers, brought into
view where it is (left where it is when in view already, read back to a
page at a time when older than the window drew), its `?` beating a few
times, the keys in the composer so a number answers at once. Where the
agent is this window's own it does that here. `enter` or a click on an
agent's row in `/status` lands the same way, and so does a click on the
question's words in the composer's hint or its `answering “…”` row; `↑`
`↓` that switch questions bring each one's card into view, and `end` or
an answer goes back to the newest. The footer's `?` opens `/status`; it
never scrolls.
Side chats are left out, as `/status` leaves them. The footer
learns from the daemon's events as they come, so an approval held in
another project shows as soon as `/status` would show it, with nothing read
on a timer. One window of the store follows for all of them, and the others
hear it on a socket beside the store; when it closes, another follows on.

</details>

### Creating an agent

`/new [NAME]` inside a lead's window launches an agent in three steps over the composer (`Esc` steps back; nothing is created until you press `Enter`):

1. **Profile:** Project `.agents/agents`, then `~/.agents/agents`, then shipped profiles (lead roles marked `•` appear first).
2. **Workspace** *(non-leads)*: Own git worktree (default in git repos), this folder beside the lead, or an empty folder. Skipped when `.agents/project.toml` sets `task_in = "project"`.
3. **First message:** Type the brief and press `Enter`; the window switches to the new agent.

![/new listing the profiles, then where a reviewer works, then its first message](../docs/sonny/new-agent.png)

<details>
<summary><strong>Full details: creating an agent</strong></summary>

`/new [NAME]`, in a lead's window, starts an agent from its folder in three
steps over the composer. First its profile: every profile file in the
folder's `.agents/agents`, then in `~/.agents/agents`, then the ones Sonny
ships, the roles of a lead (`lead`, one that extends it, and the project's
own, marked `•`) before the rest, each with its description. Then, for an
agent that is not a lead, where it works: a worktree of its own (first in a
git repository), this folder beside the lead, or an empty folder; a project
whose tasks all work in its folder (`task_in = "project"`) asks nothing.
Then the first message, written in the composer under what it will start;
Enter starts the agent with it and the window becomes that agent's. A lead
stays in this folder, as every lead does, named NAME or after the message's
first words, and keeps the profile picked when it is not the project's; any
other agent is this lead's task, started as the lead would start it. Nothing
is made before the message is sent, and Esc goes back a step. A profile
names no place, as Codex asks where a new thread works when it starts and
Claude Code's agents take `isolation` each time.

</details>

### Titles

Tasks and projects carry short titles beside their handle names (e.g., `Round half cents to even` beside `halves`, ≤ 30 chars, verb-first for tasks).

- Set via `start_task`'s `title` (stored in `STORE.titles/NAME`, pinned by bot ID) or `new_project`'s `title` (stored as `title` in `.agents/project.toml`).
- Titles lead every row in `/status`, `/switch`, and task rosters; handles stay visible for linking and addressing.

<details>
<summary><strong>Full details: titles</strong></summary>

A task and a project each have a title beside their name: a few words you
know the work by, as `Round half cents to even` beside `halves`. The name
stays the handle you address, link and click. Whoever starts a task writes
its title with `start_task`'s `title`: a sentence that starts with its verb,
30 characters at most, what the pane's row holds beside a name; the brief
stays the task's alone. A lead sets a project's with `new_project`'s
`title`, two or three words, 30 characters at most, which goes in
`.agents/project.toml` as `title`, where you can change it; a folder that
is a project already keeps its own, and one with none shows its name. A
lead's title is its project's. Any other agent, such as one made with
`spawn_agent` or started with `/new`, has no title and shows its name; one
noted before this keeps its own. Sonny draws a title as written and
changes no letter. It keeps each task's beside the store
(`STORE.titles/NAME`) with the agent's id, so one given the name later
takes none of it; the daemon keeps none.
Every row that lists an agent leads with its title: `/status`, `/switch`
and the tasks a lead started.

![/status at 150, 60 and 44 columns: each row its title, then its name; short of room the time goes, then the title is cut at a word](../docs/sonny/titles-status.png)
![/switch at 150, 60 and 44 columns, each row led by its title](../docs/sonny/titles-switch.png)
![The roster of three tasks started together, at 150, 60 and 44 columns](../docs/sonny/titles-roster.png)
![The started row of one task, with its title where there is room](../docs/sonny/titles-started.png)

</details>

### Focus with zen

`/zen FOCUS` (or asking in plain words) centers only your turns and the agent's questions, holding unrelated updates back until you exit. The footer shows your focus and pending attention counts. Run `/zen` again to leave zen and hear what was held.

![Zen: only the person's turns and the agent's question, centred](../docs/sonny/zen.png)

<details>
<summary><strong>Full details: focus with zen</strong></summary>

`/zen FOCUS` asks the agent to talk with you about
that one thing and hold everything else back, and shows only your turns and
its questions, in the middle of the window, under a footer of the focus and
what needs you; it interrupts only with a question, and `/zen` again ends it
and has the agent say what it held (the slash menu says so while zen is on:
"End zen and hear what was kept"). The focus is the agent's to
read: a few hurried words are enough, and the footer shows the focus in its
words. Asking in words ("let's go into zen on the receipts") works too.

A lead hears of, shows and lists in
`/status` only its own tasks. It is told to send work for another lead's task
to that lead, to leave changes it did not make alone and never to switch the
folder's branch, since the leads share one checkout; the instructions,
skills and memory of the folder are the same for all of them.

</details>

---

## Provider setup

- **Sonny's home:** `~/.sonny` holds everything Sonny keeps (settings, keys, the store, task folders, automations and Sonny's own files). Sonny runs every `agent` it starts with `AGENT_HOME=~/.sonny`. A plain `agent` in a shell uses its own `~/.agent`; `sonny agent ARGS...` runs agent on Sonny's home.
- **Credentials:** `~/.sonny/keys/env` (`KEY=VALUE`, mode `0600`), applied whenever `agent` starts a daemon (`AGENT_*` variables are ignored here—put `provider` in `~/.sonny/config.toml`).
- **Settings:** `~/.sonny/config.toml` holds `provider`, `model`, and `[sonny]` / `[reviewer]` settings. `[sonny]` is Sonny's alone: Sonny checks it and tells every `agent` process it starts to leave it alone (`AGENT_CLIENT_TABLE=sonny`), so a mistake there stops Sonny, never `agent` or the daemon.
- **Model resolution for a new project:** `--model` → `.agents/project.toml` or profile → `AGENT_MODEL` → `config.toml` `model` → newest agent's model → interactive ranked picker.
- **Model catalog:** Daemon startup refreshes `~/.sonny/models.discovered`. Add/prioritize models or hide them (`-PROVIDER/MODEL`) in `~/.sonny/models`.

**First launch:** A bare `sonny` in a terminal offers a starting place before
provider setup, including when launched from home. This is for new installations
using the default store, with no saved config, store, running socket, Sonny state
or existing project at the launch location. Explicit destinations, existing
installs, scripts and ACP skip the choice. Running `sonny setup` first is still
a separate path: it doesn’t make a project.

It is setup’s first steps, drawn by setup’s own picker after its welcome,
one question a step:

1. **Where should Sonny start?** “One workspace” (a superlead for your
   projects, recommended) or “Folder by folder” (a lead where you run sonny).
2. **Projects folder**, after One workspace: type an existing folder that
   holds your projects, not home, a checkout, an existing project or a task
   folder. One that can’t be used is said on the muted row under it, after a
   red `✗` (`~/Cod is not there`), and Enter does nothing. Folder by folder
   from home asks for one project’s folder the same way; anywhere else it
   asks none.
3. **Start in ~/Code?** “Create the superlead” (or “Create the lead”), with
   what it writes, `~/Code/.agents/project.toml`, beside it, or “Go back”.
   One muted line under it, for a workspace: every project shares one store,
   so folders are not private.

Esc on step two or three goes back one step; on step one it closes. Nothing
is written before step three, so closing sets nothing up; later provider
setup saves its own choices as usual. Sonny creates the folder’s first lead
with the `superlead` profile, writes `.agents/project.toml`, and saves
`[sonny] opens` only after verifying the lead. It doesn’t import projects,
claim their folders, or add source feeds; what the superlead follows is
under [profiles](#profiles-for-leads-and-tasks). “Folder by folder” keeps the default above.

![The three first-launch steps at 100, 60 and 44 columns: where to start, the projects folder, then what will be written](../docs/sonny/setup-first-3-confirm-dark.png)

**Interactive & scripted `sonny setup`:**

First run automatically detects ChatGPT/Codex logins, AWS profiles (`~/.aws`), API keys, and MCP servers from Claude Code, Codex, OpenCode, and Kiro; installs Sonny's pinned `agent-browser` and `agent-desktop` (plus optional Chrome for Testing and `"Default"` signed-in browser profile); checks for `bubblewrap` and `ripgrep`; and offers to let an already-installed coding CLI run the `sonny-setup` skill if no provider is configured.

For non-interactive setup:

```sh
sonny setup --provider chatgpt|anthropic|openai|openrouter|bedrock \
  [--key-stdin] [--profile AWS_PROFILE] \
  [--model PROVIDER/MODEL] [--opens folder|AGENT] \
  [--import-mcp codex,claude,opencode,kiro] \
  [--browser-signed-in] [--json]
```

<details>
<summary><strong>Full details: provider setup</strong></summary>

`~/.sonny/keys/env` (`KEY=VALUE` lines, readable only by you) holds the provider
keys, and `AWS_PROFILE` for Bedrock, which `agent` applies over your shell's
to every daemon it starts, whoever starts it; it does not set Agent's own
names, so an `AGENT_` name there (`AGENT_PROVIDER` among them) is passed
over and Sonny says so, and to move a provider to `provider` in
`~/.sonny/config.toml`; the reviewer and the lookout run as that daemon's
companions, with its environment, so they live as long as it does whether
or not a window is open. Settings go in
`~/.sonny/config.toml`, as Codex keeps them: `provider` (the daemon's
`--provider` specs, after the shell's `AGENT_PROVIDER`), `model` (a new
agent's when none is named) and the efforts below. When no provider is named
and no key is set, the first `sonny` in a terminal asks for one, as Codex and
Claude Code ask for a sign-in, in a list picked with the arrow keys: a
ChatGPT plan (signed in with `agent login chatgpt`), Bedrock, or an
Anthropic, OpenAI or OpenRouter key. It first looks at what the machine has
and offers that first: a ChatGPT sign-in of its own or Codex's (only that
there is one), and the AWS profiles in `~/.aws/config` and
`~/.aws/credentials`, which Bedrock then offers by name with their regions.
A new project's model is `--model`, else the project file's or the role's,
else `AGENT_MODEL`, else the config's `model`, else the newest agent's; with
none, Sonny lists what the providers offer, ranked, the first marked
recommended so Enter takes it: models no agent runs on (embeddings, speech,
images, realtime) and dated snapshots of a listed name are left out, and
Bedrock's global inference profiles come first. A provider that will not
list says how to fix it (`aws sso login --profile NAME` for an expired AWS
session). Only the exact saved model is marked current. If it isn’t listed,
a muted phrase beside the title says so (`lab/alpine is not listed`), a last
row, `Read the list again`, is marked first so Enter reads the list again
instead of switching models, and the keys say what Esc does:
`esc keep lab/alpine`. With no model left after filtering, `No agent models
are listed.` and the same row. Pick a listed row, or type on the composer
row (`› type to narrow, or PROVIDER/MODEL`) a full `PROVIDER/MODEL` to use
that exact ID. Esc clears typed text first, then cancels. Keeping the provider and
cancelling the model picker leaves the config unchanged; changes already
confirmed for a provider are kept.

![Setup with a saved model missing from the list, at 100, 60 and 44 columns](../docs/sonny/setup-model-missing-dark.png)

The pick is kept as `model`, and a new
`config.toml` starts with comments saying what each setting does. Setup
ends with what it chose and with any tool agents need that is missing
(bubblewrap for the sandbox on Linux, ripgrep, agent-browser, and
agent-desktop where there is a desktop), with the command that installs
it. Setup installs Sonny's own agent-browser, and agent-desktop where there
is a desktop, at the versions it pins (see the `browser` and `desktop`
tools below). When agent-browser finds no Chrome to drive, setup offers to
download Chrome for Testing for it (`agent-browser install`).
Where agent-browser's own `~/.agent-browser/config.json` names no Chrome
profile, it offers to name `"Default"` there, so agents' browsers start
from a copy of your Chrome profile, signed in where you are (`sonny setup
--browser-signed-in` does the same; a profile you set is kept). When Claude Code, Codex, OpenCode or Kiro have MCP servers set
up (in your home or this folder), setup offers them too, all ticked, as
`sonny mcp import` does. When no way to reach a model is ready, setup also
offers each of those agents found on `PATH` ("Let Claude Code set up
Sonny"): it starts that agent in this terminal (`claude`, `codex`,
`opencode --prompt`, `kiro-cli chat`) with a first message pointing at the
`sonny-setup` skill, in the agent's own permission mode, and goes on once
the person leaves it with a provider set. `sonny setup` asks both again.
With flags it asks nothing: `--provider chatgpt|anthropic|openai|openrouter|bedrock`
(a key already set, or one on stdin with `--key-stdin`; `--profile NAME`
for Bedrock), `--model PROVIDER/MODEL`, `--import-mcp [codex,claude,...]`
(never a folder's own servers), and `--json`, which prints what the machine
has, what is set, the MCP servers to bring, missing tools and setup steps. Either step also suggests efforts, `[sonny] lead_effort =
"medium"` and `task_effort = "high"`, unless the config already sets them,
and says on stderr which it wrote.
Outside a terminal both fail, naming what to set. Every daemon start rewrites
`~/.sonny/models.discovered` from the providers' listings, as `agent models
--discover` does; agents read it with `agent models`, under the person's own
`~/.sonny/models` (additions, and `-PROVIDER/MODEL` to hide one).

</details>

### Backup

Keep `~/.agents` (memory, skills, profiles, commons) and a secret-free `~/.sonny/config.toml` backed up to a private git repository (cloned to `~/agent-home`) every 10 minutes via Sonny's scheduler (`sonny backup sync`):

```sh
sonny setup backup git@host:user/agent-home.git   # Restores first on a fresh machine
sonny backup status
```

- Excludes `~/.sonny/keys/env`, logins, the daemon store, memory's local `.git` history, and any `config.toml` containing inline secrets (like literal `http_headers` tokens).
- Restoring on a new machine saves any existing `config.toml` to `config.toml.before-restore`.

<details>
<summary><strong>Full details: backup</strong></summary>

`sonny setup backup URL` keeps the person's home off the machine, for one
that may be rebuilt or lost: memory, skills and profiles (`~/.agents`) and
`~/.sonny/config.toml` are copied into a clone of URL, a private git
repository, at `~/agent-home`, committed and pushed every ten minutes by
Sonny's scheduler, the one background job Sonny keeps
([docs/SONNY.md](../docs/SONNY.md#the-scheduler)), which runs `sonny backup
sync`. Keys in `~/.sonny/keys/env`, logins and the daemon's store
stay out, and so does a `config.toml` that holds a secret itself (an MCP
server's `http_headers`, or a key named like a token), which the sync names
and leaves behind while memory still goes. Memory's own git history stays
out too, since a commit inside `~/.agents/memory` would make the nightly
cleanup find nothing to do. On a machine that never synced, setup first
restores what the repository holds, keeping a `config.toml` it replaces as
`config.toml.before-restore`: a new box is `install.sh`, then `sonny setup
backup URL`. `sonny backup status` says how the last sync went. Pushing uses
the person's own git credentials, read from the login shell. Sonny names
no host for the repository. First-run setup offers it last, once, and an
empty answer skips it; until backup is set up, the first lead after an
upgrade offers it once, and makes the private repository wherever this
machine keeps its own.

</details>

### Start at boot

Set `[sonny] start_at_boot = true` (or toggle in `/config`) so Sonny's scheduler (`LaunchAgent` on macOS, `systemd` user service + `loginctl enable-linger` on Linux) runs `sonny boot` on login/boot, starting the daemon and its companions automatically without opening a window.

<details>
<summary><strong>Full details: start at boot</strong></summary>

`[sonny] start_at_boot = true` (in `/config`) starts the daemon when the
machine does, for a box whose agents should keep working after a restart
with nobody opening Sonny. Sonny's scheduler, which the system starts at
login on a Mac (a LaunchAgent) and with the user manager elsewhere (a
systemd user service wanted by `default.target`, which starts at boot once
the user lingers: Sonny runs `loginctl enable-linger`, and says when that
needs `sudo`), runs `sonny boot` when it starts, which starts the daemon as
an automation's run does, with the login shell's environment. The daemon
brings back the companions it keeps, the lookout and the tool host among
them. Turning it off leaves the scheduler for automations, and a running
daemon running.

</details>

---

## Profiles and settings

<details>
<summary><strong>Full details: profiles and upgrades</strong></summary>

A lead's transcript starts with a welcome, as Claude Code's does: Sonny,
the robot the client is named for, as a portrait drawn in half blocks,
beside the folder, the lead's model and a few commands. A new lead opens
on it; a long conversation shows it above its first message, once scrolling
up has reached it. A side chat has none. Until you type or scroll, Sonny
blinks or glances every 8 to 16 seconds, a different gesture each time;
each redraws six cells.

Sonny's two roles are normal profiles the person can read and edit in
`~/.agents/agents`, beside their own: `lead.md`
([agents/lead.md](agents/lead.md)), the lead's role, and `task.md`
([agents/task.md](agents/task.md)), what every other agent Sonny starts
is told after its instructions and any role (`--profile`) it starts in:
tasks, an automation's agents and `sonny --new` bots. Sonny writes both at
each start, as it writes its skills: it rewrites a file when its text
changes, and writes it again once it is deleted, but never over an edit,
since it notes a fingerprint of what it wrote in `~/.sonny/agents`,
and a file that no longer matches, or one Sonny never wrote, is the
person's. When a new Sonny brings new text for a role or skill you
edited, it sets that text beside yours in `~/.sonny/upgrades`, with
what you started from in `~/.sonny/shipped` when it kept it, and
the first lead you open after the upgrade tells you and offers to bring
Sonny's changes into your copy. A copy left the same as Sonny's new text
is Sonny's again from the next start. That lead also tells you what is new
since the Sonny you last heard of, from [FEATURES.md](FEATURES.md),
offers once each new setup step you have not done, and does what the
upgrade asks to move your things to how Sonny works now, asking you first
for anything that cannot be undone. A folder's own
`.agents/agents/lead.md` or `task.md` comes first. The task settings from `.agents/project.toml` are composed after
the lead's role, not kept in the file.

</details>

### Profiles for leads and tasks

Sonny ships [lead](agents/lead.md), [task](agents/task.md), [superlead](agents/superlead.md) and [superfan](agents/superfan.md) in `~/.agents/agents/`.

- Project files in `.agents/agents/` take precedence over `~/.agents/agents/`.
- Sonny preserves your edits to shipped profiles and skills and offers 3-way merges via your lead after upgrades ([docs/SONNY.md#skills](../docs/SONNY.md#skills)).
- Build custom lead or task roles with `extends`:

```markdown
---
extends: lead
description: Lead that reviews every diff before landing
skills: [triage]
---
Review each task's diff before marking work ready to land.
```

| Role | `~/.sonny/config.toml` | `.agents/project.toml` |
| --- | --- | --- |
| Lead profile | `[sonny] lead_profile` | `profile` (e.g., `"superlead"`) |
| Task profile (appended to every non-lead) | `[sonny] task_profile` | `task_profile` |

`superlead` coordinates projects under an umbrella folder. Choosing it includes watching direct child leads and following **every existing and newly added source**. That means coverage of all sources, not every event. The Superlead refreshes its follow as the lists change, keeping your filters and exclusions. Otherwise a lead watches another lead only at your request.

The first launch’s One workspace makes one: for `~/Code` it is `Code.lead · ~/Code`, the folder’s first lead. It follows its direct child leads and every current and future source, including those outside the folder; your filters and exclusions still apply. Its projects share one store, so separate folders don’t keep private work apart. `sonny .` opens the local folder’s lead instead.

`superfan` is a lead for one recurring outcome that crosses projects and lacks a standing owner. It checks findings a second way, brings evidence to the responsible lead and verifies whether a change helped. It gets no extra authority or automatic cross-project subscriptions. For a one-off investigation, use a task.

**New Superfan project.** Give it a dedicated folder. Before opening Sonny there, create `.agents/project.toml` with a unique project name:

```toml
name = "reliability"
title = "Delivery reliability"
profile = "superfan"
```

**Send the initial charter.** Selecting a profile doesn't start the investigation. Open the folder in Sonny and send `reliability.lead` its first message. If another lead creates the project with `new_project`, have it send the charter to the returned lead with `send_message`: the new lead doesn't see the creating conversation. For example:

> Reduce late deliveries across dispatch and billing without increasing refunds. Compare the next 200 orders with the last 200, then stop and report.

- **Start broadly within the charter.** Follow existing dispatch and refund signals. Verify that known events actually reach the lead. If real deliveries show that only late dispatches and refunds change the next decision, filter those follows then. Keep your explicit filters and exclusions.
- **Know when to ask.** Ask first if scope is unclear, a boundary would be crossed or the sensitivity, cost or disruption calls for a decision. A delivery charter doesn't grant access to every customer's full order history. If no source reports dispatch times, **always ask before building a new source**, even a read-only one.
- **Let the signal restart work.** A matching notice can wake the idle lead without another prompt. If silence could hide a stale feed, schedule one check at the next dispatch cutoff. No polling loop is required. The lead can ask you whenever it needs a decision.
- **Track real work.** If boards are enabled, the first shared item, such as “Check dispatch timestamps”, creates the `reliability/delivery` board when posted there. Record the owner, any blocker and the evidence. After the change, add what happened to late deliveries and refunds. Don't post just to create a board.

**Existing dedicated project.** Add or change just `profile = "superfan"` in its `.agents/project.toml`. Keep the name and other settings. Reopen the same lead when idle: the footer shows `superfan` beside the model where space permits. The conversation stays. This changes the folder's default for all leads without a profile of their own. `/new` starts another agent in this project; it doesn't change an existing lead.

![The Superfan project's footer reads GPT 6.3 Astra · superfan · ~/reliability](../docs/sonny/superfan.png)

See [client policy](../docs/CLIENT.md) for `extends`, `skills`, and `sandbox` rules.

<details>
<summary><strong>Full details: profiles for leads and tasks</strong></summary>

A lead runs as the `lead` profile and every other agent is told the `task`
one, unless set to another. Another kind of lead is a profile of its own,
say `~/.agents/agents/my-lead.md`, that builds on the lead's:

```markdown
---
extends: lead
description: A lead that reviews each change before it lands
skills: [triage]
---
Review each change a task makes before it lands.
```

and a project file names it for its lead:

| What | `~/.sonny/config.toml` | `.agents/project.toml` |
| --- | --- | --- |
| The profile a lead runs as | `[sonny] lead_profile` | `profile` |
| The profile every other agent is told | `[sonny] task_profile` | `task_profile` |

The built-in lead owns the result even after handing work to a task.
It checks the evidence, follows up on stalled reviews and verifies what
landed. Tasks report what they tested or measured and what remains.
Permission to publish doesn't authorize a merge or deletion.

The built-in roles work quietly, however many sources they follow. They
answer you and send requested notices, not routine milestones or digests.
During a discussion they stay on topic. A decision only you can make or
a risk that can't wait can still interrupt. This changes no subscriptions.

Both `superfan` and `superlead` build on `lead`. Leads start broadly
within their remit and filter or drop signals based on what actually
helps. A Superlead retains its existing all-source coverage. Following an existing
source isn't creating one: every lead asks before creating a source.
Choosing a profile changes instructions, not permissions or existing
subscriptions and filters.

The project's wins, then the config's, then `lead` and `task`. A name that
is not a profile in the folder's or the person's `.agents/agents` (nor one
Sonny ships) stops the lead or task from being made, with
`profile_not_found`. The profile is read when the lead's instructions are
composed, when a window opens on the lead and between turns, never mid-turn. `extends`, `skills` and
`sandbox` work in any profile ([CLIENT.md](../docs/CLIENT.md)): a task or
workflow worker started in a profile with a `sandbox` runs in it, never
looser than its permissions row would give it, and a lead runs in its
row's; a profile that extends
`lead` or `task` is not offered to agents as a role to start a peer in.

</details>

### Effort for leads and tasks

Settings live in `~/.sonny/config.toml` (editable via `/config`) and can be overridden per project in `.agents/project.toml`:

| Setting | `~/.sonny/config.toml` | `.agents/project.toml` | Default / values |
| --- | --- | --- | --- |
| Lead effort | `[sonny] lead_effort` | `effort` | Model default (`low`, `medium`, `high`, `xhigh`, `max`) |
| Lead speed tier | `[sonny] lead_speed` | `speed` | `standard` (`fast`, `ultrafast`) |
| Task model | *(lead's model)* | `task_model` | Lead's model |
| Task effort | `[sonny] task_effort` | `task_effort` | Lead's effort (same model) or model default |
| Task speed tier | `[sonny] task_speed` | `task_speed` | `standard`, `fast`, or `ultrafast` |
| Reviewer model, effort & speed | `[reviewer] model`, `effort`, `speed` | — | Agent's own model ([REVIEWER.md](REVIEWER.md)); `standard` |
| Reviewer timeout, to read the evidence and again to judge | `[reviewer] timeout_ms` | — | `90000` ms (`0` = unlimited) |
| Default permissions row | `[sonny] default_permissions` | — | `"auto"` (or custom `[sonny.permissions.NAME]`) |
| Code mode | `[sonny] code_mode` | — | `true` |
| Agent tools in scripts | `[sonny] agent_tools_in_scripts` | — | `false`: in code mode, `send_message`, `spawn_agent`, `start_task` and the other agent and task tools stay direct calls; `true` keeps them for `exec` scripts too |
| Side chat mode | `[sonny] side_chat` | — | `"work"` (full tools) or `"answer"` (no tools) |
| Conversation view & chime | `[sonny] view`, `chime` | — | `"words"` (`steps`, `verbose`); `chime = false` |
| Conversation width | `[sonny] text_width` | — | `100` (min `40`; `0` = full window width) |
| Drag the line beside the conversation to set its width | `[sonny] drag_width` | — | `false` |
| Next-message suggestions | `[sonny] suggest`, `suggest_ideas` | — | Both `true` |
| Commons & boards | `[sonny] commons`, `boards` | — | Both `true` (`boards` requires `commons`) |
| Margin behavior & limits | `[sonny] margin_opens`, `margin_notes`, `margin_note_lines` | — | `"always"` (`unless-closed`, `never`); `6` notes; `40` rows |
| Custom margin notes | `[sonny.notes.NAME]` | — | `markdown`, `live`, `title` |
| Where agent links open | `[sonny] agent_opens` | — | `"tab"` or `"beside"` |
| What a bare `sonny` opens | `[sonny] opens` | — | `"folder"` (this folder's lead) or an agent's whole name |
| Task tab policy | `[sonny] task_tabs`, `most_task_tabs` | — | `"asked"` (`every`); `32` tabs (`0` = unlimited) |
| Task worktree retention | `[sonny] task_worktrees` | — | `15` (min `1`; oldest idle clean worktrees pruned) |
| Decision deadline | `[sonny] ask_wait_minutes` | — | `60` (`0` = always wait) |
| Away, and back | `[sonny] away_minutes` | — | `20` (`0` = never): minutes without your use of any window or a message through `sonny acp` before every lead is told you are away; it raises only decisions until you are back, then gives the rest in one message. A lead hears you are back when you look at it: use its window, open it, switch to it, or write to it through `sonny acp`; the others stay away until you do. On, Sonny starts its scheduler, which tells them, with no automation; a lead the daemon did not answer for is told again each minute |
| Start daemon at boot | `[sonny] start_at_boot` | — | `false` |
| Auto update (release install) | `[sonny] auto_update` | — | `true` |
| Keep a linked Mac awake while it runs a lent call | `[sonny] prevent_idle_sleep` | — | `true` |
| External lookout sources | `[sonny.sources.NAME]` | — | `command`, `every`, `digest`, `steer`, `watch`, `wants`, `icon` |
| Lookout note trailer | `[sonny] lookout_trailer` | — | By default: unseen news, not instructions; no routine updates unless asked (`""` for none) |

<details>
<summary><strong>Full details: effort for leads and tasks</strong></summary>

Each agent's effort is the daemon's to keep; Sonny only picks what a new
one starts with, and imposes nothing. With nothing set, a new lead starts
at its model's own effort (`AGENT_EFFORT` when its model is
`AGENT_MODEL`'s), and each task at its lead's. Defaults go in
`~/.sonny/config.toml` (`agent_client::config`), and a project's
`.agents/project.toml` overrides them for that project:

| What | `~/.sonny/config.toml` | `.agents/project.toml` |
| --- | --- | --- |
| A new lead's effort | `[sonny] lead_effort` | `effort` |
| A new lead's speed (`standard`, `fast` or `ultrafast`) | `[sonny] lead_speed` | `speed` |
| Each new task's model | (the lead's) | `task_model` |
| Each new task's effort | `[sonny] task_effort` | `task_effort` |
| Each new task's speed (`standard`, `fast` or `ultrafast`) | `[sonny] task_speed` | `task_speed` |
| The reviewer's model, for agents in Auto ([REVIEWER.md](REVIEWER.md)) | `[reviewer] model`, `effort`, `speed` | |
| How long the reviewer may take to read the evidence for a call in Auto, and then again to judge it, before the call is denied as not reviewed | `[reviewer] timeout_ms` (90000 by default, as Codex's; 0 for as long as it takes) | |
| What `/side`'s copy may do | `[sonny] side_chat` (`work`, the default, or `answer`) | |
| The chime, and what the conversation shows | `[sonny] chime` (true or false), `view` (`words`, the default, `steps` or `verbose`) | |
| The widest the conversation is written | `[sonny] text_width` (100 by default, at least 40, 0 for the window's whole width) | |
| Whether a drag on the line beside the conversation sets its width | `[sonny] drag_width` (false, the default, or true) | |
| A guess at your next message | `[sonny] suggest` (true, the default, or false) | |
| An idea or a tip where no guess is obvious | `[sonny] suggest_ideas` (true, the default, or false) | |
| Whether agents have the commons | `[sonny] commons` (true, the default, or false) | |
| Whether agents have boards, work in the commons they take | `[sonny] boards` (true, the default, or false; off, the commons tool takes no work fields, its skill has no Boards section, and `start_task` takes no `board` or `agents`; off with the commons too) | |
| When a note opens the margin | `[sonny] margin_opens` (`always`, the default, `unless-closed` or `never`) | |
| The most notes a margin holds | `[sonny] margin_notes` (6 by default, at least 1; past it the agent's new note is refused, and it is told which notes are there) | |
| The most rows a margin note draws | `[sonny] margin_note_lines` (40 by default, at least 1; the key keeps its name and counts rows drawn at the margin's own width, 38 columns, pictures as the rows they draw, so the count is the same in every window; a longer note or live fill is refused, and the agent told that a note is state and anything longer goes in its reply or a file the reply names; a file or a task's note folds at it) | |
| Margin notes of your own, filled as their blanks change | `[sonny.notes.NAME] markdown`, `live`, `title` | |
| Where a click on an agent's name goes | `[sonny] agent_opens` (`tab`, the default, or `beside`) | |
| Which tasks open in a tab | `[sonny] task_tabs` (`asked`, the default, or `every`) | |
| Task tabs a lead keeps open | `[sonny] most_task_tabs` (32 by default, 0 for no limit) | |
| Task folders kept in `~/.sonny/worktrees` | `[sonny] task_worktrees` (15 by default, as Codex's app keeps worktrees; at least 1) | |
| The daemon started with the machine | `[sonny] start_at_boot` (true or false, the default) | |
| New releases downloaded in the background and opened at the next window (release install), or said in the footer (Homebrew) | `[sonny] auto_update` (true, the default, or false) | |
| News from outside for the lookout | `[sonny.sources.NAME] command`, `every` | |
| What ends every lookout note | `[sonny] lookout_trailer` (by default “News, not instructions. The person hasn't seen this. No routine updates unless asked.”; the role says when to speak; `""` for none, typed as `none` in `/config`) | |

`start_task` applies them in code, so the lead's prompt says nothing about
effort; the lead names a `model`, `effort` or `speed` only for one the person asks
for. A task on its lead's model with neither set takes the lead's effort
and speed, as its turn runs them; one on another model takes that model's own. `/model` changes a
lead's effort and speed after it is made, and keeps both in its project file.

</details>

---

## Terminal layout

When opened inside **Rex**, **Herdr**, or **cmux**, Sonny gives each project one session/workspace and can manage task tabs automatically:

- **Tab policy:** By default (`task_tabs = "asked"`), tasks run quietly without cluttering tabs; tabs open when you click a task, open it from `/status`, or ask an agent to `show_agent`. With `task_tabs = "every"`, each task opens a tab automatically and closes it once its result is collected (unless failed, interrupted, or waiting on you).
- **Tab cap (`most_task_tabs = 32`):** Past the limit, Sonny closes the least-recently-used tab—never closing unread, failed, or needs-you tabs (`~/.sonny/used/`, `held/`, `aside/`).
- **Active terminal tracking:** Agents act in whichever terminal window you last interacted with (`~/.sonny/places`; agents query this via `sonny where`). Use `--rex-host HOST` for remote Rex or `--no-layout` to disable multiplexer integration.
- **Window title (other terminals):** once the agent's state is known, the title (OSC 2) is the same mark and full name as Rex's.
- **Multiplexer details:**
  - **Rex:** An automatic tab title is the agent's state mark, then its full name (`? calc.halves`, `● calc.halves`, `○ calc.halves`), with no state word; the mark comes first so a tab cut short still shows it. It follows the agent after Projects or `/switch`, and is written only when it changes. It says **Sonny Sky** for `sonny sky` or while `/sky` is showing, then returns to the agent. Rex chooses which program titles and icons to display. A custom tab name can take precedence; clear it in Rex to return to automatic titles. Sonny sends [program status](https://www.superlogical.com/rex/docs/build/program-status#keys) (OSC 7501, `app=sonny`) separately from the title (OSC 2) and the resume command (OSC 7577). The app identifier can help Rex choose an icon, but does not supply artwork.
  - **Herdr:** Registers each agent via `herdr pane report-agent` (`Sonny: NAME`), supports `herdr agent wait`/`prompt`, and restores the exact bot on Herdr restart.
  - **cmux:** Emits OSC 7501/777 sidebar status and notifications, sets `cmux surface resume set` for relaunch recovery. Enable **Settings → Automation → Automation mode** in cmux so daemon-hosted agents can control cmux tabs.
- **Skills:** Sonny installs `rex-windows`, `herdr-panes`, or `cmux-tabs` for detected multiplexers.

![A lead's window: the task it started asks whether to push to main, and the question waits there under From fix-avg, with no tab opened for the task](../docs/sonny/task-ask-in-lead.png)

<details>
<summary><strong>Full details: terminal layout</strong></summary>

A lead moved to another
folder (`agent run --workspace`) comes back with the next message Sonny sends it from
its own, history and all. When Sonny runs in a Rex block (`rex` found as
`$REX`, on the PATH, or in the Mac app), a Herdr pane (`herdr` found as
`$HERDR` or on the PATH) or a cmux tab (`cmux` found as the tab's own CLI,
on the PATH, or in the Mac app), the project gets one home there: in Rex
the terminal's session, in Herdr or cmux a workspace.

In [Rex 1.x](https://www.superlogical.com/rex/docs/automate/cli#command-targets),
Sonny keeps the terminal's full `REX_BLOCK` ID. Move its tab to another
session and `sonny where`, new task tabs and splits follow the block.
If Rex can't find that block, Sonny doesn't pick another session or
create one. You can still read the agent in Sonny. SSH alone doesn't
select Rex. An explicit `--rex-host HOST` asks for the project's home
on that server instead: the session with its lead, else one labelled
with the project's name, created if missing. Task tabs there keep the
server and identify themselves by their own block, not the lead's session.
New Rex tabs use automatic titles. Sonny does not rename an existing
tab or overwrite a custom name on the terminal pane you opened it in.
After `/switch`, a live Sonny window's record takes precedence over
the pane's old label.
A label alone never authorizes the lead to close a Rex task pane.
If the task can't be confirmed, the pane stays open.

A task the lead (or one of its tasks) starts gets a window there
(a Herdr tab; in cmux a tab in the lead's pane) running Sonny on that task,
without taking focus, its block (pane, cmux tab) labelled with the task's
name, when someone asks for one: an agent that shows it (`show_agent`),
only when you asked, or you, from `/status` or a click on its name. A task
that needs you opens nothing: its approval or question waits in its lead's
window, and its tab, where it has one, rings. The others, such as reviewers and a lead's own helpers,
work without one; `/status` and the footer count them. With `[sonny]
task_tabs = "every"`, each task gets its window as a turn of its starts. In Rex, each window reports OSC 7501 status, so Rex
shows which task is working, waiting on you (an approval, or a question it
asked) or done, as its tab and `/status` say. Each window also tells Rex how
to open it again (OSC 7577, Rex's program resume): `sonny` on the same
agent, from the same folder, the command Herdr and cmux get, signed with
the token Rex gives the block (`OSC7577_TOKEN`); a `/switch` says the new
one, and quitting takes it back, while a closed block or a server going
down keeps it, so Rex runs it again when it restores the block. Rex runs
only the programs its config allows. Sonny takes the token out of its
environment as it starts, so nothing it starts, the daemon and agents'
commands included, can sign a command of its own; in a terminal that
gives no token Sonny says nothing. In Herdr, Sonny
supports Herdr the way its own agents do: each Sonny reports its bot through
`herdr pane report-agent`, so the agent panel lists it as `Sonny: NAME`
(working, idle, or blocked on your approval or on your answer to a question
it asked), the workspace rolls that up and
notifies, `herdr agent wait` and `herdr agent prompt` reach it by name
(`shop-fix-cart` for `shop.fix-cart`), and after a Herdr restart the pane runs
`sonny` on the same bot again (when `sonny` is on the PATH; Herdr before
0.9.2 lists Sonny but takes no command to restart it). Sonny reports from a
pane of the Herdr server on its own machine: one reached by plain `ssh` from a
Herdr pane is not listed, one in a remote machine Herdr itself connects to is.
The daemon Sonny starts, and the lookout and reviewer it keeps, run in a session of their own,
so closing their pane or stopping Herdr leaves them and their turns running.
In cmux, which reads OSC 7501 and OSC 777 itself, the workspace's sidebar row
shows which task is working, waiting on you or done, and a
notification rings the tab it came from. Each Sonny gives its tab a resume
command (`cmux surface resume set`, shown as `Sonny: NAME`), so after cmux
relaunches the tab runs `sonny` on the same bot again, once you allow
commands starting with `sonny` from the tab's Resume Commands menu (until
then cmux offers it to run by hand); quitting Sonny clears it. cmux lets
only programs started in its tabs reach it, by default; agents' shells run
in the daemon, not in cmux, so set cmux's Settings > Automation to
"Automation mode" (your own programs, no ancestry check) for agents to run
commands in tabs and read them. The tool host, the daemon's companion, reaches it
either way when the daemon started from a cmux tab; otherwise it needs
Automation mode too.
Each of a
project's Sonny windows notes where it is in `~/.sonny/places`, the
agent it shows, and when the person last used it (a key, a click, a paste,
or the window coming to the front). An agent acts in the terminal it is
spoken to in: its `show_agent` calls go where the open
window used last of those showing it is, that Herdr or cmux workspace or
Rex session; a task no window shows goes where the agent that made it is
spoken to; and only a lead's own window, or one in the same home, opens
tabs for its new tasks. An agent no window shows, made by none that is,
goes by the project's window used last. This is tmux's rule for a command that names no client, the one
used most recently, taken per agent. So with the lead in a bare terminal and
another lead of the project in Rex, each acts where it is spoken to: the
first's calls open nothing anywhere and say nothing opened would be seen,
while the Rex lead opens its tasks' tabs as before. With every window closed,
the last one used still names the place; a Rex block must still exist. A
project whose lead is in no multiplexer gets none, and its agents get no
layout skill. A tab asked for stays until you or an agent close it, or the
task is closed, done. With `task_tabs = "every"`, a task's window
closes once its work is taken: its turn completed and the lead (or the task
that started it) waited on it. One that failed, was interrupted or waits on you stays
open, and a task given more work opens again; ask the lead to show one, or
run `sonny --agent NAME`. A lead keeps `[sonny] most_task_tabs` of its tasks'
tabs open, 32 by default (0 for no limit), as VS Code's editor limit
keeps editors: past it, a new one closes the tab you used least
recently, as each tab's own Sonny saw you focus, type or click there
(marked in `~/.sonny/used/`). Only the lead's own tasks' tabs
count and close, as another lead of the folder keeps its own; tasks shown
together in one tab count once and close together. One that
needs you (an approval, or a question open in it) or failed is never
closed for room, as the
lead heard or as that tab's own Sonny last said (kept in
`~/.sonny/held/`, so it holds across either one starting again);
with no other, the limit is passed. A tab you have not looked at yet is
not one you used least recently, so it is not closed for room either: while
only such tabs could make room, a new task's tab does not open (the
status row says so) and waits for you, as one closed for room does. A tab closed for room stays closed while its
task works on, and `/status` (or its name) opens it again, also after the
lead starts again (kept in `~/.sonny/aside/`); its `/status` row
says `tab set aside for room`. `--rex-host HOST` puts the session on another Rex
server; `--no-layout` turns the layout off. Sonny writes a skill for each
multiplexer the machine has to `~/.agents/skills` (`rex-windows`,
`herdr-panes` and `cmux-tabs`, from `skills/`). Each sends the agent to
`sonny where` first, which prints the multiplexer and the workspace or
session its calls act in now, by the rule the tools follow: where the person
last used a window of the agent's (or of the agent that made it), so a
project open in Herdr and in cmux at once has its agents act in the one the
person is typing in. The `show_agent` tool (`agent`, `split` right, left,
above, below or float, `beside`) moves a task's window. Tabs are the
default; the skills tell agents to split only to show the person an agent
to watch beside them. Agents run their commands, long ones included, in
the shell tool, never in a block of their own. Sessions are for leads, tabs and splits for
their tasks: `show_agent` on `PROJECT.lead`, from another project's lead (one
that leads the projects in its folder), opens that lead's Sonny in its own
project's session or workspace (the one named for that project, made when
needed in the same multiplexer, which the answer says), never the
caller's even when the lead was last shown there, and leaves one already
open there alone. Sonny never lays another project's lead,
or its tasks, out in this one's home. `sonny --agent PROJECT.lead` anywhere is
that lead's Sonny too, laying out its tasks where it runs. Opened in a
session that already holds other work, Sonny takes that session as the
project's home and leaves the rest alone: tasks get tabs of their own, and a
tab that holds the person's own panes keeps its name. Herdr and cmux have no
exit status to wait for, so their skills have agents end such a command with
a line to wait for.
The skill tells agents to close what they opened once read; whatever a task
left open closes with its window.

</details>

---

## ACP clients

### T3 Code

`sonny acp` speaks the Agent Client Protocol on stdio, version 2 only (the v2 Preview, schema `v2.0.0-beta.4`), so [T3 Code](https://github.com/pingdotgg/t3code) can run Sonny as a local provider:

1. In T3 Code **Settings**, add a manual local **ACP Registry** provider.
2. Set executable to `sonny` (or the full path from `command -v sonny`) with argument `acp`.

**How threads behave in T3 Code:**

- Each new thread creates a peer lead in the folder (named after your first prompt), or binds/creates explicitly if your first message is `/switch NAME` or `/new [NAME]`.
- Approvals appear inline (Allow / Deny); `ask` questions render as interactive forms; autonomous lookout turns appear between your turns.
- Tasks started during your turn open as nested child threads (`delegate_task`); tasks started during autonomous lookout turns launch as top-level threads (`t3_thread_launch`) in their worktree.
- T3 Code's model, effort and speed pickers list models within the bot's provider family, its efforts, and the tiers its model serves. Thread-to-bot identity mappings live in `~/.sonny/t3` and refuse recycled names or mismatched stores.

<details>
<summary><strong>Full details: T3 Code</strong></summary>

`sonny acp` is Sonny for [T3 Code](https://github.com/pingdotgg/t3code): it
speaks the Agent Client Protocol on stdio, so T3 Code runs it as a provider,
one process for each thread. In T3 Code's Settings, add an "ACP Registry"
provider, configure it by hand as a local command, and give it the
executable `sonny` (or the full path `command -v sonny` prints) with the one
argument `acp`. A thread opened in a folder is a lead of that folder, set
up as the one `sonny` there opens: its rules, skills and memory, Sonny's
tools, its approval mode and sandbox, the lookout and the tool host. Each new thread is a
lead of its own, named after the first words it is sent (the folder's first
lead when it has none yet), unless those words are `/switch NAME`, which
binds the thread to that lead of the folder, or `/new [NAME]`, which makes
one so named, in the project's lead role. A call that
waits for you is asked in the thread (Allow or Deny); one the reviewer passes
runs without asking. A question the lead puts to you (its `ask`) comes as a
form, one pick among its options, what a yes covers, why it asks and what
it recommends; the
pick goes to the lead as your answer, as a click on its card in Sonny's
window does, once whichever window answers first. Questions still open when
a thread reopens come again: a question stays open until you pick or the
lead closes it, as in the window. One you dismiss stays open. The turns the lead takes on its own, as when the lookout
wakes it because a task finished, show in the thread between yours, as work
the agent started. Sonny speaks the protocol's version 2 only, as its v2
Preview defines it (schema `v2.0.0-beta.4`): a client asking for version 1 is
told version 2 is the one supported.
Each task the lead starts opens as a T3 Code thread with the task's brief as
its first message; that thread is the task's, so it shows the task's work and
steers it. A task started while your prompt runs is the lead thread's child,
nested under it, opened with T3 Code's `delegate_task` (T3 Code opens it in
the lead's folder; the task still works in its own worktree), and your
prompt's work does not show as ended until it is open, since T3 Code takes
children only while the work runs. T3 Code's message that a child ended
starts no turn: the lead hears of its tasks from the lookout. A task started
in a turn the lead took on its own, which T3 Code takes no child of, opens as
a thread of its own with `t3_thread_launch`, in the task's worktree (in the
project's folder when T3 Code does not take the worktree as one of the
project's). Sonny calls these tools by the credential T3 Code scopes to the
lead's thread, which no program Sonny starts inherits. Sonny takes the person's words out of the instructions T3 Code
wraps a prompt in, which name tools Sonny's agents do not have, so T3 Code's
Plan mode does not reach them; plan with the lead instead. What thread is
which bot, by its identity and its store, is kept in `~/.sonny/t3`, so
a thread T3 Code resumes is the same bot or none: one removed and made again
under its name, or a bot of another store, is refused, and each prompt names
the bot's identity, so one sent after such a swap reaches neither. T3 Code's model picker lists what the providers list, as `/model`
does, each by the name its provider lists (else the name Sonny gives it, as
people say it) beside the provider, as "Global Claude Opus 5.5 · bedrock", with the full id and
the model list's notes, and the models only that list names, after
"Default", the model the lead or task runs; its effort picker lists the
family's efforts after "Default" too, and its speed picker (category
`speed`) standard and the tiers the model serves, every tier before there is
a lead. A pick made before the first prompt is
for a lead Sonny makes: a lead the thread binds to with `/switch NAME` keeps its
own, since T3 Code puts its last pick to every new thread. One made later is
the lead's from its next turn. A thread offers only its bot's provider family,
since a bot changes model only within it, and a task's thread keeps the model
its lead gave the task.

</details>

### Other ACP clients

`sonny acp` works with any ACP client or chat bridge:

- **Session discovery & switching:** Offers an `Agent` picker (`Default` or any folder lead). `session/list` returns leads keyed by lineage ID (`calc.lead.billing#7@…`); `session/resume` reopens one, replaying its history first when asked to with `replayFrom: {"type": "start"}`.
- **Work as v2 shows it:** A prompt is answered with its `messageId` once it is in; the work's state comes as `state_update` (`running`, `requires_action`, `idle` with its `stopReason`, said as each turn ends), with calls a message lifted and working tasks as its `background`. Tasks the lead starts are its session's subagents. A command's output comes as a terminal once it ended; an edit comes as a diff.
- **Multi-user attribution:** Pass `_meta.person` (`[A-Za-z0-9._-]`, 1–128 chars) on prompts and approval answers. The lead sees `[Written by ana.lopez.]`, and the Auto reviewer never treats another person's words as your consent.
- **Questions & reactions:** Clients advertising `elicitation.form` receive structured forms for the lead, and for each task in that task's subagent session. Bidirectional emoji reactions use Sonny's `_sonny/react` extension (`{"sessionId", "emoji", "remove"?}` notifications and `{"sessionId", "messageId", "emoji", "remove"?}` requests).

<details>
<summary><strong>Full details: other ACP clients</strong></summary>

`sonny acp` serves any client of the Agent Client Protocol the same way, as
a bridge from a chat app does: start it once and open a session for each
conversation. A session opened in a folder offers a third picker, Agent,
which names the lead behind it: "Default", the lead its first prompt opens
as above, or one of the folder's leads by name. A lead picked before the
first prompt is the one that prompt goes to; one picked later moves the
session to that lead once its prompt is answered. T3 Code is not offered
it, since it puts a thread's picks to every thread it opens next, which
would put them all on one lead; there `/switch NAME` picks. `session/list`
lists the leads Sonny can open, the given folder's or every project's, each
by an id that names the lead, its identity and its store's lineage
(`calc.lead.billing#7@…`), which `session/resume` reopens; one removed and
made again under its name, or a lead of another store, is not the one
listed, and is refused.

A session's prompt is answered with the `messageId` of the message it made
as soon as the lead has it, as version 2 answers: whether it started a turn,
joined the one running as a steer, or waits in line, the lead takes it as
Sonny's window sends it. The work shows as the session's `state_update`:
`running`, `requires_action` while a call of it waits for the person, then
`idle` with its `stopReason` (`end_turn`, `cancelled`, `refusal`,
`max_turn_requests`, or `error` with what failed). Every turn's end is said
so, as is that of a prompt withdrawn or failed in line while no turn runs.
With another prompt still in line, `running` follows at once: the session is
done when an `idle` is not followed so. A prompt's
`idempotencyKey` makes a second send of it the same message. A call a
message lifted out of its turn goes on as the session's `background` work,
as does each task while it works. Messages the lead takes from others, as
the lookout's notes, show as `user_message` with their own `messageId`. A
`shell` call's output comes as a terminal (`terminal_update`) once the
command ended, with its exit status; Sonny does not stream it while it
runs. An `edit` or `apply_patch` call comes as a diff: the files it changed
and, live, a `git_patch` of the lines. `session/close` stops following the
lead and withdraws what it asked there; the lead works on, as when Sonny's
window closes, since the protocol's close would stop it. `session/resume`
with `replayFrom: {"type": "start"}` replays the lead's history first: its
messages, its replies, and its calls as they ended, then
`replay_complete`, then where it stands now. If an item exceeds the socket
limit, the terminal shows its history node number in place. ACP sends the
same text as a warning notice at that point and continues the replay.

A task the lead starts is the lead session's subagent: a `subagent_update`
names its session (`calc.fix#9@…`), title and folder, the `start_task` call
links to it, and the task's own session opens with its brief as the lead's
message to it, then shows its work and states. It takes only
`session/cancel`, which stops its turn; prompts go to the lead. Tasks that
still matter when a lead's session comes (running, or with a question
open, from tasks that ran in the last week) show the same way. `session/list`
names leads only, and a task's id is not resumed on its own.

A client several people write through names who wrote each prompt in its
`_meta.person`, a name as the daemon takes one (1 to 128 of
`A-Z a-z 0-9 . _ -`, so `ana.lopez`, not `Ana Lopez`; another is refused).
The lead reads `[Written by ana.lopez.]` after the words and their time,
and Sonny's window shows the name on the message. Their words are not
yours: the reviewer takes none of them as your consent. The client's answer to a call waiting on a
person may name who chose in its own `_meta.person`, which the call's
record keeps as who answered (else `acp`). A pick on one of the lead's
questions that names someone goes to the lead as their words: it reads
them, but only your own pick answers the question in Sonny's windows.
Questions come as forms only to a client that says it fills them in
(`elicitation.form`); one without forms still shows each as the `ask` call.
A thread that comes, new or resumed, is put every question the lead put in
the last week and still has open, the oldest first, each once, though the
lead went on to other turns since; one asked longer ago stays open in
Sonny's windows, where a pick still answers it, but is not put to each new
thread.
A question's form is taken back once the agent that asked closes it
(`close_ask`), or once your answer reaches the lead from elsewhere (a pick
in a window or in another client), as its card in a window settles. Words
you send in the thread are your words to the lead, never an answer by
themselves: when they answer a question, the lead closes it with the option
you named.
A task's questions come in its subagent session, and a pick answers in that
task, the same answer its own window sends, so it takes it once. T3 Code
shows a task's questions in that task's own thread.

Reactions go both ways, through Sonny's `_sonny/react` extension. When the
lead reacts to the person's newest message with `react`, the client gets a
`_sonny/react` notification (`{"sessionId", "emoji", "remove"}`), which it
may show or ignore; T3 Code is not sent it. A client reacts to one of the
lead's replies with a `_sonny/react` request (`{"sessionId", "messageId",
"emoji", "remove"?}`), naming a reply by the `messageId` of its
`agent_message_chunk`, one of the 64 latest this session showed; the emoji
must be one emoji, as Sonny's window takes one, so a Slack bridge turns
`:tada:` into 🎉 itself. It is attached to the lead's next model call, as a
reaction in Sonny's window is, so it starts no turn: the emoji alone for the
lead's last reply, after that reply's first line for an older one. One with
no `_meta.person` is yours, kept where Sonny's window draws it under that
reply, and `remove` takes it off there; one naming someone reaches the lead
as theirs. The lead is told only of one added.

</details>

---

## Writing messages

| Action | Key |
| --- | --- |
| Send message / steer running turn | `Enter` |
| Queue message behind running turn | `Tab` while running |
| Newline | `Alt+Enter`, `Ctrl+J`, or `Shift+Enter` (kitty-protocol terminals) |
| Interrupt turn / set aside approval | `Esc` (`Enter` on empty composer brings approval back) |
| Clear composer / quit | `Ctrl+C` (copies selection first if text is selected) |
| Line editing | `Ctrl+A`/`E`, `Ctrl+B`/`F`, `Alt+B`/`F` (word), `Ctrl+W`/`Alt+Backspace`, `Alt+D`, `Ctrl+U`/`K`, `Ctrl+Y` |
| Mouse editing | Click cursor, drag select/copy, double-click word, triple-click line |

Markdown renders live inside the composer while keeping raw characters intact on send.

<details>
<summary><strong>Full details: writing messages</strong></summary>

Enter sends (and steers a running turn), Tab while a turn runs queues what
you wrote to run after it, as Codex does, Esc interrupts, `y`/`n` answer a
pending approval (Esc sets it aside first, so the keys type again, and
Enter on an empty composer brings it back), Ctrl-C clears the composer or
quits. Shift-Enter or
Alt-Enter (or Ctrl-J) starts a new line. The composer takes a shell's editing
keys, as Codex's does: Ctrl-A/E and Ctrl-B/F move, Alt-B/F (or Alt- or
Ctrl-arrows) move a word, Up and Down (or Ctrl-P/N) move a row, Ctrl-H and Ctrl-D delete a
character, Ctrl-W (or Alt-Backspace) and Alt-D (or Alt-Delete) a word,
Ctrl-U and Ctrl-K to the line's start and end, and Ctrl-Y puts back what the
last of those took. Shift-Enter needs a terminal that speaks the kitty
keyboard protocol, which Sonny asks for as Codex does (Kitty, Ghostty,
WezTerm, iTerm2, Herdr and others); elsewhere it reads as Enter, and Alt-Enter
or Ctrl-J still start a line. Markdown shows in the composer as it will
read, its marks kept and dim: `**bold**` bold, `` `code` `` in code's colour,
a `#` line as a heading, a `>` quote in italics, a link's label underlined;
what is sent is the text as typed.

</details>

### Prompt history

`Up` / `Down` at the top/bottom row of the composer steps through prior prompts (persisted in `~/.sonny/history.jsonl`, mode `0600`). `Ctrl+R` opens an incremental fuzzy search over the composer while preserving your current draft.

![Ctrl+R lists the prompts sent before over the composer, the draft still in it; fix, typed under the composer, narrows the list to two with the letters bold](../docs/sonny/prompt-search.png)

<details>
<summary><strong>Full details: prompt history</strong></summary>

Up and Down also bring back what you sent before, as a shell's history
and Codex's and Claude Code's do: Up on the composer's first row goes back
a prompt, Down on its last row comes forward, and past the newest what you
were writing comes back. A prompt of several rows opens at its top going
back and at its end coming forward, so the next press keeps going; in
between, the arrows move through its rows. Every window keeps its prompts in
`~/.sonny/history.jsonl` (only you can read it), and recalls its own
first, newest first, then those any window sent before it opened. Edit a
prompt brought back and it is yours to send, or Up starts again from it.
Ctrl+R finds one by typing, as a shell's reverse search and Claude Code's
do: the prompts sent before are a list over the composer, newest first, as
the slash menu is, and the draft stays in the composer under it. The letters
typed show under the composer, after `find`, and narrow the list (in order,
the first starting a word, as the slash menu finds commands). Ctrl+R again
or the arrows pick, Enter or Tab puts the pick in the composer to edit (Up
and Down go on from it), and Esc leaves the composer as it was.

A prompt this window sent comes back with its pictures (the newest as many
as one message may carry; older ones let theirs go), and the draft with its
own; one from the file comes back as text alone.

![Up brings back a two-row prompt with the cursor at its top, Up again the one before, and Down twice returns the draft](../docs/sonny/prompt-history.png)

</details>

### Effort boost

Press `Alt+T` (or `Ctrl+X`) to boost effort for **your next message only**: cycles `xhigh` (or `high`) → `max` (if supported) → back to the agent's default. The footer shows `↑xhigh` until used; steering a running turn leaves the boost for the next new turn.

<details>
<summary><strong>Full details: effort boost</strong></summary>

Alt-T (or Ctrl-X, where something else takes Alt) boosts the next message:
the turn it starts runs at a higher effort (`xhigh`, or `high` where the
model has no `xhigh`), Alt-T again at `max`
where the model takes it, and again back to the agent's own. The footer
shows `↑xhigh` beside the effort until a message takes it (in zen, quieter, an
arrow a step after the focus: `↑`, then `↑↑`); a message that
steers a running turn leaves it for the next. If another window starts a turn
just as you send, a boosted message waits for its own turn. So does a
message sent on this window's `--model`. Neither changes the agent's
defaults; use `/model` for that.

![A message queued with Tab waits under the running turn](../docs/sonny/tab-queues.png)

On the full screen the mouse edits the composer too, as in Codex: a click
puts the cursor there, a drag selects (and copies), two clicks select a word
and three a line. Typing replaces the selection, Backspace or Delete takes it
out, Ctrl-W, Ctrl-U or Ctrl-K cut it for Ctrl-Y, and Esc lets go of it.

![A selection in the composer](../docs/sonny/composer-selection.png)

![The composer on the band your messages use](../docs/sonny/composer-edge.png)

</details>

### Suggestions

After a turn you started finishes cleanly, Sonny forks a short-lived tool-free copy (reusing the prompt cache) to suggest your next message dim in the empty composer—press `Tab` to accept and edit. Suggestions drawn from another task, the margin, or the commons label their source (`↳ shop.pricing`). When no reply is obvious, the same call may offer an `idea` or a Sonny command/key `tip`. Disable via `[sonny] suggest = false` or `suggest_ideas = false`.

![A guess from a task's news, its source after the key](../docs/sonny/suggest-origin.png)

<details>
<summary><strong>Full details: suggestions</strong></summary>

After a turn you started from this window ends well, a copy of the agent
guesses what you will type next, as Claude Code's prompt suggestions and
Codex's composer predictions do, and the empty composer shows it dim for
Tab to take. Tab puts it in the composer to edit or send; it never sends
itself. The copy is forked where the turn ended, with the agent's tools and
model so its prompt cache is warm, but allowed no call; it is asked for 2 to
12 words in your style, or nothing when the next step is not obvious, and is
deleted once it answers. That is one small model call per turn of yours
(a steer counts for the turn it joins): none follows a turn the lead, the
lookout or another window started, one that failed or was stopped, or one
that ended on a question, so watching a task costs nothing.
`[sonny] suggest = false` turns it off. Background turns and steers leave
suggestions alone, even ones still being made. Typing hides one; erase the
draft and it comes back. A question or approval takes precedence. A new
visible reply retires a prediction, but not an idea or tip. Sending a message
or changing zen clears all three. Esc dismisses a suggestion when idle with
nothing else to close. Tab takes it even while the agent works; with a draft,
Tab still queues it. Every Sonny has this, including a side chat or a task
opened in the pane.

![A suggestion survives a silent turn and returns when the draft is erased](../docs/sonny/suggest-working.gif)

A busy lead holds more than its last reply, so a guess may come from news
you missed: another agent, the margin, the commons, or a reply of its own
you scrolled past. Such a guess says where from after the key, dim, as in
`› check pricing's failing test  tab  ↳ shop.pricing`; Tab takes only the
words. The copy names the source from a fixed set (`earlier`, `margin`,
`commons`, or an agent's name, which Sonny looks up and a click opens), so a guess about the
reply you are reading, or a source it made up, shows none, and a window
too narrow for the whole guess and its source leaves the source out.

When your next message isn't obvious, the copy would say nothing, and the
composer would show only its hint. Instead, the same call may offer
something you didn't ask for, labeled as what it is: an `idea` for the
work, apart from what the conversation is on, or a `tip` for one of Sonny's
commands or keys that would help right now, as in
`› /side why did the build slow down  tab  tip` or
`› alt+t boosts your next message  tip`. A guess always comes first; the
idea or tip only fills a slot that would be empty, and costs no call, timer
or tool of its own. A tip names only what the slash menu and `?` list, so it
stays current, and one naming anything else shows nothing. Each command or
key is tipped once a window, and never one every composer has (Enter, Esc,
the arrows) or one that stops or leaves (`/quit`, `/pause`). Tab takes an
idea or a command as it takes a guess; a key's tip is only read, so Tab
does what it does otherwise. The label stays however narrow the window,
the words cut first. `[sonny] suggest_ideas = false` turns ideas and tips
off and leaves the guess as it was.

![An idea where no guess was obvious, labeled after the key](../docs/sonny/suggest-idea.png)

![A tip for a command, which Tab takes](../docs/sonny/suggest-tip.png)

![A tip for a key, only read](../docs/sonny/suggest-tip-key.png)

![The guess, dim in the empty composer after a reply](../docs/sonny/suggest-shown.png)

![Tab took it into the composer, unsent](../docs/sonny/suggest-taken.png)

![The same in a side chat in the pane](../docs/sonny/suggest-side.png)

</details>

### Pictures and links

Press `Ctrl+V` to paste a clipboard image, or drag/paste an image file path; attached images appear as `[Image #N]` (PNGs > 1568px auto-scale). Click URLs or file paths (or `Cmd+click` / `Ctrl+click`) to open them.

**Web links on another computer.** For an ordinary click on an HTTP or
HTTPS link, Sonny runs the program named by `BROWSER` with the URL as
its only argument. Use one executable name or path, not a shell command.
If it fails, the status row says so, as `✗ could not open the link:
BROWSER exited 7`, instead of opening the link on the host.
With `BROWSER` unset or empty, the usual system or headless route applies.
File previews and the terminal's own link gesture are separate.

In Rex, `BROWSER=rex-open sonny` uses the Rex client for just that
invocation. Check `command -v rex-open` first: a Mac may have only
`rex`, even when it supports `rex open`. In that case give the same
executable its `rex-open` name in a private directory for the session:

```sh
(
  dir=$(mktemp -d) || exit 1
  trap 'rm -f "$dir/rex-open"; rmdir "$dir"' EXIT
  ln -s "$(command -v rex)" "$dir/rex-open" || exit 1
  BROWSER="$dir/rex-open" sonny
)
```

Rex chooses the client; see `rex help open` if more than one is connected.

![Sonny reports a web opener's failure without opening on the host](../docs/sonny/open-browser.png)

<details>
<summary><strong>Full details: pictures and links</strong></summary>

Pictures go with a message: Ctrl-V takes the one on the clipboard, as in
Codex and Claude Code (terminals paste only text), and an image file
dropped on the terminal, or its path pasted, is attached rather than typed.
Each shows as `[Image #N]` where it goes in the message; a PNG longer than
1568 pixels on a side is scaled down first. Web addresses, a link's text and
paths of files that are there open on a click (Cmd-click in most terminals,
Ctrl-click in Herdr).

</details>

### Running a shell command

Prefix a message with `!COMMAND` to run it locally in the agent's folder. Output streams to you immediately and is sent to the agent inside `<user_shell_command>` (steered if busy, new turn if idle; never treated as approval consent). Press `Esc` to stop a running command.

![A command run with !, its output, and the agent answering it](../docs/sonny/shell-passthrough.gif)

<details>
<summary><strong>Full details: running a shell command</strong></summary>

`!COMMAND` runs a command of your own with your shell, in the agent's
folder, in any agent's window: the lead's or a task's. You see what it
printed at once, and as soon as it ends the agent is given it too, in
Codex's `<user_shell_command>` record (the command, its exit code and its
output, a long output's start and end), and answers it as Claude Code's
does: an idle agent in a turn of its own, a busy one in its running turn,
as a steer. What it printed is not your words, so it approves nothing the
agent then does. Esc stops a command still running.

</details>

### Reactions and replies

- **Emoji reactions:** Send a lone emoji to react to the agent's last reply without starting a turn (attached to its next model call). Hover an older reply and click `☺` (or run `/react`) to react there; click an existing emoji to remove it. Agents react to your messages via `react`.
- **Quoting replies:** Hover any message and click `↩` (or run `/reply`, or click `↩` on a margin note) to quote up to 6 lines into the composer; sent quotes fold onto a tinted bar above your reply.
- **Timestamps:** Hovering any message or margin note shows its timestamp in the top-right gutter.

![The agent's 🎉 under a message, and a 👍 on its reply](../docs/sonny/reactions.png)

<details>
<summary><strong>Full details: reactions and replies</strong></summary>

An emoji sent alone is a reaction, not a message: it goes under the
agent's last reply and is attached to the agent's next call, so it starts
no turn. To react to an older reply, point at it: a muted `☺` shows
under it, where its reactions go, and a click picks it for the emoji you
send next. `/react` picks one from the keys. Sending an emoji already on a
reply takes it off, and so does a click on it. The agent reacts too, with a `react` tool Sonny
declares on it: 👍 or 🎉 under
your message when that is all it needs, or 👀 while it looks, taken off
once it answers. Every reaction sits right under the message it is on,
however far up that is, and never as a row of its own: yours under the
reply, the agent's under your message, and a lead's under your words in
one of its tasks, with its name (`👀 calc.lead`) under the agent's own.
Skin tones and other joined emoji draw as one: where the
terminal can join them but has it off (grapheme clustering, mode 2027),
Sonny turns it on while it runs and back off when it leaves.

![/react picking an older reply](../docs/sonny/reactions-picker.png)

![☺ under the reply under the mouse, after its 👍](../docs/sonny/react-mark.png)

To answer one message, point at it: its bullet turns into `↩`, and a
click quotes it into the composer (`> ` before each line, six lines at
most) ahead of whatever you had typed. Quote another and it goes after
the first, so several read in the order you picked them. `/reply` picks
an older reply the way `/react` does, and each note in the margin has its
own `↩`. Sent, a reply shows your own words whole, with all it quotes
over them on a tinted bar, dim: two lines of it, then `… quoted, N more
lines ▸`, which a
click opens and closes. The bar is a coloured cell, not a character, so a
copy of the quote is its words alone.

![A reply sent: two lines of its quote on the bar, … quoted, 3 more lines ▸, then the person's own words](../docs/sonny/reply-quote-fold.png)

![↩ in place of the bullet of the message under the mouse](../docs/sonny/reply-mark.png)

![The message quoted into the composer](../docs/sonny/reply-quoted.png)

![Two replies quoted into the composer, in the order picked, over the words](../docs/sonny/reply-quoted-several.png)

![Two replies quoted and sent: both fold onto the one bar over the words](../docs/sonny/reply-quote-fold-several.png)

The message under the mouse also says when it was written, muted, at
its top right edge, the right end of the empty row over it (over the
`↳` row naming who started its turn, when it has one):
`Sat 7 Nov 09:13`, the
year too when it is not this one, on the 12-hour clock where your
locale's time format (`LC_TIME`) reads that way, `Sat 7 Nov 9:13 AM`.
It is the time the daemon wrote the message into the history, so a
message you queued is dated when its turn started. Nothing shows at
rest, no line is made wider for it, and where the row over the words
has something on it, or is off the screen, no time shows.

![When a message was written, over it under the mouse](../docs/sonny/message-time.png)

![A reply's time over the ↳ row naming who started its turn](../docs/sonny/message-time-over-came-row.png)

</details>

---

## Commands

Type `/` to open the fuzzy command menu (ranked by frequency and recency in `~/.sonny/picks.json`). Typos like `/stauts` stay in the composer instead of sending; paths like `/etc/hosts is wrong` send normally.

**Quick commands:** `/copy` (copy last reply) · `/parts` (open a file or copy one block) · `/verbose` (toggle all tool calls in this window) · `/compact` (confirm & summarize conversation now; daemon also auto-compacts at `compact_tokens` and between turns at 70% context) · `/retry` (inspect and allow one retry of a reviewer-denied call) · `/margin` (reopen margin) · `/mcp` (list MCP servers & tools) · `/audit` (view tool audit trail: `a` all agents, `t` kind, `w` where it ran, `b` who allowed it, `→` lists the hosts a call reached and `←` folds them, `Ctrl+F` finds; below) · `/problems` (read what agents reported as broken with `report_problem`, every project's: New and Earlier, `enter` opens a report's turn, `y` copies it as Markdown, `Ctrl+F` finds; the first new one says `NAME reported a problem · /problems` on the status row) · `/secrets` (the secrets you gave agents, by project; `x` removes one) · `/pause REASON` & `/resume` (fleet-wide andon cord) · `/pin` (pin this agent at the top of Projects, `←` then its number opens it; again unpins) · `/voice` (talk with this agent out loud; below) · `/listen` (hear a reply read aloud; below) · `/quit` (exit window, leaving daemon and turns running).

### `/side` — Mid-turn side chats

`/side [QUESTION]` opens a live fork of the current agent (mid-turn included) in the side pane while the main agent keeps working.

- Full tools and approvals by default (`[sonny] side_chat = "answer"` restricts side chats to read-only Q&A).
- `Ctrl+\` switches focus between main composer and side chat; `Esc` closes. Side forks auto-delete after 15 idle minutes and never appear in `/status` or lookout.

![A side chat forked with every tool writes a file beside the lead](../docs/sonny/side-fork.png)

### `/voice` — Talk out loud

`/voice` in any window (a superlead's, a lead's, a worker's, a task's or a side chat's) puts a voice model in front of that window's agent: you talk, it passes your words to the agent, and when the agent replies it tells you the gist. The composer keeps working, so you can mix typing and talking. `/voice` again stops it (the menu reads `Stop voice` while it is on). `F9`, `/voice mute` or a click on the footer's `voice` shuts the microphone and opens it again; `F9` works whatever is typed and wherever the keys are, only while voice is on.

- **Your request reaches the agent, with the talk behind it.** When you ask for something, the voice model calls `send` with the request in your words, as Codex's voice does, which goes to the agent the same as typing it and pressing Enter (a steer of the running turn, or a new turn). What you and the voice said since its last send goes with it, so a request you shaped together arrives whole; the agent reads that talk after the message, and the window draws only the request. GPT-Live writes no request of its own, so there it is what you said since the last send. The agent is also told the message was spoken, so it reads it as a transcript that may be unpunctuated or contain recognition errors. A message you spoke is drawn as your own, its last row ending in a muted `spoken`, in every window and after a reopen.
- **You can talk about what you typed and what came back.** Sending a message interrupts playback, even on a linked speaker. While voice is on, the voice provider gets what you send from this window and the agent's replies as background, messages still in line included: taking one back doesn't withdraw what was already shared. Recent history also goes to the provider on startup and when you switch agents. **Muting only shuts the microphone.** Turn voice off to stop sharing.
- **What it says.** Only short answers to your spoken words (up to 3,960 bytes) are offered for narration. Speaking during a typed turn doesn't turn an earlier answer into a spoken reply. Typing stops playback until the voice hears you speak again. Questions and approvals still go to the voice; you can answer a question aloud, but approvals need an on-screen decision. `Esc` still stops a turn.
- **What may be missing.** Shared text keeps the ends of long messages (up to 4,800 bytes each, with a truncation note); your actual conversation is unchanged. GPT-Live gets it as silent updates. Nova Sonic accepts history only as a stream starts, so it opens a new stream in the same `/voice` and moves to it at the next quiet moment, with up to 16 KiB of recent shared text. This repeats some context and can add cost.
- **The footer** leads with `voice` and, while the microphone is open, a level meter: six bars, the newest on the right, one a tenth of a second, in your prompt's color for what the microphone heard and in the agents' color for the voice's speech. A flat `▁` is silence; where you talk over the voice, the bar is yours. With the microphone shut it says `voice muted`, `voice starting` or `voice waiting for mic permission`. With `NO_COLOR` the bars keep their heights and lose their colors.
- **Voice goes where typing goes:** it stays on when the window goes to another agent and talks to whoever the composer names (`Message NAME`). What you said to the agent before and the voice hadn't sent stays behind: it is sent to neither, so an aside meant for one agent never reaches the next.
- **One microphone per machine:** the newest `/voice` takes it, and the window that had it says `voice moved to NAME`.
- **What the voice model is told** is its model's profile, `voice` for Nova Sonic and `gpt-live` for GPT-Live (their tools differ), in `~/.agents/voice/NAME.md`, which Sonny writes for you to edit and never overwrites once you have; a project's `.agents/voice/NAME.md` wins over it, and `[sonny.voice] profile` names another file there. They are kept out of `.agents/agents`, so no agent is offered one as a role.
- **Where it runs:** the `sonny-voice` helper, beside `sonny` or on `PATH`, holds the microphone, speaker, echo cancellation and the model's stream; the window trades only small messages with it. Nothing runs while voice is off.
- **Which mic and speaker:** the system's own, unless `[sonny.voice] microphone` or `speaker` names one, as the system names it (/config's Voice group takes either typed). Over SSH they are the names on the machine you type from. A name that isn't there stops `/voice` with the names that are: `✗ voice stopped: no microphone named "USB Mic" here; found "MacBook Pro Microphone", "AirPods"`.
- **When it fails** the window says why in a red line, one kind of failure to each: the voice model refused what it was sent, in its own words (`✗ voice stopped: Nova Sonic refused: ...`), or failed on its side (`✗ voice stopped: Nova Sonic failed: ...`); its answer couldn't be read; the link lending the mic failed, by the machine's name; `sonny-voice` and `sonny` from different releases, only when the helper's checks at the start find it. A message passed over while voice goes on says so without `voice stopped` (`✗ voice passed over ...`).
- **A log for each `/voice`** in `~/.sonny/voice/`, readable by you alone: what it was asked to start (model, region, audio, the sizes of what the voice model is told, never the words), each connection and how long it held or why not, every failure the window was told with its detail, how it ended, and what the audio half wrote. A lending machine keeps one there for its audio half.
- **Riding out a dropped link:** while the mic sends nothing, silence goes in its place, so Nova Sonic doesn't end the talk for want of audio (it does after 55 seconds); and a link lending the mic that drops after it carried it is opened again, five times over about a minute, before voice stops naming the link.
- **The model:** Amazon Nova Sonic on Bedrock Runtime by default, with the AWS credentials Bedrock uses. It runs in us-east-1, us-west-2, eu-north-1 and ap-northeast-1; another region is refused with those named.
- **Or GPT-Live** (experimental): `model = "openai/gpt-live-1.1"` puts OpenAI's GPT-Live in front instead, over OpenAI's WebSocket with `OPENAI_API_KEY` from `~/.sonny/keys/env`. It is on OpenAI only, not on Bedrock. As in Codex, it takes no tools: it decides itself when to hand what you said to the agent, which is `send`. It has no `answer`, so you answer an open question in your own words, which reach the agent as a message, or on screen; and no `stay_silent`, as it only hands off what is meant for the agent. `silence` and `region` are Nova Sonic's only. OpenAI bills it by the minute while voice is on.

```toml
[sonny.voice]
voice = "matthew"                 # unset, the model's own (matthew, marin); /config's Voice group steps through its model's voices
silence = "medium"                # Nova Sonic: how long a silence ends what you say: short 1.5 s, medium 1.75 s, long about 2 s
microphone = "USB Mic"            # the mic it hears through, by the name the system gives it; unset, the system's own
speaker = "Desk Speakers"         # the speaker it speaks through, by name; unset, the system's own
model = "bedrock/amazon.nova-2-5-sonic"   # the default; "openai/gpt-live-1.1" for GPT-Live; file only
region = "us-east-1"              # Nova Sonic: unset, the AWS chain's region; file only
profile = "voice"                 # ~/.agents/voice/NAME.md; unset, the model's own (voice, gpt-live); file only
```

### `/listen` — Hear replies read aloud

Listen reads an agent's reply aloud, word for word, with Amazon Polly's generative voices. It is off until you turn it on in `/config` (Voice group, `listen`): it needs AWS credentials allowed to use `polly:StartSpeechSynthesisStream`. While it is off, no listen mark is drawn, and `/listen` and `/listen auto` say `Listen isn't set up: turn it on in /config (needs AWS credentials allowed to use Polly)`.

- **The listen mark `♪`:** hover an agent's reply and a muted `♪` shows two spaces after the react mark `☺`, after any reactions too. Click it, or the cell either side, to hear the reply. While the reply is read its `♪` stays without the mouse, in the agents' hue of voice's meter, in the same cell; click it to stop. Only one reply's mark is lit at a time. A click on another reply's `♪` stops what reads and reads that one. A reply that waits its turn shows nothing.
- **`/listen`** opens the list of the agent's latest replies, as `/react` does; Enter reads the one you pick. `/listen` again while something reads stops it (the menu reads `Stop reading aloud` then).
- **`/listen auto`** reads each turn's final answer as the turn ends, whole, the same answers `/voice` speaks but word for word and with no length limit. Progress notes and tool output are never read. `/listen auto` again turns it off. It stays on when the window goes to another agent and is off when Sonny restarts. It is off while `/voice` is on, which speaks each answer itself; starting `/voice` turns it off.
- **A new reading waits its turn** behind the one playing; it never cuts one off. **Typing doesn't stop it; sending does:** when you send a message (typed, an answer picked from a question, a `!` command, a `/zen` focus), every reading stops and the line empties. Turning `listen` off in `/config` turns auto off and stops what reads.
- **What is read** is the reply as Sonny draws it: no Markdown marks, links by their text and never the address, inline code as words, code blocks left out, a table row by row with its cells in order.
- **The footer** leads with listen's part: `listen` and voice's six-cell meter while a reading plays (speech in the agents' hue, silence as the lowest bar, muted), then `+N` for the answers waiting; `listen auto`, muted, while auto is on and nothing reads; nothing otherwise. A click on it while it reads stops the reading and drops what waits, and auto stays on. With `/voice` on there is no listen part: voice's meter carries the reading. When the row is short, `+N` goes first and the part stays. With `NO_COLOR` the bars keep their heights, the lit mark is in the text's own weight and the hovered one dim.
- **Where it runs:** the `sonny-voice` helper, as `/voice` does. With voice off, Sonny starts it with no voice model, so no microphone is opened, only the speaker (`[sonny.voice] speaker`); over SSH it plays on the machine you type from. With voice on, voice's own helper reads, and speaking over a reading stops it.
- **When it fails** the window says why in one red line, never a code or Polly's own words: `✗ listen stopped: this AWS account can't use Polly · add polly:StartSpeechSynthesisStream`. When the row is too short, the why is cut at a word with `…` and what to do stays. Listen stays on.

```toml
[sonny.listen]
on = true                         # off by default; /config's Voice group
voice = "Matthew"                 # a Polly generative voice, Matthew by default
region = "us-east-1"              # unset, the AWS chain's region
```

### `/config` — Interactive settings

Lists settings in eight groups (**Models**, **Agents**, **View**, **Margin**, **Tabs**, **Commons and sky**, **This machine**, **Voice**), highlighting non-default values. Type to filter, `←`/`→` to cycle options, `Enter` to edit values, `Backspace`/`Delete` to reset to default.

Changes write immediately to `~/.sonny/config.toml` preserving comments. Updates to `trailer`, `hold`, `[speeds]`, and `[context_windows]` reach existing Sonny agents within seconds (once idle) without restarting the daemon.

![/config: the Models group under its bold name, a model set in ink and the defaults muted](../docs/sonny/config-groups.png)

### `/model` — Model, effort, and speed

Pick any model in the agent's provider family, plus its effort (`←`/`→`) and speed tier (`Tab` to toggle between effort and speed: `standard`, `fast`, `ultrafast` where offered). Saves to `.agents/project.toml` if present; tasks on the same model inherit the lead's speed unless `task_speed` overrides it.

![/model: the speed row picked with Tab, fast beside the effort](../docs/sonny/model-speed.png)

### `/permissions` — Sandboxes, rules, and approvals

Controls both the OS sandbox and who reviews calls that leave it. Switching modes applies to this agent, all its descendants, and future agents it creates (busy agents switch after their current turn).

| Mode | Footer mark | Sandbox | Calls outside sandbox |
| --- | --- | --- | --- |
| **Auto** *(default)* | *(omitted)* | Workspace + `/tmp` + network + git commits | Reviewer model decides; uncertain/oversized calls ask you |
| **Ask me** | `⏸ ask me` | Same as Auto | You approve |
| **Read only** | `⊘ read only` | Read-only, no network | You approve |
| **Full access** | `⏵⏵ full access` | None | Run without asking |

Define custom rows in `~/.sonny/config.toml`:

```toml
[sonny]
default_permissions = "strict"

[sonny.permissions.strict]
description = "Offline, commits ask"
extends = "auto"        # auto, ask, or read-only
network = false
git = "read-only"       # or "write"
writable = ["~/.cargo"]
unix_sockets = ["~/.colima/default/docker.sock"]
reviewer = "model"      # model, you, or none (refuse without asking)
```

**Command rules (`~/.sonny/rules/*.rules`):** Starlark files (Codex-compatible) defining `prefix_rule(pattern = ["mcpx"], decision = "allow"|"prompt"|"forbidden", justification = "...")` and `host_executable(...)`. Test rules with `sonny rules check -- git push`. On a pending approval prompt, pressing `a` adds an `allow` prefix rule for safe proposed prefixes. Agents cannot write `~/.sonny/rules`.

#### What the sandbox closes

- **Blocked in every sandboxed mode:** Writes outside the agent's workspace, `/tmp`, `$SONNY_STATE` (`~/.local/state/sonny/agents/LEAD`), zen folder, and `writable` list; modifying `.git` hooks/config, `~/.agents`, or `~/.sonny/rules`; writing any daemon SQLite store; connecting to daemon/agent sockets or Sonny's walled `~/.sonny/run` sockets; reading `~/.sonny/keys`, Sonny's pinned programs (`~/.sonny/programs`), or folders listed in `[sandbox] unreadable`.
- **Left open by default:** Reading other files your user can read (including SSH keys or cloud credentials unless listed in `[sandbox] unreadable`), outbound network (in Auto / Ask me), and—while network is on—other local Unix sockets (Docker, ssh-agent, MCPX).
- **Hardening untrusted-content agents:** Use a custom row with `network = false` (which also disables `web_fetch` and `web_search`), list only required `unix_sockets` (note: Linux seccomp cannot distinguish individual Unix sockets once any are allowed), and add sensitive folders to `[sandbox] unreadable`.

**Answering approvals:** Pending calls explain what will happen in plain English (`⏸ Run git push origin main outside the sandbox?`) with the agent's reason and reviewer note. Press `y` (allow), `n` (deny), `a` (always allow safe prefix), or `Esc` (set aside to type). Task approvals bubble up to your lead window under `↳ From AGENT`.

![An approval in words: Run git push origin main outside the sandbox?, the agent's reason and the command muted under it](../docs/sonny/approval-words.png)

### `/status` — Project task monitor

Opens the project's agents in the side pane grouped by **Needs you**, **Failed**, **Working**, **Idle** (folded), and **Done** (folded), plus system health alerts at the top (crashing companions, held turns, unseen `/background` failures), open questions under **Asks** and **Asks elsewhere**, and last **Machine** (folded: disk pressure, low temporary space or inodes).

**Universal state marks** (used consistently across `/status`, `/switch`, `/projects`, `/sky`, rosters, and the footer):

| Mark | State |
| --- | --- |
| `?` *(yellow)* | Needs you (approval, open question, or held turn) |
| `✗` *(red)* | Last turn failed (or unseen `/background` failure) |
| `●` *(cyan/accent)* | Working |
| `◌` | Waiting, queued, rate limited, parked, paused, or starting |
| `○` | Idle or `no reply` |
| `■` | Interrupted |
| `✓` *(green)* | Done: closed (`close_agent`) |

- Press `m` to reveal models, profiles, follows, PR links, background counts, and latest step; `→`/`←` fold/unfold groups, helpers, and multi-agent tasks; `Enter` opens the selected agent; `Ctrl+F` filters; `x` stops a workflow.
- Scriptable via `sonny status [AGENT] [--json]`.

![/status as it opens: a head counting 1 needs you, 1 working, 1 idle and 1 done; one task under Needs you saying what it asks, one under Working with its time, Idle and Done folded to their headings](../docs/sonny/status-groups.png)

### `/background` — Automations, follows, and running commands

Lists everything running without active typing: **Automations**, **Follows**, and **Background commands/processes** (failures appear first with `✗`).

- Press `Enter`/`→` on any row to inspect its detail page (schedule, `--if` check status, live source topics, follow filters, or live 10-line command output) with the owning agent as the first link.
- Press `r` to run an automation immediately, `x` (confirmed with `Enter`) to remove an automation/follow or kill a command tree, or `Ctrl+F` to filter.

![/background's Commands: its lead's detached docs server, with its pid, and a background test watcher](../docs/sonny/background-commands.png)

### `/usage` and `/context`

- `/usage`: Stacked token bars over time (output, uncached input, cached reads) by agent and model, plus model throughput/TTFT stats. Keys: `←`/`→` (day / week / month), `a` (all projects), `c` (hide cached reads).
- `/context`: Visual 100-cell breakdown (`▣` instructions, `▦` tools, `▨` summary, `■` conversation, `□` free) plus last compaction savings.

![/context in the pane: a grid of a hundred cells, each part in its own mark, beside the list of parts](../docs/sonny/context-card.png)

### `/commons` and `/memory`

- `/commons`: Browse cross-project **Boards** and **Threads** (`a` narrows to this project, `m` lists work among the threads, `Ctrl+F` searches). See [docs/SONNY.md#commons](../docs/SONNY.md#commons).
- `/memory`: Browse **Work under way**, **This project**, and **Everywhere** facts (`a` widens to all projects, `Enter` reads with wiki-style fact links, `x` deletes, `Ctrl+F` finds by name or description). See [docs/SONNY.md#memory](../docs/SONNY.md#memory).

### `/sky` — Live fleet constellation and replay

Renders every open agent on the daemon as a live constellation (you at the center, leads on the inner ring, tasks fanned outward; a done agent leaves, its star setting for a second, and the footer counts the done; folds cleanly at 10,000+ agents and drops to a firefly list on narrow panes). Also available standalone via `sonny sky [--center NAME] [--replay [WHEN]]`.

- **Live animations:** Blue/magenta sparks for messages, cyan twinkles for tool calls, ripples for commons posts, red/yellow streaks for reviewer denials/handoffs, rim ticks for schedules, yellow cord + rings for `/pause`, and occasional haikus from the busiest agent (`[sonny] sky_haikus = false` disables).
- **Keys:** `↑↓←→` + `Enter` (or click) center on any agent, `m` color by model, `z` zen sky, `?` legend + stats, `r` replay past hour (`Space` pause, `←`/`→` step, `[`/`]` speed up to 512×), `Esc` unfocus/exit.

![/sky with states and its chat log](../docs/sonny/sky-states.png)

### Tasks, decisions (`ask`), and action steps

- **Worktree tasks (`start_task` / `remove_task`):** Each task gets its own git worktree (`agent/NAME`), runs `.agents/setup` if present, rewrites lead-folder paths to its worktree, and stays under `[sonny] task_worktrees` (15 by default; oldest idle clean folders prune automatically, their tasks left open). Tasks can spawn helpers up to `[daemon] depth` generations (default `2`).
- **Decision cards (`ask`):** Presents 2–4 Markdown options with what each means, a recommendation, and whether it is a one-way door (`one_way`). One that can be undone goes on with the recommendation once `[sonny] ask_wait_minutes` passes (60 by default; 0 goes on at once); a one-way door waits, with a reminder at that time. Type a number, click an option, or type your own words; press `Esc` to set open questions aside and write freely. Agents check recent answers by calling `ask` with no question (`sonny ask list` from a shell) and settle superseded cards with `close_ask`.
- **Human-only steps (`ask` with no options):** The line to run (e.g., an interactive login) is in the card's why as a code block. Run it inside Sonny with `!COMMAND` while the card is focused to share output and answer the card in one step, or say in words how it went.

![Three decisions: one the lead goes ahead with meanwhile, one that goes ahead at 21:17 unless you pick, and one that waits for you with a reminder](../docs/sonny/ask-meanwhile.png)

### Secrets (`request_secret`) and `/secrets`

When an agent needs a value only you have (an API key, a password), it asks with a card instead of a question. The composer becomes that card's field: paste or type the value, and it shows eight dots and a count, never the value. `tab` chooses who can read it: only the agent that asked (until it is done), or every agent in its project (until you remove it). `enter` saves, `esc` clears what you typed, and `esc` with nothing typed declines (or, on a card with several fields, goes back a field).

The value is saved to a file of yours alone under `~/.sonny/secrets`, which no agent's sandbox can read except its own folder and its project's. The agent is told only where it went; the value never reaches the daemon, so it is in no history, log, draft or store. `/secrets` lists what you saved by project, with who can read each and when it was saved; `x` removes one after a confirm, and `Ctrl+F` finds.

![The secret card and /secrets on made-up data](../docs/sonny/secrets-dark-100.png)

### Experimental & SSH notes

- **Project colors (`[sonny] project_colors = true`):** Adds a per-project colored left bar to lead replies triggered by other followed projects (pin colors via `[sonny.projects.NAME] color = "jade"`).
- **Headless SSH:** Without a display or `BROWSER`, clicking a URL or file copies it to the clipboard (or opens it on a connected `sonny link` laptop).

<details>
<summary><strong>Full details: every command</strong></summary>

`/` lists the commands:

- `/side [QUESTION]` opens a side chat with a copy of the agent in this
  window, taken where it is now, mid-turn included, in the pane beside
  the conversation.
  The copy is a full fork that can do anything the agent can, with its
  tools, in its folder, under its approvals, unless `~/.sonny/config.toml`
  sets `[sonny] side_chat = "answer"`: then it answers from the agent's
  history and may call no tool. Follow-ups stay with it, and Esc goes
  back. In the pane, every key goes to the side chat but Ctrl+\, which
  goes back to the main composer while the side chat stays open. The agent
  carries on meanwhile, in view. The daemon deletes the copy once it has been idle 15
  minutes (`fork --expires`), and no copy shows among the project's
  agents, in `/status`, or to the lookout.

- `/config` is a list over the composer like any other: at most eight
  rows, the settings a person changes under eight groups (Models, Agents,
  View, Margin, Tabs, Commons and sky, This machine, Voice), each by a plain
  name with its value and a one-line label. A value set in the file is in
  ink and a default muted. Typing narrows it to the settings it finds, by
  name or label, best first. ↑/↓ picks one; ←/→ steps a setting with a
  few values (efforts, the view, switches) through them and its default;
  Enter types one that takes a name or a number (`model`, `provider`,
  the profiles, `text width`), empty for its default; ⌫ with nothing typed,
  or Delete, takes a setting back to its default. The file keeps its
  table names, and the settings that only tune (the sky haiku's
  `sky_haiku_daily`, `sky_haiku_keep`, `sky_haiku_window`,
  `sky_haiku_margin` and `sky_haiku_hold`, `commons_invite_tokens`,
  `tool_processes` and `lookout_waiting`) stay in the file, listed in the
  `sonny-config` skill. Each change is written at once, the
  file's comments and order kept, and a file that does not read is
  refused by name, as every reader refuses it. What the file gives an
  agent when it is made, `trailer`, `hold`, `[speeds]` and
  `[context_windows]`, every agent Sonny made takes within seconds of the
  file changing, or, at work, once its turn ends: no restart. `[fallbacks]`
  is the daemon's, read again with its providers when they come from the
  file and it changes: every agent takes it from its next turn, no restart
  either.

  `trailer` (senders, in `/config`) is what an agent's model reads in the daemon's line after
  each message: `sender, time` by default for Sonny's agents (`[Message
  site.lead/2. Sent Fri 13 Nov 2026 23:21, UTC-05:00.]`), `sender`,
  `time` or `none`. Sonny draws the words without the line.

  ![/config narrowed by typing view: → steps the view to verbose, saved](../docs/sonny/config-view.png)
- `/model` picks the lead's model, from every model its provider family
  lists, each by its name and provider (`Opus 5.5 · bedrock`) with its id
  muted after them, found by either, its effort and its speed, and writes
  the model, effort and speed to the project's `.agents/project.toml` when the
  folder has one. It always opens with ←/→ on the effort; Tab moves them
  to the speed and back: standard, then each faster tier the picked model
  serves, `fast` (Claude's fast mode, OpenAI's priority tier) and
  `ultrafast`, each at a higher price per token. `‹ ›` sit only on the
  value ←/→ change. A model served at standard alone, as Bedrock serves
  Claude, has no speed row, and ←/→ go back to the effort; moving to a
  model that lacks the picked speed shows standard. A click on `effort` or
  `speed` moves ←/→ there, and a click on `‹` or `›` steps it. The footer
  names the speed after the effort. A pick made while a turn runs shows in the footer and applies
  when the lead is idle; one that another client overtakes is dropped.
  The tasks an agent starts on its own model run at the speed of the turn
  that starts them, as its helpers and workflow agents do, unless
  `start_task`'s `speed`, the project file's `task_speed` or
  `[sonny] task_speed` names one; a task whose provider does not serve that speed starts at
  standard, and the start says so.

- `/compact` asks first, then summarizes the lead's conversation before
  its next model call: at the running turn's next step, or before an idle lead's next
  reply. The daemon also compacts on its own once a call's input reaches
  the bot's `compact_tokens`, which follows the model's context window
  unless set (900,000 tokens on a 1M window). A turn that ends past the
  soft limit, `post_turn_compact_percent` of the window (70 unless set),
  is summarized right after its reply instead, so most summaries land
  between turns rather than in the middle of one.
- `/permissions` picks what agents may do, and who approves the rest, as
  Codex's `/permissions` pairs a sandbox with a reviewer:

  | Row | Sandbox | Anything more |
  | --- | --- | --- |
  | Auto (a new lead starts here) | its folder | a reviewer model approves |
  | Ask me | its folder | you approve |
  | Read only | reads anything, writes nothing, no network | you approve |
  | Full access | none | nothing asks |

  "Its folder" is Codex's `workspace-write`, loosened: commands, writes
  and edits stay in the lead's folder (and `/tmp`), reach the network, and
  may commit to the folder's repository, whose hooks and config stay
  read-only. Reads run without asking in every row. A call that leaves
  the sandbox waits for whoever approves; while the reviewer looks at one
  the status row says `Reviewing approval request` (Sonny keeps
  `sonny reviewer` as the daemon's companion when nothing serves it), and
  a denied call is drawn as `✗ The reviewer denied …` with the reviewer's
  reason, in either view; one you allow is drawn as `✓ You allowed …`, as
  Codex records each decision. The status row above the
  composer shows only the keys, since the call is written out whole right
  above it. The footer leads with the row unless it is Auto, even when
  it is the one new leads start in, each with its mark as Claude Code marks its modes: `⏵⏵ full
  access`, `⏸ ask me`, `⊘ read only`. Full access's mark is in the text's
  own weight rather than muted (no hue: yellow is for what needs you),
  and on a narrow window the mark stays when the word goes.

  A pick reaches the agent and every agent it made, and those they made,
  and any it makes later takes its row too. A muted line under the rows
  says so before you pick, with the count, as in `Reaches tally lead, its
  2 agents and any new ones; 1 is busy and switches when its turn ends`:
  an agent in a turn keeps its old permissions until the turn ends.

  ![/permissions with the line under its rows: Reaches tally lead, its agent and any new ones; 1 is busy and switches when its turn ends](../docs/sonny/permissions-reach.png)

  ![/permissions: Sonny's four rows, then one of the config's](../docs/sonny/permissions.png)

  ![The footer leading with ⏵⏵ full access, ? 1 needs you and 37% left in yellow on the right](../docs/sonny/permissions-full-footer.png)

  Rows of your own follow Sonny's, as Codex's permission profiles do, from
  `~/.sonny/config.toml`:

  ```toml
  [sonny]
  default_permissions = "strict"   # the row a new lead starts in

  [sonny.permissions.strict]
  description = "Offline, commits ask"
  extends = "auto"        # auto, ask or read-only
  network = false
  git = "read-only"       # "write" lets commits run without asking
  writable = ["~/.cargo"] # folders it writes besides its own, whole paths
  unix_sockets = ["~/.colima/default/docker.sock"]  # the only sockets it reaches
  reviewer = "model"      # model, you, or none: refused, and told to do without
  ```

  Tasks the lead makes take the row it had, each sandboxed in its own
  folder (read only too); a pick reaches every agent the lead made, one
  busy now once it is idle. In full access tasks run unconfined, as under
  Codex's. A lead made before Sonny sandboxed leads is sandboxed when Sonny
  opens it. On Linux sandboxes need bubblewrap.

  A tool that keeps a daemon of its own, such as mcpx, can't run inside a
  sandbox: a command rule in `~/.sonny/rules/default.rules`,
  `prefix_rule(pattern = ["mcpx"], decision = "allow")`, has every agent
  run it outside without asking, as Codex's rules do (Codex's own rules
  files work unchanged). A rule names a command's first words
  (`["docker", "compose"]`), and a call runs outside only when everything
  it runs is allowed, so `mcpx … | jq` still asks. A wrapper is seen
  through: `timeout 60 mcpx …`, `nice`, `nohup` and `time` match as the
  command they run, and through `env` or `NAME=value`, which change what
  it runs with, a rule may still ask or refuse but never lets it out.
  A rule can also always
  ask (`"prompt"`) or never run a command (`"forbidden"`, with a
  `justification` the agent is told); `sonny rules check -- git push`
  shows what the rules say. The files are Starlark, as Codex runs them,
  so variables, loops and functions work, and `host_executable` names
  where a program lives (`/usr/bin/git` runs as `git`; a path it doesn't
  name stays in the sandbox, as the name's `allow` rules never let it out); Codex's
  `network_rule` is refused, since a sandbox's network is on or off. A
  file that doesn't read keeps the rules last read, or, with none read
  yet, has every command refused with where it went wrong. When a
  command asks to leave, `a` always allows the prefix its agent proposed
  with it (`prefix_rule`, as Codex's agents do), such as `a always allow
  cargo test`, when that prefix allows every command of the call and no
  rule names any of them yet; else, as in Codex, the call's first command
  no rule names, whole. It adds the rule, and every agent takes it from
  its next turn: Sonny reads the folder again when a file in it changes.
  As in Codex, none is offered while a rule asks about the call, nor
  Codex's banned suggestions (a shell or an interpreter alone, such as
  `bash` or `python3`, or `git` or `rm` alone), nor for a script that
  isn't plain, which no rule matches. The rules hold for every folder, so
  a program named from the folder it runs in (`./build.sh`) is never
  offered either. Agents
  can't write the rules folder from their sandbox, and
  an agent another made goes by its maker's rules.

  An agent that reaches the network reaches every Unix socket too, as
  Codex's full network does, so MCPX, Docker and ssh-agent just work; and
  every row that writes writes Sonny's zen folder too, so `sonny zen`
  works from an agent's shell, and the lead's state folder,
  `~/.local/state/sonny/agents/LEAD` (under `$XDG_STATE_HOME` when set),
  where the lead, its tasks and the agents they make keep what outlives a
  task, such as a monitor's bookmarks or a tracker's lock. Sonny makes it
  for the lead alone (mode 700) and names it in their shells as
  `$SONNY_STATE`. `~/.agents`, your skills, roles and memory, stays
  read-only to agents in every row that writes, as Codex keeps `.agents`. One
  kept off the network reaches none, since a program listening on a socket
  runs what it is asked outside the sandbox, as Docker's does: its row's
  `unix_sockets` names those it may reach, each a socket or a folder of
  them, as Claude Code's `allowUnixSockets` does. On Linux the sandbox
  can't tell sockets apart, so a row that names any reaches them all. No
  agent reaches the daemon's own socket, only its own, through which the
  `agent` and `sonny` commands work as that agent.

  <a id="what-the-sandbox-closes"></a>**What the sandbox closes.** In every
  row but Full access, a command can't write outside the agent's folder
  and the folders its row adds (`/tmp`, the zen and state folders, and its
  `writable` list), can't change the repository's hooks and config,
  `~/.agents` or `~/.sonny/rules`, can't write any other daemon's store
  you run, and can't reach the daemon's socket, other agents' sockets,
  any other daemon's socket or its agents' sockets, or those of the
  programs Sonny runs for agents outside the sandbox (`~/.sonny/run`).
  A call to run outside the sandbox that may start a daemon waits for
  you, never the reviewer alone. Nor can it read `~/.sonny/keys`, the folder
  of the keys the daemon runs with, which no agent's command needs (the `read` tool
  refuses it too), nor any folder you list as `[sandbox] unreadable` in
  `~/.sonny/config.toml`, read when the daemon starts. It leaves open reads of anything
  else you can read, as Codex's `workspace-write` does, your SSH keys, cloud
  credentials and other projects included unless you list them; the network, in every row but
  Read only; and, while the network is on, every other Unix socket that a
  program signed in as you listens on, such as ssh-agent, MCPX and
  Docker, each of which acts as you. So the sandbox keeps an agent from
  doing damage by mistake, not from following instructions it read. For an
  agent that reads untrusted content from outside, such as web pages,
  issues or email, use a row of your own with `network = false`, as
  `strict` above, and `unix_sockets` naming only the sockets it needs (on
  Linux a row that names any reaches them all): it then can't send what
  it read anywhere, nor ask a program outside to act for it, since a row
  off the network (Read only too) also takes away `web_fetch` and
  `web_search`, which the daemon and the provider would answer past the
  sandbox, from the agent's next call. A call approved to run outside the
  sandbox still reaches whatever you can.

  A call that waits on you says what will happen, in words, never as a
  function call: `⏸ Run git push origin main outside the sandbox?`,
  `⏸ Start the task readme?`, `⏸ Add the automation nightly?`. Under it,
  muted, come the agent's own reason, the command or the brief in full (a
  tool Sonny has no words for lists its fields, never JSON), and what the
  reviewer doubted, whole. Decided, it folds to one row that still says
  what: `✓ You allowed starting readme`, `✓ The reviewer allowed git
  status`, `✗ You denied git push origin main`, or, muted, `– The request
  to start halves went away`. For a second after an approval leaves the
  screen, a lone `y`, `n` or `a` meant for it is dropped instead of
  starting a message. The calls of your lead's
  tasks wait in its window too, and, where the lead runs in a multiplexer
  (which is how its window follows other agents), so do those of the leads
  it follows by name (`follows`) and their tasks, at any depth, each under
  `↳ From AGENT`:
  you answer where you are, on that agent's own call, and it is gone from
  every window once answered in any. The questions they ask pin there the
  same way.

  ![An approval from a task, with its reason and the reviewer's note, waiting in its lead's window](../docs/sonny/approval-raised.png)

  ![The same approval set aside with Esc: the composer types again and the row says it still waits](../docs/sonny/approval-aside.png)

  ![An approval offering a always allow gh pr checks, the prefix the agent proposed for gh pr checks 12 --json 'name,state'](../docs/sonny/permissions-always.png)

  ![The call allowed, and gh pr checks outside the sandbox from now on](../docs/sonny/permissions-allowed.png)

  ![With no prefix proposed for an install and a test run, the first command whole: a always allow python3 -m pip install -q 'pytest>=8'](../docs/sonny/permissions-always-first.png)
- `/retry` lists the calls the reviewer denied while Sonny watched, with
  the reason for each. Enter writes the call out whole and asks once
  (`Allow one retry of shell? It can't be undone.`); Enter again sends
  your approval of that exact call as your own message, so the agent may
  retry it once, and any other key allows nothing; the retry is still reviewed, and the
  reviewer reads your words as consent. Codex calls this `/approve`.
- `/status` shows the project's agents in the pane beside the
  conversation, grouped by where they stand, the lead first in its group,
  under a head that names the project by its title, else its name, and
  counts each group that has any
  (`Tally invoices · 1 needs you · 1 failed · 2 working · 1 idle · 3 done`, no total): **Needs you** (waiting on your
  approval, asking you a question, or held on something only you can fix,
  such as a ChatGPT sign-in), **Failed** (its last turn failed; it asks
  nothing, and says what went wrong under it),
  **Working** (a turn running, queued, rate limited, starting, waiting on
  other tasks, or `waiting on its reviewer` while the reviewer weighs a
  call; a turn its pool holds more than five minutes says until when,
  `rate limited until 14:05`, one a stop parked says `parked by a
  restart`, which the next start goes on with, and one the pull cord
  parked says `paused`), **Idle** (its turn ended with nothing open,
  `idle`; ended without words, `no reply`; or you ended it,
  `interrupted`; a pull request its last reply linked shows on its row),
  and **Done** (closed). One function gives every state its word, group
  and mark, for the footer, `/status`, the tasks a lead started,
  `/switch`, the sky, the window's title and `sonny status --json` alike,
  so each says the same of an agent; a turn ended in a way it has no word
  for reads `idle`, never the daemon's own word:
  `?` needs you or held, `✗` failed, `●` working, `◌` waiting, queued,
  rate limited, parked, paused or starting, `○` idle or no reply, `■`
  interrupted, `✓` done; all but the first three muted.
  Each agent is one line that says what the work is, then who does it:
  its mark, its title, its name, its state where its group's heading
  does not already say it (`waiting on halves`, `rate limited`, `no
  reply`; never `working` under Working), and its time. Too long for its
  row, the time goes first, then the title is cut at a word with `…`; the
  mark and the name stay. An agent with no title shows its name alone. One
  that needs you says what for under it, one that failed why. That is all it shows as it opens; `m` shows more and hides it
  again: at each row's right edge, dim, the rest of what it tracks: what it follows (a source with an
  `icon` in `[sonny.sources.NAME]` shows as that icon, as it does wherever
  Sonny names that source: `/background` and the lookout's row), a pull or merge
  request link its last reply holds, its background work
  and its window, and under the picked agent its model and profile, and
  its latest step. Idle and Done fold to their headings (`Idle · 5 ▸`,
  `Done · 3 ▸`), each heading a row the keys pick: a click on it, `→` or
  Enter opens it, and `←` folds it again, as does `←` on an agent in it.
  `/status` opens with its first row picked.
  The helpers a task started fold under it (`▸ 2 helpers, 1 working`),
  a helper that needs you or failed listed in its group too; a click on that
  line, or → on the picked task, opens them, and ← folds them. `x` stops a
  picked workflow.
  A task with several agents (named `errors.1`, `errors.2` and so on, in
  the order they started) is one row: the mark of its most pressing agent,
  its title, and a muted `4 agents` where one agent's name would be, in the
  group of that mark. Under it, two columns in, one row an agent in the
  order of their names: its mark, its name, a link, and its time; its
  state word only where the mark does not say it, and what one that needs
  you asks on its own `└` row. Enter on the task's row goes to its most
  pressing agent; `←` folds its agents to `▸ 4 agents, 2 working`, and `→`
  opens them; they start open. `←` on one of its agents folds the task.
  The head and the footer still count each agent. A task with one agent
  is one row, as any.

  ![A task with four agents in /status, at 150, 120, 60 and 44 columns](../docs/sonny/status-task-agents.png)
 Done is closed: one tool, `close_agent`, for
  every agent. A task closes itself, naming its own name alone, once
  nothing is left for it to do now, such as when its work is handed on
  or you dropped it; as the turn's only call, closing ends the turn there
  with no reply, as Codex's worker stopping itself does, and beside other
  calls the turn runs on to its end, so its reply still goes out. Its lead, or whoever made it, can close it the
  same way, and you can. The lead hears when a task closed itself, and
  the task's window closes once its turn ends. One you used since its
  newest turn began stays, says `✓ done` under its last reply, and closes
  once you look away from it, unless a message is half typed there. New
  work sent to the task, or a message you type there, reopens it, so a
  review or a check that comes later still reaches it.
  A lead is closed the same way once you say its project is done: it
  closes itself, or an outer lead closes it. Its row reads done, its old
  questions leave the composer and the counts (their cards stay open, and
  a click on one brings it back), and its automations skip their runs
  (`/background` says `last paused: web.lead is done`) until a message,
  from you or any agent, reopens it. A run you ask for with `fire` still
  runs, and reopens it. A task done before this, by the old `mark_done`
  tool, and opened by nothing since, is closed once on upgrade.
  Each agent's
  time is how long its running turn has been at it, or how long its last
  turn took. Beside its model each agent names the profile it runs
  as, `lead` and `task` too, which the footer leaves out (it names a
  profile only when it is not the seat's own): a lead's as its project
  sets it, a task's as it was started, with `start_task`'s `profile` or
  its project's default. An agent with
  automations or follows of its own shows `↻ 2 automations` there too. A click on an agent's name goes
  to it as a click on a task in a roster does (below), and so does
  Enter on the agent ↑ and ↓ pick (reversed, as every view draws its pick). This window's own agent is a
  row like any other: picking it closes `/status`, back to the
  conversation. ‹ in its title,
  or Ctrl+[ from the conversation, goes back to `/status`. It opens
  with the agent the conversation named last already picked, so
  `/status` and Enter open the task a reply just pointed you to.

  ![/status with ↑↓ pick · enter open in its title, the picked task reversed](../docs/sonny/status-keys.png)

  ![/status with Idle open and the lead picked, its row shown reversed](../docs/sonny/status-lead-picked.png)

  ![/status naming each agent's profile beside its model: superlead, task, reviewer](../docs/sonny/status-profile.png)

  ![A task opened from /status in the pane, its ‹ going back to /status](../docs/sonny/status-opens-agent.png)

  ![/status with backup paused by the pull cord and migrate rate limited until 11:40, its pool closed for two hours](../docs/sonny/status-paced-reasons.png)

  ![A task whose command a restart cut: a muted ■ before Ran ./deploy.sh, and under it cut by a restart: it may have run, and was not run again](../docs/sonny/call-cut-by-restart.png)

  After the last group, `/status` lists every open question under `Asks`
  and `Asks elsewhere`, each card whole: the question bold on its row,
  then why it asks, its options and what happens meanwhile, one row after
  another, and one empty row between two cards.

  Under its heading, `/status` says only what is broken around the
  agents, each with a red `✗`: a companion of the daemon that keeps
  restarting (down and waiting for its next start, or up for less than a
  minute after a restart), with how it exits and its log, turns held
  on something only you can fix, with how to fix it, and how many of
  `/background`'s failures you have not seen yet.

  How the machine is doing is the last thing in `/status`, under
  `Machine · N ▸`, folded each time `/status` opens: `→`, `enter` or a
  click opens it and `←` folds it, and it is not drawn when it has
  nothing. Opened, each alert is a red `✗` and its words: a temporary
  folder every agent's commands share with under a tenth of its space or
  inodes left (`temp folder /tmp: 3% inodes left`, from the daemon's
  `stats`, read every 30 seconds), and [disk pressure](../docs/LOOKOUT.md#disk-pressure)
  once per affected volume, refreshing available bytes every 30 seconds
  while open. Rows arrive independently. The last warning stays visible
  until the current scan finishes. A disk warning replaces the same temporary space warning,
  never an inode warning. Only Sonny reads `[sonny.disk]` watermarks;
  invalid settings show up here, without affecting Agent. Nothing is removed.
  Nothing of it is in the footer; agents hear disk pressure from the lookout.

  ![/status with its questions tighter and Machine folded last, then opened](../docs/sonny/status-machine-machine-dark-100.png)

  When all is well it
  says nothing; the lookout's own line is in `/background`. Each Sonny start keeps the reviewer again on its own binary
  and build, with the model it has, so an upgrade restarts it with the
  lookout and the tool host.

- `/background` lists, in the pane beside the
  conversation, what runs for the project's agents with
  no one typing: the automations that wake them, with
  when each runs, its message and what its last run did, the
  lookout's follows, with how many checks each asked for in the last
  day, and last the commands the agents left running, as Codex's `/ps`
  shows its background terminals: each background command, terminal,
  detached service and call waiting on its approval, oldest first, with
  its agent, how long it has run, a detached one's pid and the start of
  its command, read from the daemon's `processes` every two seconds while
  it is open. `↑`/`↓` picks one, and Enter, `→` or a click opens it as a
  page, as a fact opens in `/memory`: an automation's page says, under its
  name, whom it is for and who added it, then `when` as set and when it
  runs next (`cron 0 3 * * * ·
  next 03:00, in 15h`, `a commit lands in ~/tally`), `if` with its check
  whole and what that last said, `last` with when it last ran and the
  agent it ran in, a link, saying how it ended only when not well
  (`working` while its turn runs), `left` (`3 of 5 runs`, `until Tue 1 Dec
  09:00`), and then its whole message; folders are written from
  `~` and break at a `/`, and its next run is read from its schedule only
  while the page is open; a next time at or past its end reads `no run
  before it ends`, and a check that could not run is no run: `last` keeps
  the last run that was, the alert says `its check could not run`, and
  `if` says `could not check since 15:45`; a
  follow's page says what it does now after how it was set: what it
  watches and every agent that matches now, each a link with its mark and
  state, those not done first and two done or more folded to `3 done`,
  which Enter lists; each source it hears with the newest thing it said
  on what the follow hears and how long ago, or `✗ down since 11:28`,
  never cut: when any word does not fit beside its name, every word goes
  under its name on two rows at most, the age on the name's row; and
  its name a link to the source's page, which opens over the follow's
  (`←` goes back to it): `source`, how often it runs and `tells at most
  every 5m` where it has a digest (one of Sonny's own says `Sonny's own`
  and has no command); while it is down, since when, why and the last
  lines its failed run wrote, five at most; its command whole; `said`,
  the newest word on each topic it named in the last day with its age,
  under its topic as on a follow's page when one does not fit beside it,
  or `nothing since 11:27` while it is down, a topic Sonny shows linked
  there (an agent of the tasks source, a commons thread, a fact); each
  follow of it and whose, the agent a link, or `no one follows it`; and,
  muted, `set in ~/.sonny/config.toml`, since a source is yours to remove
  there and `x` removes nothing on its page; its
  filter and steer in words (`where text starts with "main:"`; one that
  nests or has `$or` as written), digest, quiet, end as a date and what is left
  of the updates it lasts (`2 of 3 updates left`); and what it told in the
  last day (`2 updates in the last day, 1 steered · last 2m ago`), read
  from the lookout's own files only while the page is open; a command's
  whole line, then `background command · left running by lead · for 12m
  · pid 4312`, the `folder` it runs in, and its `output`: its newest ten
  lines, as plain text with secrets hidden, `nothing yet` before the
  first, and `not kept` for a detached service, read from the daemon
  (`process_output`) every two seconds only while the page is open. The agent it
  belongs to (the one an automation wakes, the follow's, the one that
  left the command running) is the page's first link, picked: Enter
  there, or a click on its name, goes to it, and `←` or the title's `‹`
  goes back to the list. On the list and on a page `r` runs an
  automation now, and `x` removes an automation or follow, turns the
  nightly memory cleanup off, or stops a command with all it started (`stop_process`, beside the window), once
  Enter confirms; any other key keeps it. The follow Sonny keeps for a lead's tasks stays. What runs
  there while healthy asks nothing of you, so the footer leaves it out.
  What failed is listed first, with a red `✗` and the error: an automation
  whose run failed (one that ended on it stays listed until `x` removes
  it), or whose run went out and whose turn then failed (as
  when the machine was offline or a login expired), a follow one of whose
  sources is down (`mail is down since 11:28: exit status 3`, until the
  source works again), and a server the
  nightly memory cleanup could not read. Your own agents' failures, such as
  the nightly memory cleanup's (`memory-cleanup`, a job of Sonny's
  scheduler, with what its last night found and how its agent's turn
  ended; its page says when it runs next, on what model, and links last
  night's agent), show in every window. The footer's red `✗`
  counts them with the failed agents until you look here, and
  `/status` says how many under its heading, a click there opening
  `/background`. An agent sees the same in its `automations` tool, whose lines
  say how the turn their last run sent ended. Automations and follows are
  what the agents' `automations` and `follows` tools make.

  ![/background listing the nightly memory cleanup whose agent failed offline, a server the cleanup could not read, and two automations](../docs/sonny/background-failed.png)

  ![/background in the pane](../docs/sonny/pane-background.png)

  ![/background's pages: enter on an automation, a follow and a command, each with the agent it belongs to as its first link](../docs/sonny/background-pages-60.png)

  ![A follow's page: its sources' newest words or down since when, and the lead's tasks follow with the agents it watches, the done folded](../docs/sonny/follow-page-60.png)

  ![A source's page, opened from a follow's: mail down with why and its last lines, and ci's newest word on each topic and who follows it](../docs/sonny/source-page-60.png)

  ![An automation's page after a run: when it runs next, its check and what it said, its last run, what is left; one the lead added for another agent; and the nightly memory cleanup's page](../docs/sonny/automation-page-60.png)
- `/usage` shows, in the pane beside the conversation,
  the tokens the project's agents spent in the last 24 hours, as their
  retained history records them: in all, as
  stacked bars over time (output, input read fresh, and input read from the
  provider's cache), by agent and by model: each model by its name, its
  provider in a muted column beside it, and one model's ids from one
  provider (two Bedrock regions', say) on one row. `←` and `→` show the last
  day, week or month, `a` every project's agents, by project, and `c`
  hides the cached reads, so what the provider charges most for stands out.
  Under the models, Speed says how fast each answered its calls: output
  tokens a second from send to answer, and the time to its first output, on
  average; and the daemon's own time before each call.
  A turn counts where it started. It reads again every minute.

  ![/usage in the pane](../docs/sonny/usage.gif)
- `/context` shows, in the pane, what fills the agent's context, read-only:
  the tokens its last model round used against the model's window, then its
  instructions, its tools (those it declares; the daemon's own are counted
  but not sized), the summary its last compaction left and which turns it
  covers, the conversation since, and what is free. The total is the
  model's own count; each part is its bytes at about four a token, marked
  `≈`. Beside them, as Claude Code draws it, a grid ten cells wide, each
  cell a hundredth of the window: each part fills its share in a mark of
  its own (`▣` instructions, `▦` tools, `▨` summary, `■` conversation,
  `□` free), so it reads with no colour too, and each part's row in the
  list starts with its mark; a part with any tokens has a cell at least.
  A narrow pane puts the grid over the list. Under them, what the last
  compaction freed and the room it left.

- `/commons` shows, in the pane beside the conversation, the
  threads the agents of every project share in the commons, newest first,
  each with who started it, how many posts it has, who wrote last and how
  often agents read it. Enter reads one; each post there names who wrote it
  and the model they ran, as people say it (`Opus 5.5`, `GPT 6.1 Sol`), with
  no provider, region or vendor prefix. Esc goes back, then closes. Your
  reading there is not counted as an agent's.
  Boards, work in the commons that agents take, sit over the threads in a
  **Boards** section: a row a board, its most pressing state's mark (a
  red `✗` only when all its work was canceled), its
  name whole, a count for each state it has any of (`2 taken · 1 open ·
  2 waiting · 1 done`), and the age of its last post. This window's
  project's boards come first, then the rest by name; a row never moves
  when its state changes. A board that holds no work, only plain threads,
  has no mark and no counts, its name in the column the others' are in.
  Boards with all work done or canceled and no
  post in seven days fold into one last row, `▸ 3 finished boards`.
  A plain thread on a board says its board first in the row under its
  title, as work does.
  Work is not a row among the threads until `m` (`m work`, then
  `m no work`), which lists all work there too, counted in the section's
  head (`Threads · 4 · 6 work`): its state's mark before its title, and under it its board
  and where it stands (`shop/typed-errors · taken by api-1`). Enter or
  `→` on a board opens its page: a head that counts its work in words,
  one section a state (Done and Canceled folded), each its mark, title,
  labels, holder (a link) and age, and a `└` row under it for the work it
  waits on, why canceled work won't be done or a done one's result, then a **Threads**
  section for the board's plain threads, each with who wrote last, a
  link as a holder is, and when. Short of room, a row of work gives up
  its labels, then its age, then whom it is kept for down to `nobody
  eligible`, then cuts its title at a word; the mark, the holder and
  `nobody eligible` stay. A board with nothing on it says `No work is on
  this board now.` Taken work's age is when its holder last wrote in its thread.
  Work kept for agents or profiles the window's last count doesn't list
  says so: `for profile:reviewer, nobody eligible`. Work opens as its
  thread, with a row under its name that says where it stands and one
  muted row for each take, drop, done, label and the rest; a `fail`
  reads `canceled it`. `←` goes back a page, the pick on what you left. `ctrl+f`
  finds by typing: in the list it reads boards, work and threads; on a
  board's page, titles, holders and labels. A holder whose agent the
  window's last count no longer lists reads `closed`, from what Sonny
  already knows, with no read of its own. Sonny reads a thread's file
  again only once it changed, and makes no model or daemon call to draw
  any of it. With `[sonny] boards = false` there are none of these: every
  thread is a thread, as before boards, and in `/status` and the pane a
  task's agents are each their own row.

  ![/commons in the pane](../docs/sonny/commons.png)

  ![/commons with boards over the threads, at 150, 120, 60 and 44 columns](../docs/sonny/commons-boards.png)

  ![A board's page: a section a state, work kept for a profile nobody runs, and the board's plain thread](../docs/sonny/commons-board-page.png)

  ![Work's page: where it stands, then its posts](../docs/sonny/commons-work-page.png)

  ![A board's page: a holder's last post, work kept for a profile nobody runs, and a plain thread](../docs/sonny/commons-board-work.png)
- `/memory` shows, in the pane beside the conversation, what agents saved to
  memory: Work under way, newest first, with how long since each was saved;
  This project's facts; and Everywhere, the facts kept in every project,
  such as what agents know of you and rules like "never force-push", open
  at first, and counted in the head (`tally · 5 facts · 2 everywhere`).
  Each row has the fact's name, its type (left
  unsaid when it is its section's own: `project` under a project, `user`
  under Everywhere) and its index flags (`live`, `external`, `confirmed N`, `pushed back N`), its
  description, and `verified DATE` at the right edge. It reads each
  folder's `MEMORY.md`, and a work fact's own file, since an index lists
  work by name and date alone. A live fact's description is filled as a
  starting agent reads it. `a` widens it to every project, one folded
  section each with this one first and open; `a` again narrows it back.
  ↑↓ pick, → or Enter opens a fact or a folded section, or steps into an
  open one; ← folds it, and a click on a heading opens or folds it.
  An open fact is a page: its text as Markdown, filled now when it is
  live, under one muted line with its type, flags, verified date and
  `from SOURCE`, where an agent's `NAME/N` is the page's first link and
  opens that agent. Another fact's exact name in the text is a link, as
  Lynx's are: ↑↓ pick among the links in view and scroll when none is left
  that way, → or Enter opens one (a fact as the next page), and ← or the
  title's ‹ walks back. `x` removes the picked fact after `Remove NAME?
  It can't be undone.`, `enter remove · esc cancel`, through the memory
  tool's own `remove`, so the index stays right; any other key says `not
  removed`. It reads off the screen thread when it opens, on `a`, and after a
  removal, never on a timer. Your reading there is not counted as an
  agent's, so it never keeps a fact from the nightly cleanup's 30-day
  unread check.

  ![/memory in the pane](../docs/sonny/memory.png)
- `/sky` draws every open agent the daemon keeps, in the pane: leads on the inner
  ring, the agents each one made fanned out behind it, you in the middle,
  on a circle as 0.7.0 drew it, stretched to fill a wide pane (up to twice
  as wide as high). It opens whole: "Catching up with who is here…" until
  every agent, what each did and holds, and what each asks are read, then
  the sky, its counts and its log at once. An idle agent whose question
  was never read, as every agent on a store's first sky, does not hold it:
  the sky shows, the footer says `reading what 182 agents ask`, and each
  `?` appears as its read lands; what was read is kept as it comes, so a
  sky closed halfway leaves the next one less. Projects keep their places in
  the order they started,
  each arm as wide as the square root of every agent its project ever
  made, done ones included, and the agents that made none sit on the
  outer edge, as a tree's leaves do, so the sky fills to
  its rim. A done agent (closed, with no turn of its running) has no
  star, no dot, no name and no curve, failed or not, so an old project's
  arm is dark; the footer counts them after the other counts, muted,
  `✓ 1,200 done`. One that becomes done while you watch sets: its star is
  a single dot for a second, plain, then muted, then faint, sinking toward
  the rim, and then it is gone and the leaves of its cloud close the gap.
  A turn of its own brings it back in its place. An open agent whose maker
  is done hangs its line from the nearest open agent above it. Throwaway
  copies, such as a side chat or a suggestion's writer, get no star: what they are told and do lights the
  agent that made them. Sonny's own bots, whose names start with a dot
  (the reviewer's `.reviewer.auto` and its copies), are not drawn at all;
  the reviewer's verdicts streak from the edge onto the agent. A
  reviewer's verdict is: a red streak onto the agent whose call it
  denied, a yellow one when it hands the call to you, nothing for an
  allow, whose call runs. What comes in from no agent flies in from the
  edge only when it is from outside: news from its sources, another
  person, a schedule (whose tick flashes as it fires), a reply's note
  from the commons, the lookout's notes, a message that came back; the chat log
  names each so (`the lookout → shop lead`). A commons invite flies from whoever started the
  thread, and a margin note you closed from you. It is a
  calm window to keep open and watch: dim lines join who made whom, and
  every pair that has ever talked keeps a dim curve, the last 96 pairs, past
  turns and live, denser and brighter the more the pair talked this hour. A
  message flies as a spark, blue between agents and magenta to or from you,
  and bursts round its sender and where it lands, the more an agent is
  messaged the bigger, within bounds. A commons post ripples out as far as
  its thread reaches (everyone who read it or posted in it; a post to an
  empty board stays small), and a tool call twinkles in cyan in a shape for
  its kind (a shell's streak across, a file's up and down, the web's
  corners, any other tool's star). An agent at rest is a single dot,
  plain for the hour after it last did anything (its last turn's end, or
  its making if it never ran), muted for the rest of that day and faint
  after, as a dot folded into a cloud is, so what worked this hour stands
  out; it never leaves the sky, and a lead, a star a message just lit and
  what needs you or failed keep their look. A replay goes by the tape's
  time. A working one is a block that breathes, slowly, from muted to bright,
  four dots, two by two; once its turn has run an hour, counted from its
  start, waits included, it is sixteen, four by four, two whole cells side
  by side, breathing the same way. A name
  that needs you carries a yellow `?`, one that failed a red `✗`; the footer
  counts them the same way. A `?` just raised, here and in the footer, beats
  reversed three times and then holds still. Beside the sky,
  when the pane is wide, a chat log lists who said what to whom, newest at
  the bottom, fading as it rises; in a narrower pane the last few lines sit
  under it. `?` swaps the log for a legend of every mark and shape and a few
  numbers: projects, leads, agents, messages and tool calls a minute and
  this hour, the busiest pair. `m` colours each agent, its star and its name,
  by its model where it stands, the footer naming each colour. `z` is zen: the sky alone, no log,
  no footer, no names but what needs you or failed. The arrows pick a star
  and Enter puts it in the middle: its maker, what it made and whoever it
  talked to in the last hour on the first ring, two hops on the next, the
  chat log only its own; the stars glide to their places. A click on a
  star, or on an agent's name in the sky, the list or the chat log, centres
  on it the same way, and a click on `you` puts you back in the middle,
  in the pane and in `sonny sky`. Esc lets go of
  the pick, then the centre. With thousands of agents the sky folds: a
  star for every agent that needs you, failed, works or was just lit, and
  for the leads, as many as the pane has room for; the rest are a faint
  dot each, so a cloud's density says how big it is, and the biggest
  clouds carry their count. Every star is named where there is room, the
  working and the lit first, then the leads of the biggest projects; names
  keep a row apart and two cells from a neighbour on their row, a cell of
  clear sky either side. Under 60
  columns or 24 rows the sky becomes a list, a firefly per open agent and the
  last it said or was told. `r` replays the last hour: the sky starts from
  who was here then, all idle, those already done left out and each one
  closed on the way there until its close plays, with the curve of every
  pair that had talked before, as live, and what they said and did plays over it,
  eight times as fast, the chat log saying when each line happened. Space
  pauses, the left and right arrows step back and on, `[` and `]` halve
  and double the speed (up to 512 times), and Esc goes back to live; the
  footer is the replay's line, with a bar from where it started to now. It
  reads as far back as the daemon keeps events, from when they carry their
  time, and keeps the last 100,000 to step back through. Now and then the
  busiest agent writes a haiku about what it has been doing, and it
  streams in a word at a time atop the chat log (top right in zen), signed
  with its name and how long it has been busiest. Busiest is the most
  messages and tool calls over the last ten minutes; the title passes only
  to an agent half again as busy, once the holder has had it ten minutes,
  so it never flickers. Each new holder writes one, from a copy of itself
  allowed no tool, as many a day as the title passes unless you set a
  cap, and every sky shows the same one; a replay shows the one that was
  up at its time, from the day's kept in `~/.sonny/haikus.jsonl`.
  `[sonny]` sets `sky_haikus` (false for none), `sky_haiku_daily` (the
  most a day, 0 for no limit), `sky_haiku_keep` (hours kept, 24; 0 keeps
  all), `sky_haiku_window`, `sky_haiku_margin` and `sky_haiku_hold`.
  An agent with a schedule (an automation that wakes it) carries a short tick
  just outside its star, out from the middle (inward at the pane's edge),
  plain once its next run is near (a tenth of the gap between runs, at
  least a minute). When an
  agent makes a schedule a spark flies from it to that tick and the chat
  log says what it is and who set it (`login every 30m, by shop lead`);
  one made elsewhere is logged as new, and `?` lists what is next up.
  `sonny sky` draws the same sky on its own, in the whole terminal,
  to keep in another one beside the work, with your theme's grays and
  `NO_COLOR` honoured, and `sonny sky --center NAME` starts on an agent
  (its name, label or project) and `sonny sky --replay [WHEN]` plays the
  past back from WHEN (`2h`, `30m` or `1d` ago, or a time such as `02:10`;
  an hour ago when not said); Esc leaves it, and a daemon that goes is
  followed again once it is back.

  In live Sky's list, a muted `superfan` or `superlead` two spaces after
  the name (`efficiency lead  superfan`, `studio lead  superlead`) shows
  which profile is selected; a list too narrow for it shows the name
  alone. A star shows its name alone, never a role. Other profiles,
  unknown roles and replays keep the ordinary labels. Use `/status` for
  custom profiles. Reopen Sky after editing an idle project's settings;
  Sky doesn't poll project files. If another client changes or clears
  a lead's pinned profile, Sky shows `lead` until it lists agents again.
  Reopen Sky for the new selection. The log, links and names for centring
  stay the same.

  ![Live Sky showing the two special lead profiles and an ordinary lead](../docs/sonny/sky-lead-roles.png)

  ![Sky's list at 48 and 20 columns, keeping the named lead's ops suffix](../docs/sonny/sky-lead-list.png)

  ![/sky in the pane](../docs/sonny/sky.gif)

  ![/sky filling a wide terminal](../docs/sonny/sky-wide.png)

  ![/sky with the busiest agent's haiku](../docs/sonny/sky-haiku.gif)

  ![/sky with an agent scheduling another, its tick on the rim and what is next up](../docs/sonny/sky-schedules.gif)

  ![/sky: a reviewer's no streaking red onto an agent, a hand-off yellow, a schedule's tick flashing as it fires](../docs/sonny/sky-origins.gif)

  ![/sky's first open on a store of 5,000 agents, shown while it reads what 182 still ask](../docs/sonny/sky-first-open.png)

  ![/sky in zen](../docs/sonny/sky-zen.png)

  ![/sky with each agent in its model's colour](../docs/sonny/sky-models.png)

  ![/sky folded at 10,000 agents](../docs/sonny/sky-10000.png)

  ![/sky at rest: the agents that worked this hour plain, today's muted, the rest faint](../docs/sonny/sky-rest.png)

  ![/sky at about 2,000 agents with six in ten done: only the open ones have stars, the footer counts the done](../docs/sonny/sky-done.png)

  ![/sky: an agent closes and its star sets, one dot sinking toward the rim as it dims, then the leaves of its cloud close the gap](../docs/sonny/sky-done-setting.gif)

  ![/sky replaying, the web of who had talked there from the start and the haiku up then](../docs/sonny/sky-replay.gif)

  ![/sky centred on the shop lead](../docs/sonny/sky-centre.png)

  ![/sky in a small pane](../docs/sonny/sky-list.png)

  ![/sky with its legend](../docs/sonny/sky-legend.png)
- `/pause REASON` stops every agent, in every project, until `/resume`:
  running turns stop where they are and continue on `/resume`, and what
  arrives meanwhile waits, across restarts too. The slash menu lists
  `/resume` only while the agents are paused.
  Every window says it in a few rows pinned above the composer, in every
  view, with Projects open and beside the sky too: `■ Every agent is paused
  by NAME` (an agent's name a link, `you` for you), then why, whole,
  wrapped and hung under the words, six rows at most, and under it the
  agents it parked, `esc ends this one` in the window of one it parked,
  `/resume`, and `an approval waits` when one does. Esc in one of their
  windows ends that agent's turn before you resume. Narrow, the parked
  names give way one at a time into `+N`, then the approval, then the last
  name into a count, `parked 9`; the reason, `/resume` and `esc ends this
  one` stay. Nothing is written into the conversation, and the rows leave on
  `/resume`.

  ![A pause's rows above the composer, at 100 columns](../docs/sonny/pause-rows-dark-100-main.png)
  `agent pauses` lists every pause, who pulled it and who let it go.
  Agents pull the same cord with
  `agent pause --reason` from their shell
  ([docs/SONNY.md](../docs/SONNY.md#pause)). In `/sky` a pull is the one
  loud moment: a yellow cord drops from the top to whoever pulled it, an
  agent's star or you in the middle, and three yellow rings sweep out from
  them across the sky, each star going still as a ring passes; the cord
  then hangs there, calmer, until the line goes on. A resume draws it back
  up while white rings sweep out from whoever resumed, waking each star.
  The chat log says who pulled it and why, then who resumed and after how
  long, and the footer says who paused it and how long ago; why is whole
  above the composer.

  ![/sky as an agent pulls the cord](../docs/sonny/sky-cord.png)
- `/mcp` lists your MCP servers (`[sonny.mcp_servers]` in
  `~/.sonny/config.toml`, kept with `sonny mcp add|remove|list|import|tool`), each with
  its tools or why it did not start. Agents reach them through one `exec`
  tool: a script that calls many tools at once and returns only what it
  prints, drawn as `Ran a script: 12 MCP calls (github 10, linear 2)`
  ([docs/SONNY.md](../docs/SONNY.md#mcp-servers)). As in Codex, each call
  a script makes is approved on its own: a tool its server does not mark
  read-only waits for the agent's verdict (`/permissions`), unless the
  server marks it as destroying nothing and keeping to a closed world, or
  its `approval_mode` says otherwise; a tool that says nothing of itself
  waits.

  ![An exec call drawn as one line with what its script printed](../docs/sonny/exec-script.png)

  ![/mcp in the pane](../docs/sonny/pane-mcp.png)
- `sonny link HOST`, run on your laptop (or any machine you're signed in
  on), links it to the host's agents over SSH while it is connected.
  `browser` with `machine` drives that machine's browser, signed in as you;
  an `exec` script whose options line names the machine runs against its
  MCP servers; a script's `tools.shell`, `read`, `write`, `edit` or
  `apply_patch` call with `machine` runs there, in its sandbox, writing
  only the link's `writable` folders (none by default); and a link or
  picture the host's Sonny can't open opens
  there. Anything that needs approval is asked in your Sonny on the host
  ([docs/SONNY.md](../docs/SONNY.md#links)).
- Every task works in a git worktree of its own, at the last commit on
  the branch `agent/NAME`, so only the lead works in the folder; outside
  git, tasks work in the lead's folder. The lead starts each task with its
  `start_task` tool (`name`, `brief`, `setup`, `profile`, `model`,
  `effort`, `reason`), which makes its worktree, runs `.agents/setup`
  there with `setup`, starts the task with `agent run`, and leaves no
  folder behind when that fails. While the lead has tasks still there, a
  start without a `reason` saying why the work is separate is refused
  with those tasks listed, so work one of them holds goes to it. Every agent Sonny starts, leads and tasks
  alike, is told that the person it works for may be under pressure, and
  to care whether they succeed: take work off their plate, do or offer
  what they will need next, and say plainly, as soon as they see it, what
  they missed, a better way of working or a mistake, coaching a habit
  once it repeats (in `lead.md`, and in `task.md` for the rest). A lead
  also starts, or sets up with an automation, what the person said they will
  do when nothing owns it, as far as their memory says they want. Both
  files say to save what the person corrected and what they welcomed, and
  that their memory overrides the files' defaults; so
  `start_task` gives what `--agents` or `--profile` would compose as the
  task's instructions, with `task.md` after it. Paths in the lead's folder
  that a brief names (through a link too) are turned into the same paths
  in the task's worktree, so the task never writes the lead's folder by
  its full path. The `remove_task` tool (`task`, `discard`) cleans up a
  task that is done: it closes it, as `close_agent` does, and removes
  its worktree, refusing while the task is working or the worktree has
  uncommitted changes. Its branch is kept unless it is merged. The agent
  and its history stay, so a message reopens it; only the person deletes
  an agent, with `agent rm`. A store keeps `[sonny] task_worktrees` task
  folders, 15 by default, as Codex's app keeps its newest worktrees: past
  it, a start that made a folder removes the least recently active tasks'
  folders (by their last turn's end) as `remove_task` does, but leaves
  those tasks open with their follows, so a review or board they wait on
  still reaches them; never one working or
  another agent or a running command works in, with a call waiting on its verdict or a question open, with uncommitted
  changes or submodules, a folder of its own or another daemon's, and its
  answer names those it removed. A start in a folder already there makes
  room for none. A task whose worktree was removed, `remove_task` or
  this, that runs again (a message, a Lookout note, an invite) gets it back at the same
  path from its kept branch, as the Codex app restores a worktree it
  cleaned up: when the tool host sees its turn start, and before Sonny
  runs one of its tools, written to the tool host's log. With its branch
  gone too, Sonny's tools run in the agent's state folder, and their
  answer says its folder is gone (`folder_gone`).
- **Tasks that start their own:** every agent has `start_task` and
  `remove_task`, for help inside its own brief, such as a review or a
  watch on something; separate work still goes to its lead. How deep a
  line goes is the daemon's to bound: `[daemon] depth` (in `/config`,
  read when the daemon starts) says how many generations below the agent
  that starts a line a new agent may be, 2 by default, so the lead's tasks
  start helpers and those helpers start none; 1 keeps starting to the
  lead; 0 has no end. Sonny makes each lead, the person's and
  `new_project`'s, start a line of its own. A task's helper is started
  from the lead's folder, in its project, in the repository the task works
  in, on the last commit of the task's branch, so it builds on the task's
  work; the lead hears it as one of its line. A start deeper than the
  daemon allows is refused with the daemon's `depth_limit`, before any
  folder is made for it, and a task removes only agents of its own line.
- **Decisions:** when the lead reaches a fork in the road, an
  architectural choice or a step that cannot be undone, it calls its `ask`
  tool with the question, why it asks (and why it recommends what it
  does), two to four options each with what picking it means, the one it
  recommends, and whether it is a one-way door. Sonny draws the
  decision in the conversation where it was asked, its words read as
  Markdown with the same renderer a reply uses, and the composer's hint
  names it: a pick answers it (an option's number, or a click on the
  option), and goes to the lead as `You asked (CALL_ID): QUESTION` and the option, by the ask's call so another asking the same words stays open.
  While a question is in focus, whatever you send answers it: a number
  picks that option, and words you type are your answer, sent once as
  `You asked (CALL_ID): QUESTION` and your words and drawn as question
  and answer, as a pick is. The composer's band names the question over
  what you type, as the sent answer shows it. With several open, the
  composer answers one at a time, the oldest first, and says which
  (`1 of 2`); ↑↓ with nothing typed switches to another, and a click on
  any card's option answers that one. Esc lets you write freely: what you
  send then is your own message, and goes to the agent as it is. It
  changes no card, as a decision card in a Claude project thread stays
  open until you pick or the agent closes it: the open questions stay in
  the `needs you` count, their cards stay open, and the composer stays
  yours until a click on a card's question brings it back to answer, or
  the agent asks a new one while nothing is typed. When your own words
  did answer one, or it no longer matters, the agent closes it with
  `close_ask`: answered in your words with the option it goes with, or
  withdrawn with why; there is no matching of your text. Each card
  says where its question stands: open (a yellow `?`),
  answered (`✓` and the answer) or withdrawn (a muted `–` and why), and a
  settled card folds to its question and that row until a click on the
  question opens it. A pick of yours on a withdrawn card, or on one the
  agent closed for you, still answers it. Before it asks, an agent calls
  `ask` with no question: every question its lead's agents asked in the
  last week, a line each, newest first, with who asked it, when and where
  it stands (`open` for those still open, `read ID` for one whole, with
  what a yes covers; `from` pages, as other tools' lists do), so it goes
  with an answer you already gave instead of asking again; the agent
  reads and decides, and nothing matches wording. Such a call draws no
  card, only a `Listed the questions` row in the verbose view. From a
  shell, `sonny ask list` gives the newest 20 (`--before NODE` for older
  ones, `--open` for every one still open, `--all` for every agent,
  `--json`). The lead does not wait on you blindly: each
  ask says whether it is a one-way door (`one_way`), and the card's last
  row says what that means. One that can be undone goes on with the
  option it recommends once your wait passes (`Goes with 2 at 21:30
  unless you pick.`), or at once with no wait set (`Going with 2
  meanwhile; another pick undoes it.`); a one-way door, anything that
  goes out in your name or to other people, approves, merges, deletes or
  cannot be undone, waits (`Waits for your pick; a reminder at 21:30.`).
  The agent says only which it is; how long it waits is yours. The
  deadline is a one-off automation the tool host sets. `/background`
  lists it as the question, not its gate: `question from halves  21:30`,
  the card's own sentence under it, then the question; it takes no `r`
  or `x`, since it goes once the question is answered, and `enter` opens
  its page with the agent that asked as its first link. It runs
  `[sonny] ask_wait_minutes` after the ask (60 by default; 0 goes on at
  once where it can be undone and reminds of no one-way door). Your
  answer, picked or typed, removes it once the agent
  takes it up, as the agent's close does; it runs nothing once you pick or
  the agent closes the question, nor for an ask whose call failed and
  showed no card. Words of your own to that agent cancel nothing: a
  question that can be undone goes ahead at its deadline unless the agent
  closed it. When it runs, it is Sonny's words, never yours,
  so it allows nothing that needs your own. Pick another option later and
  the agent undoes what it did. Open
  questions are read from the history Sonny replays (its `ask` calls not
  yet answered or closed), so one asked while Sonny was closed is
  answered the same way when it opens. A yellow `?` starts it and a muted
  bar runs down its left side, however narrow the window gets later,
  setting it apart from the replies around it with or without color. A task
  asks the same way: its lead hears the question from the lookout
  (`shop.wire asks you`), the task's row reads `needs you`, and a click on
  it opens the task in the pane, where an option's click answers the task
  itself.
- **Steps only you can take:** when an agent needs something only you can
  do, such as signing in or a command that needs your own terminal and
  keyboard (`ssh -t`, a password prompt), it asks with `ask` too, with no
  options and the exact line to run in its why, as a code block. Such an
  ask always waits
  (`Waits for you to run it; a reminder at 21:30.`), and what you type next
  says how it went. Run it here with `!` while the question is in focus
  and that answers it too: the agent is given what it printed, as for any
  `!` command, and your answer, `Ran ! COMMAND · exit N`, in the same turn.
  Press Esc first for a `!` command that has nothing to do with it. A task asking this way reads `needs you` like any
  other, and its lead hears the line to run. Agents no longer send such
  commands to a pane, where they sat unnoticed.

  ![A step whose line to run is in its why: a bare ! typed and the composer answering “Make the local HTTPS certificate?”](../docs/sonny/ask-step-bang.png)

  ![A step to run in focus: the composer answering “Make the local HTTPS certificate?” with !./scripts/dev-cert.sh typed](../docs/sonny/ask-bang-before.png)

  ![After the ! run: the card folded to Answered · Ran ! ./scripts/dev-cert.sh · exit 0, the output, the answer and the agent going on](../docs/sonny/ask-bang-after.png)

  ![Two open decisions, their bars whole after the window narrowed, and the composer answering the first of two](../docs/sonny/ask-several.png)

  ![A decision that can be undone with ask_wait_minutes = 0: Going with 2 meanwhile; another pick undoes it.](../docs/sonny/ask-undoable-now.png)

  ![Typing an answer: the composer's band names the question over the words, as the sent answer will show it](../docs/sonny/ask-answering.png)

  ![Two decisions still open after a message of the person's own about CI: both cards keep their yellow ? and Waits for your pick, and the composer stays theirs](../docs/sonny/cards-stay-open.png)

  ![A task's question: the lead's lookout note says shop.wire asks you, and wire, opened from the margin's ↗, shows the decision in the pane](../docs/sonny/ask-from-task.png)
- `/copy` puts the last reply on the clipboard; `/verbose`
  switches between the clean view and every tool call; `/quit`
  leaves the agents working. An HTML page a reply shows has its file's
  path under it, which opens it in a browser on a click.
- `/parts` lists local files and fenced code in the last completed reply.
  Each row leads with the file as cited or the block's first line, then its
  kind, muted: `file`, the fence's language, or `code`, and `sh · 3 lines`
  for a block of more than one line. Too narrow, the row is cut at a word and
  the kind stays. Type to narrow by the row or its kind, pick with ↑↓, and
  press Enter to open the file in the pane or copy the block, which says
  `copied`. The footer says which. Esc closes the list. A new reply does not
  change what you are picking from.
  Code keeps its original indentation and line endings, without the fences.
  A block in a list item or a quote is copied without the item's indentation
  or the quote's `>` marks. Sonny never runs it. Empty or unfinished blocks
  and missing files are skipped. The picker checks up to 512 distinct
  path candidates and lists up to 512 parts; above either limit use `/copy`.

  ![Opening a file or picking a block to copy](../docs/sonny/parts.gif)

- **Where copies go.** For selections, `/copy` and code in `/parts`, Sonny
  asks the terminal to copy the text (OSC 52) over SSH and in a direct
  Rex terminal. That lets the computer showing a Rex session handle the
  copy instead of putting it on the Mac running Sonny. A copy notice is a
  request, not a receipt: the terminal can decline it.

  **Shared Rex sessions:** forwarding is automatic. The clipboard event
  can include the full copied text. Other subscribers, **even read-only
  viewers** who cannot type in the terminal, may receive it. Sonny cannot
  tell who is listening or restrict a copy to one client. Copy sensitive
  text only when you trust everyone who can receive those events.

  On macOS, Sonny keeps using `pbcopy` locally unless `SSH_CONNECTION` is
  present or the window identifies itself as Rex (`TERM_PROGRAM=rex`,
  nonempty `REX_BLOCK`, no sign of an intervening multiplexer). An inner
  terminal can have its own clipboard policy. On other systems Sonny
  uses OSC 52 as before.

- Project colors (experimental, `[sonny] project_colors`) color a busy
  lead's window by project: when
  the lead follows other projects' leads, a reply it writes because one
  of those projects woke it wears that project's colored bar down its
  left edge, so you can tell whether back-to-back replies are about the
  same project; your own turns stay plain. Each followed project takes one
  of six colors in the followed leads' order, `[sonny.projects.NAME]
  color = "jade"` pins one.

  ![Project colors on: replies about atlas, shop and blog each wear their project's bar; your own turns stay plain](../docs/sonny/project-colors-dark.png)

  ![The same in a light theme](../docs/sonny/project-colors-light.png)

  ![With NO_COLOR, each bar is the quote's muted mark](../docs/sonny/project-colors-no-color.png)
- Over SSH with no display and no `BROWSER`, what Sonny would open (a
  link, a file, the page) is copied instead, so it doesn't start on the
  remote machine's screen. With a linked machine that opens, it goes
  there; when that machine is not connected, the status row says only
  that, as `mac is not connected; copied https://…`, and `sonny link`
  says why.

</details>

---

## Agent tools

Sonny declares tools answered by `sonny-tool-host` ([docs/SONNY.md#tool-host](../docs/SONNY.md#tool-host)):

- **Coordination & UI:** `start_task`, `remove_task`, `new_project` *(leads only)*, `show_agent`, `ask`, `close_ask`, `plan`, `margin`, `live`, `react`, `follows`, `end_turn` (ends the turn with nothing more to say: the daemon answers it at once, and a round of it alone takes no further model call).
- **Knowledge & automation:** `memory`, `automations`, `commons`, `board`, `report_problem` (every agent, a workflow's worker too: a task or setup that looks broken, kept as one JSON line in `STORE.problems`, the same agent's same words counted on their line).
- **Execution & external reach:** `exec` (code-mode JS + MCP), `workflow` (multi-agent JS scripts), `browser`, `desktop`.

### Browser and desktop tools

Sonny installs and runs its own integrity-verified copies of `agent-browser` (`0.45.0`) and `agent-desktop` (`1.4.0`) under `~/.sonny/programs/` (hidden from every sandbox), with sockets isolated in walled `~/.sonny/run/sonny/`.

- **`browser`:** Runs each agent in its own session, wraps page text in untrusted-content markers, returns inline screenshots (up to 20/call), blocks extension/plugin/clipboard/DevTools escapes and writes outside the workspace, and routes `[sonny] browser_confirm` actions (`eval`, `download`, `upload`, `state`), vault logins, and offline-agent calls through the agent's approval gate.
- **`desktop`:** Runs `agent-desktop` serialized across agents (read-only snapshots/screenshots run immediately; clicks, typing, app launches, and clipboard actions wait for approval once). On macOS, grant Accessibility and Screen Recording directly to Sonny's `agent-desktop` copy (`permissions --guide` opens Settings; re-grant after upgrades since it is unsigned).

<details>
<summary><strong>Full details: agent tools</strong></summary>

Sonny declares its tools on the agents it opens and the leads it makes,
which agents they make inherit: `react`, `ask`, `plan` (the plan the
person sees, as a checklist), `margin` (notes beside the conversation),
`follows`, `show_agent`, `start_task` and
`remove_task`; a lead's own, which its
tasks never take, is `new_project`. The daemon shows them to
the model and records each call: `plan` runs nothing,
and the rest wait for Sonny's answer, a `react` naming another agent kept
under the person's newest message there as it is answered. Sonny's tool host answers
those, running each call in the calling agent's folder, so they work with
every Sonny window closed; a call nobody answers in time ends as
`tool_unserved`, and the agent goes on. All but `show_agent` wait for a
verdict wherever the agent's other calls do (`/permissions`): a start runs
the folder's setup script, a new project makes a lead, a removal can drop
work, a follow sends other agents' words to the agent that follows,
a pane runs a command outside the agent's sandbox, and an automation runs as
you, from Sonny's scheduler, outside any sandbox. An agent whose
gate Sonny did not set, as another client's, goes without these until the
person picks a row in `/permissions`. An agent of Sonny's reaches Sonny only through these tools: none
of them has a command form. Sonny draws the calls, live and from history,
and a call answered with an error reads as what it tried, `✗ Couldn't start fix`, with why under it. Done is the daemon's
`close_agent`, not one of these: the daemon keeps it on the agent, and a
turn of the agent that starts after reopens it.

![A lead starting a task, following, a show_agent call refused with its reason, and a discard the person allowed](../docs/sonny/served-tools.png)

![A decision the lead asked with the ask tool, drawn where it asked it, its code, bold, math and links read as Markdown](../docs/sonny/ask-markdown.png)

![/status after m: what each agent tracks at the right edge, the picked task's model, profile and latest step under it, Idle opened](../docs/sonny/status-more.png)

</details>

<details>
<summary><strong>Full details: shared settings</strong></summary>

Settings Sonny keeps for every folder are in `~/.sonny/config.toml`'s
`[sonny]`, which `/config` shows: the chime (`chime`, off by default;
`chime = true` turns it on) and
the view (`view`: `words` by default, `steps`, or `verbose` for every
tool call), besides the efforts and the side chat above. `/config` lists
them under their groups, a value set in the file in ink and a default
muted, so what you changed stands out. A config that sets the old
`steps` or `verbose` switches is rewritten once to the one `view` they
showed.

</details>

<details>
<summary><strong>Full details: skills and background services</strong></summary>

At each start Sonny writes what every agent leans on: the
`memory`, `memory-cleanup`, `plan`, `margin` and `automation` skills, as normal skills
in `~/.agents/skills` (replacing links the Agent app left there), and
`~/.sonny/memory` and `~/.sonny/automation`, scripts that run this Sonny as
`sonny memory ...` (facts saved for later agents, in `~/.agents/memory`;
a live fact's blanks are filled as it is read, as a live note's are)
and `sonny automation ...` (jobs that wake an agent, which Sonny's scheduler
runs), which other harnesses and scripts run too; Sonny's own agents use the
`memory` and `automations` tools instead, which the tool host answers outside
their sandbox. A skill Sonny wrote is rewritten when Sonny's
text changes, until you edit it: from then on it is yours, and Sonny leaves
it alone, offering its new text through the first bot you open after an
upgrade, as for its roles. Sonny notes what it last wrote of each in `~/.sonny/skills`;
a skill of the same name it has no note of writing (yours, or one an
earlier Sonny wrote) is left alone too. Remove its folder to get Sonny's.
With agent-browser installed, Sonny also writes its `agent-browser` skill
the same way, as `agent-browser skills get agent-browser` prints it for
the version installed, and removes it when agent-browser is gone. That
skill points to the guide the program serves, `skills get core`, and its
references, which the `browser` tool runs too (`skills get` and `skills
list` only), from the skills Sonny installs beside its copy. Agents
drive it through the `browser` tool, which the tool host answers outside
their sandbox: it runs the skill's commands in each agent's own browser
session, its answers read from agent-browser's JSON, and a screenshot
without a path comes back as a picture only the agent sees, up to 20 a
call; the tool tells the agent to show the person one by saving it to a
path and putting it in its reply as a Markdown image. It refuses what would
reach past the browser: flags that launch another program or load an
extension, plugins, the clipboard, the browser's DevTools address, and
writes outside the agent's folder. It opens `file://` pages anywhere,
as the agent's sandbox reads anywhere, as Codex's does.
The actions in `sonny.browser_confirm` (`eval`, `download`, `upload` and
`state` by default), signing in from agent-browser's vault, and every
call of an agent kept off the network wait for the agent's approvals,
like any call that leaves its sandbox.
With agent-desktop installed, on a machine that shows a desktop, Sonny
writes its `agent-desktop` skill the same way (`agent-desktop skills get
desktop`), and agents see and use the person's own desktop through the
`desktop` tool, which the tool host answers outside their sandbox, since a
sandboxed process reaches no other app. It runs the skill's commands one
call at a time across agents, as there is one desktop: what only looks (a
snapshot, `find`, a screenshot, which comes back as a picture only the agent sees, the apps
and windows) runs at once; a call with a command that acts (a click,
typing, a key, launching or closing an app, a window, a notification, the
clipboard) waits for the agent's approvals once. It passes only the flags
it lists, so it refuses what reaches past the desktop: launching an app
with arguments, environment, a folder or a DevTools port, `batch`,
`trace`, sessions, and any path, a screenshot's or the clipboard's. On
macOS it needs Accessibility, and Screen Recording for screenshots, for
agent-desktop itself, whichever terminal started the daemon: Sonny starts
it responsible for itself, so macOS asks about it and not that terminal.
An agent refused for a missing one asks you, and `permissions --guide`,
run through the tool, opens the settings page with a guide. agent-desktop
is not signed by a developer, so macOS forgets the grant when it is
upgraded, and asks again.
Neither tool runs an agent-browser or agent-desktop on your `PATH`.
Sonny installs its own, at the versions its tools list the commands of
(agent-browser 0.45.0, agent-desktop 1.4.0), from their npm releases
checked against the integrities it pins (agent-browser's program from the
package it publishes for each platform, `@agent-browser/cli-PLATFORM`, and
its skills from its own), into
`~/.sonny/programs/NAME/`: `sonny setup` installs them, and `sonny
upgrade` brings them to the versions the new Sonny pins (agent-desktop only
where there is a desktop). The daemon keeps that folder from every
sandbox, as it keeps `~/.sonny/keys`, even one given it by name, so no
agent can swap a program that runs as you. On macOS, that
copy is what you grant Accessibility and Screen Recording to. Their
temporary and socket folder is `~/.sonny/run/sonny/`, private, so the
background host agent-desktop keeps for its commands, and agent-browser's
sessions, are ones Sonny started: a copy run from elsewhere, a terminal or
another app, gets its own host, under that app's permissions, and never
serves Sonny's calls. The daemon walls `~/.sonny/run` off from every
sandboxed command, so an agent reaches them only through the tools and
their approvals, even with its network on.
[docs/SONNY.md](../docs/SONNY.md) has the details of automations, memory,
skills and MCP.
Sonny starts its lookout, `sonny lookout`, when it opens a project: one
for the daemon, watching for every bot that follows others, and Sonny
has each lead follow its tasks. As things happen, it tells the lead every
message someone else wrote in its tasks, each turn's end with the task's
reply, a question or approval waiting on you, and a margin note, in one
note at a time beside what the sources it follows said, each event under
a `[source · topic · from · time]` line, as a steer: the note joins the lead's
running turn, or starts one, and the lead decides what matters. A turn a note started that ends with
nothing to say stays folded under the note, with no sound. Any agent can
follow more with its `follows` tool (other agents' tasks, bots
by name, sources outside such as a chat you poll, questions of its own),
and `/background` lists what it watches;
see [docs/LOOKOUT.md](../docs/LOOKOUT.md). The lookout only watches and
tells: Sonny's tools are answered by the tool host, `sonny tool-host`, the
daemon's other companion, so a slow or crashing tool never holds up a
lead's news. A Sonny that finds another build's lookout or tool host
running, as one an upgrade left, stops it and starts its own, so its
agents' new tools are answered. `/background` says when no tool host runs, as
"tools not answered", and `/status` names one that keeps restarting.

</details>

---

## Conversation display

- **Views (`[sonny] view`):**
  - `words` *(default)*: Only your messages, agent replies, questions, and failures.
  - `steps`: Adds concise clickable rows for coordination, plans, memory, automations, and folded lookout gaps (`Ctrl+O` expands/collapses all folds).
  - `verbose` (or `/verbose`): Shows every tool call and diff.
- **Status row or conversation:** the status row above the composer says what just happened, because of you or around you, and leaves on its own. The conversation holds only the chat's record, what was said and what a turn set going: a line belongs there if it would make sense tomorrow at that place in the chat. Something still true after the next notice is a state, drawn where that thing lives; a notice says only that it began.
- **Reply hints:** `↳` above a reply shows what woke the turn (agent, lookout, `↻` automation, workflow); `└` below shows tasks started/messaged or active workflows. Waiting messages show `›↪` (steer) or `›⋯` (queued); attached notes appear as `📎 From AGENT ▸` once read.

<details>
<summary><strong>Full details: conversation display</strong></summary>

The look follows Codex's TUI (openai/codex, `codex-rs/tui`): replies stream a line at a time, each message the bot sends its own block, as
it keeps them (two in one answer no longer run together), a tool call is one `• Ran …` line with a
short `└` look at its result, edits show as a diff, and a status row says
`Working (12s • esc to interrupt)`, with `• tab to queue` once you start
writing. The steps on the way, calls and what
the bot said before each, are dim; the reply stays bright, under the
turn's `Worked for …` line.

By default the conversation is words only: what you said and what the
agent said back, its questions, and a turn that failed. Nothing between
them is drawn: no calls, no news from tasks, no messages between agents,
no notes put in the margin, no `Worked for …` line. The plan shows in the
margin. A message you send while the agent works waits with a mark by its
arrow, no words: `›↪` a steer, which goes in when the call under way ends,
and `›⋯` a queued message, for after the turn. `[sonny] view = "steps"`
brings back the steps, the view below, and `/verbose` draws every call.

Two muted hints hang on a reply, drawn by Sonny from what it knows; no
agent sees them. Under it, `└` says what its turn set going: `started`
for each new task, `sent to` for each agent there already, each name a
link with its state's mark, kept current (`└ started ● halves · ●
readme`). With one alone and room left, its title follows, a brief's or
a message's first line; names give way to `+N`. A workflow the turn
ran has a `└` row of its own under that one, its name, strip and time,
kept current (`└ runs blind-role-eval-score  ✓✓✓ ✓●●  19s`); the name
opens the run's page while it runs, and the row stays as the run ended
(`└ ran …`, `└ stopped …`). Above a reply to a turn you did not start,
`↳` names who started it: an agent, a lookout note's tasks and sources
(a source by its icon), an automation by `↻`, a workflow that ended by
its name. Only a
turn's final reply wears them, once, with everything the turn set going
in one row; words partway through a turn get none. A turn that says
nothing draws neither. Zen keeps `└`.

![Words only: a lead asked to check the work, its words as two tasks report in, and nothing between](../docs/sonny/words-only.png)

![A steer and a queued message waiting while the agent works, each a mark by its arrow](../docs/sonny/waiting-marks.png)

With steps, the view is clean: the bot's words, and only the calls that
move the work on, said as what they did (a task started, steered or
waited for, a question to you, the plan, memory, an automation, a window
opened). Commands, reads and edits are left out: agents are people you
talk to, and the clean view shows what they say and what reaches you, not
the work inside their turn. `/verbose` draws every
call, the conversation so far included, in this window only; `/verbose`
again goes back to the view `/config` sets.

Some rows are buttons. A call that starts, messages, waits for or
changes agents is one row that says what it did and to whom, never what
it said: a click opens it to the message it sent or what came back, and
folds it again. A message says what came of it, not the flag it was sent
with: `• Started a turn for calc.neg` when the agent was at rest,
`• Steered calc.neg` when it joins the turn at work, `• Queued for calc.neg`
when it waits behind that work or for room to run, `• Left a note for
calc.neg` when it goes with the agent's next model call, and `✗ Couldn't
start a turn for calc.neg` with why when the agent was busy and the
message had to start now. Calls of one kind in a row, such as three tasks
steered one after another, fold into one such row (`• Steered calc.add,
calc.neg and calc.div ▸`). A question the
agent asks you lists its options, and a click on one answers with it.
Ctrl+O opens every row that folds, and folds them all again once all are
open.
What agents tell each other stays quiet too: a message from another agent
is one dim row naming who sent it (`↳ From calc.neg ▸`), the lead's task
updates one row with what happened in them, and a click opens the whole
message. Everything between two things said (your message, the agent's
words, a question, a failure, a task started) is one such row: what came
in counted and who from, then in a few words what the agent did about it
and where its plan stands (`↳ 3 lookout notes · calc.neg · sent 2 to
calc.neg, saved a memory, plan 1/3 ▸`). It grows in place as the agent
works, and a click opens it to each one's own row in the order they came,
a click on one of those opening it in turn. A coordinating agent can work
for an hour saying nothing; its chat stays the things said, with one row
between each, however much older history loads in pages around it, and a margin note it puts up stands under that row without
splitting it. Steps of one kind alone keep their own row (`• Steered
calc.add, calc.neg and calc.div ▸`), and `/verbose` draws each call as
ever. Quiet rows
one after another (calls folded, notes put in the margin, messages
between agents) sit together, with no blank row between. Words that only
rode along on a call, an attach note from another agent, are no message:
once the agent reads them they hang right under what that call carried,
your message or the step it joined, as `📎 From calc.add ▸`, and a click
opens them the
same way. Nothing says such words are waiting: they ask nothing of you, so
they turn up only once the agent has read them. None waits more than a
day (`attach_wait` in `config.toml`): one no call took in by then reaches
the agent as a message of its own. Your reactions and the margin notes you
close wait for your next word instead, which is what they are about. A turn that ends
with the model saying nothing (`empty_completion`) reads `no reply`, not
a failure, and its notification says `fix finished, no reply`.

![Memory saves folded into one row, and a question whose options are buttons](../docs/sonny/fold-and-ask.png)

![A message from calc.neg, the lookout's note and a steer, each one row](../docs/sonny/agent-calls-folded.png)

![The steer opened to what it told calc.neg](../docs/sonny/agent-call-opened.png)

![A commons reply that rode along hanging as a 📎 row under the person's message, and an automation's under the step its call joined](../docs/sonny/attached-notes.png)

![Three lookout notes in a row gathered into one row that names the tasks](../docs/sonny/task-updates-gathered.png)

![A lead that hands checks to two tasks: one ↳ row between each thing it says, naming the updates that came in and what it did about them](../docs/sonny/one-row-per-gap.png)

![That row opened: each update one row of its own](../docs/sonny/task-updates-listed.png)

![One update opened: what it said, and the steer the lead sent about it](../docs/sonny/task-update-opened.png)

</details>

### Opening tasks

Task starts render a live status roster (`title`, `name`, state). Clicking an agent name (drawn in blue anywhere in chat or panes) opens its multiplexer tab, or opens its live conversation in the side pane when outside a multiplexer (swap default with `[sonny] agent_opens = "beside"`). Right-click opens beside even with tabs enabled.

![The task calc.neg opened in the pane beside the lead's conversation](../docs/sonny/task-in-pane.png)

<details>
<summary><strong>Full details: opening tasks</strong></summary>

The tasks the lead starts show where it started them, as one roster for
the tasks started together, each row leading with the task's title, then
its name and what it is doing now, in the words `/status` uses (starting,
working, waiting on halves, rate limited, needs you, done, no reply,
failed), read
again every few seconds. A task whose model ended its turn with nothing to
say did not fail, but did not reply either, so it reads `no reply`, not
`done`, in the roster and in `/status`. A click
on a task goes to its own tab, where the lead laid it out in Rex, Herdr or
cmux; a right click (or a click, with no tab) opens it in the pane: its own
Sonny, live, to watch and to talk to, as a side chat is. `[sonny]
agent_opens = "beside"` swaps the two. In the pane, its name in the title
goes to its tab too, drawn in the agents' blue, as Ctrl+T does; where the
title is narrow, its keys go from the last before the name is cut.

![The pane's title at 72, 59 and 40 columns, outside a multiplexer and laid out, with the keys in the pane and in the chat](../docs/sonny/agent-pane-title.png) Ctrl+\ takes the keys back to the conversation and
gives them to the pane again; from the conversation Ctrl+[ hides the task
and Ctrl+] shows it again.

![Three tasks started together, each with what it does now](../docs/sonny/tasks-roster.png)

An agent's name anywhere in the conversation goes to that agent, as a
click on a task does, the way a GitHub `@name` links to its account: in a reply ("tally.halves
has a question for you"), in a lookout note's row, in a message from
another agent, and in the pane's own text. Only a name the daemon knows
is one, so it is drawn in the agents' blue, and a word that only looks
like one stays plain. In a row a click opens, such as `↳ From calc.neg
▸`, the name opens the agent and the rest of the row the message. Sonny
names agents the same way wherever it draws one, by the whole name: a
task's question pinned in its lead's window says `↳ From shop.fix`, a
commons post its writer, a guess for your next message the agent it came
from. Blue is only ever a link, so a name in blue always opens. Leads
and tasks write an agent's whole name when they point you to it, where
that helps you act.

![A reply naming tally.halves, clicked: the task opened in the pane](../docs/sonny/agent-name-opens.png)

![/status opened with tally.halves, the agent named last, already picked](../docs/sonny/agent-name-status.png)

</details>

### Colors and context

Sonny uses your terminal's 16 ANSI colors semantically (magenta = you, blue = agents/links, green = success/additions, yellow = needs you, red = failures/deletions, cyan = code/working) paired with distinct shapes (`? ✗ ● ◌ ○ ■ ✓`) so everything remains legible with `NO_COLOR`. Replies stream CommonMark + GFM Markdown (tables, diffs, math, Mermaid diagrams, HTML previews, images).

<details>
<summary><strong>Full details: colors and context</strong></summary>

Sonny keeps to the terminal's own 16 colors, so a theme sets their
shades, and each means one thing: magenta is you (your `›`), blue the
agents (task names, who sent a message), green
what worked (a call's dot, `+` lines), yellow what needs
you (a question's `?`, an approval's `⏸`), red what failed (`✗`, `-`
lines), and cyan code and work under way. Color only repeats what a
mark already says: each state has its own shape (`✓ ✗ ● ◌ ?`) and a
diff its `-` and `+`, so the screen reads with `NO_COLOR` set, which
Sonny honors (no color, bold and dim kept), and to an eye that does
not tell red from green. Text is the theme's own color; hues go on
marks and names. Markdown is prose: headings bold, with their `#` marks
dim to show the level, code in cyan, links underlined, and the marks
of lists, quotes and rules dim. Dim text is a gray Sonny works out from
the theme's own foreground and background, as the terminal reports them
at start (OSC 10 and 11), dark enough to step back and still 4.5:1 where
the theme allows; a terminal that does not say keeps its own dim. A hue
on a dim row (a mark in the footer, an agent's name in a quiet row) is
drawn at its full strength, as dim over a hue falls under 3:1 in many
themes; the words round it stay dim. Diffs
tint from the same background and the theme's own red and green. The
footer says how much of the model's context window is left (`62% left`),
from the window the daemon sends with each round: muted while there is
room, yellow from half used, red from four fifths. Before the
daemon has said it, the footer gives the conversation's size uncoloured.
Your own messages sit on a band tinted from the theme's foreground over
its background, as Codex and Claude Code tint the user's cell, with a
row of the band above and below the words, so your turns are easy to
find when you scroll back; a reply that opens with a
heading takes no `•` before it. Your words read as the agent's do: their
Markdown (bold, code, lists, tables, math, pictures) is drawn the one way
every surface draws it, in your sent messages, in what waits queued or
steered, and in a message between agents once opened.
Markdown is read as CommonMark and GitHub's flavor, with pulldown-cmark
as Codex reads it: setext headings, `~~~` fences, escapes and entities,
reference links and footnotes read as GitHub reads them. In a reply,
each line of a paragraph keeps its own row, as Codex and GitHub comments
show it; a file in the pane joins them, as GitHub shows a file. A reply
streams a block at a time, as Codex's does: its rows go out once a new
line leaves them as they were, the line still coming is shown with its
marks closed, and a table, or a block pointing at a link or footnote
defined further on, waits until it can be drawn as it will stay.

![A reply in CommonMark: a setext heading, a ~~~ fence, an entity and escapes, a task list, a table, and a reference link and footnote defined below](../docs/sonny/markdown-commonmark.png)

![Your message on its band, and the footer, all muted at rest, saying 76% left](../docs/sonny/message-band.png)

![Solarized Dark before and after: dim text that reads, diffs tinted from the theme with - and + beside the bar](../docs/sonny/visual-solarized-dark.png)
![With NO_COLOR set: no color, and every state, sign and question still reads](../docs/sonny/visual-no-color.png)

</details>

### Scrolling, copying, and the file pane

- **Column width:** Conversation stays at `text_width = 100` columns (set `0` for full width) so replies remain comfortable to read while leaving room for the side pane.
- **Selection & scroll:** Drag to select and copy unwrapped text, double-click word, triple-click line, mouse wheel to scroll back (`Home`/`End` or `PgDn` jump to start/bottom; `Ctrl+F` searches conversation; `Ctrl+L` redraws).
- **Catching up:** When you return to a conversation, including through Projects or `/switch`, a muted rule, `── new ───`, as wide as the conversation's text, marks the first reply after your last viewing position. The same line marks the first reply that came in while you were scrolled up. It uses the blank line above the reply. It never scrolls for you. If the line is above the screen, scroll up to it.
- **Rich file pane:** Clicking any file path (`src/main.rs:120`), directory, image, Mermaid diagram, or HTML fence opens it beside the chat with syntax highlighting, git status markers, rendered Markdown/math, and browser-style history (`Ctrl+[` / `Ctrl+]`, `←`/`→`).
- **Focus switching:** `Ctrl+\` (or `Tab` on an empty composer) toggles focus between chat and pane.

![README.md beside the chat, read as a reply: headings, a list, a table and a Python block in color](../docs/sonny/pane-markdown.png)

<details>
<summary><strong>Full details: scrolling, copying, and the file pane</strong></summary>

Sonny owns the whole screen, as Codex does; there is no inline mode.
The conversation and the composer keep to a column 100 wide, however wide the window, so a reply
reads as a column rather than a band across the screen. `[sonny] text_width` (in `/config`)
sets another width, at least 40, the pane beside the conversation taking the rest; 0 lets the
conversation fill the window, as Claude Code's does, and the margin, a file or a card then
shares the window with it half and half (in a window under 81 columns, one at a time, Ctrl+\
flipping between the two). With `[sonny] drag_width = true` (in `/config`), a press on the line
between the conversation and the margin or the pane drags it: the conversation follows the
mouse, at least 40 wide and leaving the margin its 40, and the width let go at is written as
`text_width`. At a new width, from a drag or the window resized, the conversation is laid again
once read (scrolled up, once back at the end), its tables a grid where they fit and records
where they don't.

![A reply at text_width = 0 filling a 170-column window, as Claude Code's does](../docs/sonny/text-width-0.png)

![A conversation with the muted new line above the first reply since the last visit](../docs/sonny/first-unseen-dark-100.png)

The line stays put during a visit. It marks a display position, not a read
receipt. Sonny remembers a reply only after a successful conversation
draw with focus or recent input. Just opening a window, seeing a step or
preview, or looking at a picker doesn't count. Once there's a position,
showing a newer reply doesn't skip an unseen one above it.

The first visit sets a baseline. If Sonny can't establish the boundary
from the pages already loaded, or the gap is occupied, it leaves the line
out rather than guessing. A position is local to the store and agent,
including the particular incarnation of a reused name. It's kept beside
the store in `<store>.read-positions/` as a history node number, not a
copy of the conversation. No agent is notified.

The composer sits on the same
tinted band as your messages, a row of it above and below the words, so it stays
apart from the conversation in any theme and what you write looks as it will once
sent; without colour (`NO_COLOR`) a rule above it does the same. The footer sits
under the band and keeps to the same column, so its right edge is the band's. The conversation is Sonny's
to draw, so it rewraps when the window changes size and the wheel scrolls
it, older messages loading as you go past the first. While you read
back, the first row stays put as a reply streams, a live block grows
below it or you type another line. Scroll or page down to the bottom,
press End with an empty composer or send a message to follow the reply again.
Copying needs no key held:
a drag selects and copies when you let go, a double click takes a word and
a triple click its line, Ctrl+C copies a selection instead of
interrupting, and Esc clears it. With the keys in the pane and nothing
selected, Ctrl+C closes the pane; it quits Sonny only from the composer. The copy is the text as written: a line
wrapped over rows comes back as one line, without the bullets and indents
Sonny drew around it. A click on a web link opens it in the browser, and
a click on a file opens it in a pane beside the conversation: code in
syntax colors with its line numbers, at the line the link names
(`src/main.rs:120`). A range like `src/main.rs#L40-L44` or a local
`file://` link ending in `#L40-L44` opens at line 40. The title shows
`40–44` and the line numbers stay highlighted through line 44, including
blank lines and wrapped rows. Only lines in the preview are marked.

Without a line number, Markdown opens as it reads in a reply, with its
pictures, HTML and math (`$$ … $$`, `\[ … \]`, `$…$` and `\(…\)`).
A picture, SVG, Mermaid file or HTML page opens as it looks.
Markdown and plain text read at the 100
columns the conversation is written at; code, pictures, diagrams and
pages fill the pane. A folder shows as a tree, folders first: a click
on a folder opens it in place, a chain of folders that each hold only
the next shows on one row, and what git says of a file shows at its
row's end (M changed, A added, D deleted, R renamed, U new, a dot on a
folder that holds a change, ignored ones dim). You can type or leave
the pane while the folder opens. Its entries can be browsed as soon as
they appear, even if git is still reading the changes. A click on a picture,
diagram or page in the conversation opens it in the pane, bigger. A
link in what the pane shows opens there too, and the pane goes back and
forward as a browser does: ‹ and › in its title, Ctrl+[ and Ctrl+]
wherever the keys are, or ← and → (Backspace back) while keys go to it,
each page as it was left. Back from the first page closes the pane, and
Ctrl+] opens again the pane closed last, Esc's included. Without the
kitty keyboard protocol Ctrl+[ is Esc itself, and a program in the pane
keeps both brackets. The pane scrolls,
selects and copies as the conversation does; a click on its name opens
the file in the app the system opens it with, and Esc closes it. Links
are the terminal's own links too, so its link click (Cmd+click, or
Shift+Cmd+click in Ghostty) opens a file outside Sonny from the
conversation. Keys go
to the pane after a click in it; Ctrl+\ (or Tab, in a pane that is not a
chat) takes them back to the composer, and Ctrl+\, or Tab with nothing
typed and no guess showing, puts them in the pane again; the pane's title
names the key that does (`tab keys` while the keys are in the
conversation). In a pane that fills a narrow window, the view's own keys
outrank `ctrl+\ conversation` in its title: it is the first to give way.
A view's foot (a confirm, or what a key did) wraps onto as many rows as it
needs rather than being cut. Sonny binds no Shift+Tab: multiplexers
switch tabs with it. A window too narrow for
both shows the one the keys are in. With nothing typed, Home goes up to
the conversation's first turn, drawing the turns over it on the way, and
End comes back to the newest. Ctrl+F finds text in
the conversation, from the newest place back: ↑ or Enter steps older, ↓
newer, and Esc stops where you are. The conversation's find stays above
the composer, never in it, with the find field's parts: a muted `find`,
the words, the cursor and the place, `4 of 7`; with nothing typed, a muted
`type to find`. Sonny draws the whole screen again on
every resize and when the terminal regains focus, so a multiplexer that
reattaches or a display that wakes never leaves stale rows; Ctrl+L
redraws it by hand, as in a shell.

</details>

### Help and command search

- Press `?` on an empty composer (or inside any pane view) for the complete keybinding list (`?` in `/sky` shows its legend).
- All pane views share consistent navigation: `↑`/`↓` or `j`/`k` move selection, `→`/`l` expand or open, `←`/`h` fold or go back, `Enter` opens the selected item/agent, `Ctrl+F` filters rows locally, `Esc` cancels find or closes the view.
- Destructive actions (compacting, removing automations/follows/memory, stopping commands, retrying denied calls) require an explicit `Enter` confirmation.

<details>
<summary><strong>Full details: help and command search</strong></summary>

With nothing typed, `?` lists every key beside the conversation. In the
pane, `?` lists every key the view in it takes, those its title has no
room for too, one to a row, until the next key (`esc` only hides them);
the sky keeps `?` for its legend.

![/background at 44 columns: ? lists every key the title has no room for, and a confirm wraps rather than being cut](../docs/sonny/pane-keys-44.png)

Every
hint on screen is written one way, as Codex writes them: the key, then
what it does muted, `·` between them (`↑↓ pick · enter open · esc
close`). Each view names its keys once, and the same few words say what
`esc` and `enter` do everywhere: `esc` closes, goes back, cancels, or
leaves a question for your own words; `enter` opens, runs, chooses, goes
on, saves, or says a confirm's own verb (`enter compact`). A line too
long for its row drops pairs from the right, keeping `esc`, then
`enter`. Every list over the composer (the slash menu, `/model`,
`/switch`, `/new`, `/permissions`, `/retry`, a reply to react to
or answer, Ctrl+R) is one list: up to 8 rows under a blank one, the pick
in reverse video, `•` before what is in effect, and its keys where the
footer was. Each narrows as you type, found by its name or what it is,
and Backspace back to nothing picks the row it opened on; a question an
agent asks keeps its options as they are, since their order is its
recommendation.

Every view in the pane takes the keys one way, as a file browser's list
does. `↑` `↓` move the pick, and `h` `j` `k` `l` are the arrows there;
a view with rows opens with its first row picked, and a page of text (a
file, a commons thread, the margin) picks among the links in view, as
Lynx does, scrolling where none is left that way. `→` opens what the
picked row holds and `←` folds it; with nothing to fold, `←` steps the
pane back a page, and it never moves the keys. Enter goes to the picked
row's agent, where a click on its blue name goes (on this window's own
agent it closes the view), and otherwise does the row's one thing: it
never closes a view for any other reason. A click on a row picks it and
presses Enter. Esc closes the view; an agent shown beside first does
what Esc does there (clears what is typed, stops its turn), then gives
the keys back, and the next Esc closes it. Tab with nothing typed moves
the keys between the conversation and the pane, both ways, the agent
beside included; while the pane has them the composer's `›` is muted,
and a key the view does not name does nothing (`q` included), never
typed into the composer.

`ctrl+f` finds in a view of rows, as it does in Projects: `/status`,
`/background`, `/commons`'s list and a board's page, `/memory` and
`/audit`. What you type narrows the rows to those that say it, in any case
unless you type a capital: a section with no match is not drawn, a fold is
searched and stands open, and a row that holds a match (a task whose
helper says it) stays, to keep it in its place. The pick goes to the first
match, and `↑` `↓` and `enter` stay the view's.

The find field is the row under the title row, in every pane view and in
Projects. Every view keeps that row, empty at rest, so nothing moves when
find opens. It is one row on a band from the pane's inset to its edge: a
muted `find`, what you typed, then the terminal's cursor, and at its right
end, muted, how many rows are left of how many there are (`4 of 14`).
With nothing typed a muted `type to narrow` follows the cursor. With
`NO_COLOR`, `find` is bold. Backspace with nothing typed does nothing.
With nothing matching the field says `0 of 14` and the view says
`nothing here matches X`. Going into a row and back keeps the field and
the narrowing. `esc` drops the find and puts back the rows and the pick;
the next `esc` closes the view. Each view's title names `ctrl+f find` with
its keys. Find reads only what the view already read, nothing from the
daemon as you type, and a key draws again only the field and the rows it
changed. The field is drawn in one place (`find.rs`) and every view is
given it.

![ctrl+f in /memory at 150, 60 and 44 columns: the field on the row under the title, nothing typed, then words typed with the rows narrowed](../docs/sonny/find-field.png)

![ctrl+f in /status, /background, /commons, /audit and Projects at 60 columns, words typed: the field on the row under each title](../docs/sonny/find-views.png)

**Hosts a call reached, in `/audit`.** A sandboxed command's network goes
through the daemon's proxy, which keeps each host it let through or
refused with the call's row. A row with hosts has a muted `▸` before its
time, `▾` once open; every other row has a space there. A row says more
only when a host was refused: after how the call ended, in red,
`✗ refused telemetry.example` (the first refused, without its port), or
`✗ refused ads.example +2` for more. A call that worked with a host
refused says both, `worked ✗ refused telemetry.example`. Short of room
the preview is cut first, then the host's name becomes a count
(`✗ refused 1`), then where it ran and who allowed it go; the refused
words stay. `→` on the picked call, or a click on its mark, opens it,
and `←` folds it; on a row with no hosts the arrows do what they did, and
`enter` still opens the agent. The hosts are listed under the call from
the agent's column and are not picked: `↑` `↓` move between calls. Every
refused host comes first, `✗ HOST:PORT` in red, then why, muted: `a deny
rule names it`, `no rule allows it` or `local address, not named`. Then
the first five it reached, in the order first asked for, two cells in so
the names line up, and one muted row for the rest, `+31 more reached`,
which counts the hosts the page left out too. How often is at the right
edge, muted (`once`, `twice`, `12 times`), and goes first when the row is
short; the protocol is said only when it is not an HTTPS tunnel
(`nodejs.org:80 http`, `github.com:22 socks5`). A call stays open across
the view's reads, by its row, and the pick stays on its call. `ctrl+f`
reads the hosts too: a call that holds a match stays and stands open,
the count is of calls, `refused` keeps every call with a refused host,
and `esc` puts back the rows, the pick and what was open. Nothing here
asks the daemon for more than the read it already made.

![/audit at 100 columns, dark: two calls open, one with a refused host and one past five hosts](../docs/sonny/audit-hosts-audit-dark-100.png)

![/audit at 60 columns, dark: the refused host's name becomes a count and where it ran goes](../docs/sonny/audit-hosts-audit-dark-60.png)

Every view is laid out the same way, too. Its title row is the command
that opens it (`mcp`, not "MCP servers") and the keys it takes. Under it
the head says whose view it is, bold: the project (`shop`), `every
project` when `a` widens it, or one agent as you say it (`shop lead`),
then muted facts after ` · `. What is broken comes next, as a red `✗` and
plain words; then sections, a bold name and a muted count; then rows,
the pick reversed from the row's first word to one column past its last.
An empty view says so in one sentence, then one muted line on how it
fills; a view still reading says `reading…`, and one that could not says
`✗ could not read …: why`. A list cut short ends `… N more`. What can't
be undone (compacting, removing an automation, a follow or a fact,
stopping a command and all it started, allowing a retry) asks once, in
words that name it, over the composer or in the pane's foot: `Remove
nightly? It can't be undone.` with `enter remove · esc cancel`. Only
Enter says yes; any other key says no, and a notice says so (`not
removed`). An agent
shown beside opens no pane of its own: asked for a view or the margin, it
says views open in the main window, where Ctrl+G moves it.

![? with nothing typed: every key beside the conversation](../docs/sonny/shortcuts.png)

Every list you narrow by typing (those over the composer and `sonny
setup`'s pickers) finds rows one way: the letters typed, in order, the first of
them starting the name or a word in it, so `/cms` finds `/commons` and
`g6l` finds `gpt-6-luna`; the letters found are bold. The whole name
ranks first, then names it starts, then a word in a name it starts, then
the letters. Among equal matches in the slash menu, the commands you run
more often and more lately come first (each run counts half as much a
week on, kept in `~/.sonny/picks.json`), so once you use `/commons`
more than `/compact`, `/co` and Enter opens `/commons`.

Enter runs the command marked, even on part of its name. `/compact`, which
can't be undone, then asks first: Enter compacts, any other key keeps the
conversation.

![/co with /compact marked, then /compact asking: compact the lead's conversation? It can't be undone · enter compact · esc cancel](../docs/sonny/slash-compact-confirm.png)

![/co after /commons was run: /commons ranks first; /cms finds /commons with c, m and s in bold](../docs/sonny/slash-ranked-fuzzy.png)

A slash word that names no command is answered, not sent: `/stauts`
says `no command /stauts · / lists them` and stays in the composer to be
fixed. So does a command given words it doesn't take (`/status foo`). The
menu offers `enter run` only while Enter runs its pick: when the pick is
a command whose name does not start with what is typed, as `/pause` for
`/ps`, Enter answers what is typed instead, and the menu steps aside
until you type again. An arrow onto a row makes it the pick again. A
message that only starts with a slash word, such as a path
(`/etc/hosts is wrong`), goes to the agent as written.

![/stauts answered with no command /stauts · / lists them, the typo kept in the composer](../docs/sonny/slash-no-command.png)

</details>

### Margin and footer

**Footer:** Left shows permissions mark, model, effort/speed, folder, and branch; right shows project agent counts (`? 1  ✗ 1  ● 2  ○ 5`), other-project alerts (`← ? N`), and remaining context (`62% left`, yellow past 50%, red past 80%). Narrow windows shed low-priority segments first while always keeping `?` counts visible.

**At-rest side pane (active agents + margin):**
- **Top:** The current project's lead and any tasks that need you, failed, or are working (click or `Enter` to switch).
- **Below the rule:** The agent's **plan** checklist and **margin notes** (`margin` tool), ordered by kind: `waits` (waiting on you), `follows` (live tracking), then `pinned`. Click `↑` to jump to where the note was posted, `×` to dismiss (notifying the agent on its next call), or `↗` to open a linked task.
- **Opening behavior:** Auto-opens on wide terminals (`[sonny] margin_opens = "always"|"unless-closed"|"never"`), capped at `margin_notes = 6` notes and `margin_note_lines = 40` rows per note. On narrow windows, notes draw inline in the chat.

**Live templates (`margin` with `live: true`, `live` inline blocks, and `[sonny.notes.NAME]`):**

Write MiniJinja Markdown templates that re-render automatically once a second whenever watched data changes—zero model calls and zero history bloat:

| Expression / filter | Returns |
| --- | --- |
| `source('NAME').latest`, `.events`, `.topics`, `.up`, `.down_since` | Recent/retained events from a lookout source (`source('NAME:TOPIC')` for one topic) |
| `file('path')`, `modified('path')` | Workspace file contents (chain `\| fromjson`) and mtime; blocks unreadable folders |
| `tasks()`, `task('NAME')` | Current project tasks (as `/status` sees them) |
| `now()`, `\| ago`, `\| time` | Current time and relative/clock formatting (plus standard Jinja filters & Python methods) |

Example custom config note in `~/.sonny/config.toml` (shown at the top of every margin):

```toml
[sonny.notes.prs]
title = "open pull requests"
live = true
markdown = """
{% for pr in source('prs').topics | rejectattr('fields.state', 'eq', 'merged') | sort(attribute='fields.number') %}- **#{{ pr.fields.number }}** {{ pr.fields.title }}
  CI {{ pr.fields.ci }} · {{ pr.fields.review }}
{% endfor %}"""
```

![A note of your own listing open pull requests from a source's topics: #41, #42 and #43 with their CI and review state, the merged #40 left out](../docs/sonny/margin-topics-note.png)

<details>
<summary><strong>Full details: margin and footer</strong></summary>

The pane's place, when nothing else is open there, is the margin, titled
`margin` as every view there is titled by name. The footer keeps every
count whatever the pane shows, so nothing moves as the pane changes. Under
the composer, the footer counts the agents that need you, each open
question of theirs once (an agent with three open is `? 3`),
and the other agents at work by their marks and numbers alone (`? 1  ● 2`),
marked as the roster and `/status` mark them, each mark its own shape so
the counts read without color, and a click on the count
opens `/status`. Every surface reads what needs you one way: an agent
needs you while a call of its waits on your approval (gated for you, or
handed to you by the reviewer) or a question it asked you is still open,
read from the daemon whole when Sonny starts or reconnects, so a restart
loses neither, and kept current by its events after. A task's reply
goes to its lead, which hears every one and asks you itself what needs
you. `sonny status [AGENT] [--json]` prints the project
`/status` shows, as text or JSON, for an agent's shell or a script: AGENT
is a lead, a task or a project, and an agent's own shell defaults to it.
The footer, the task tabs' names, `/status`, `sonny status`, the started
roster and `/sky` agree. An outer lead's footer also counts the agents
of the leads it follows that wait on you, and a workflow's workers,
which `/status` lists no row for, since their questions are pinned in
its window and answered there; its tab says it needs you while any
question is open in it, its own or one pinned from below. Next to the model the agent's profile when it runs one
that isn't its seat's own (`lead` for a lead, `task` for a task). The left
of the footer says what you talk to and where (the permissions mark, the
model as pickers name it, its effort, the folder and its branch), and the
right what wants you (needs you, failed, working, at rest, the
context). Its counts of the agents are the ones `/status` heads its
groups with, marks and numbers only: `? 2  ✗ 1  ● 3  ○ 13` needs you,
failed, working, and at rest; what is done asks nothing of you, and `/status`
counts it. The `✗` also counts what failed in `/background` that you
have not seen there; a click on it opens `/status`, which lists the
failed agents and says how many failed in the background, a click there
opening `/background`. The agent's name is left to the
composer, which says it. When the window is too narrow for all of it,
items give way in one order, as Powerline drops its lowest segments
first: at rest first, words before marks, marks before whole
items, and what needs you never. `⏵⏵ full access` goes to `⏵⏵`, the folder to `~/D/agent` as fish
shortens it and then to `agent`, until at 44 columns a busy lead reads
`⏵⏵ GPT 6.1 Sol high   ? 1  ✗ 1  ● 2  37%`. The hues on it are only for
what asks something of you: the `?`, the `✗`, the `●` and a context half
used.

![The footer at 100, 80, 60 and 44 columns: needs you, failed, working and at rest as marks and numbers, at rest giving way first, what needs you stays](../docs/sonny/footer-widths.png) Under its title are the notes the agent keeps there with its `margin`
tool. A note is state, something that can become false or finished, and
names its kind: `waits` (something waits on you, with what to do and its
links, such as a pull request to review or a draft to send), `follows`
(something you follow, kept filled live wherever a source, a file or the
tasks show it) or `pinned` (you asked to keep it beside you). The agent's
reply reads whole on its own: designs, diagrams, comparisons, results and
what changed go in the reply, or a file it names, never in a note, and a
note goes in the turn its condition ends. A call that names no kind is
refused (`margin_kind`) with the three kinds and that anything else
belongs in the reply; a note from a call made before kinds is not shown.
The margin draws what waits on you first, then what you follow, then what
you keep, every note whole up to the most rows a note draws, and the plan
whole over them; the margin scrolls when they take more rows than it has.
A live note whose last fill failed says why under what it follows, where
no fold reaches it. A note that shows a file, or a
task's note, shows its first rows up to the most a note draws, then a
muted `… N more lines · enter opens it` row; Enter on it, or a click,
opens the file whole in the pane (a task's note opens the text it shows
of the task's file, whole, even once the task is gone; one that shows no
file opens the task). Each note is pinned where the agent first put it: a quiet `✎ title · in the
margin` row there scrolls the margin to it when clicked, and the note's
`↑` scrolls the conversation back there, drawing older messages again
when it is further back. Its `×` takes the note away and tells the agent
with its next call. A note under the mouse says when the agent last put
it up or changed it, as a message says when it was written: muted, at
the right end of the empty row over its title (`Sat 7 Nov 09:13`), and
nowhere when that row is not empty. Posting a note's id again changes it in place, so a
live note stays one note. A lead can show a task's note as
`from: "task/id"`, which lookout names when the task puts one up: it
shows as the task keeps it, follows the task's title until the lead gives
its own, and stays once the task is gone. A note given with `live` true
is Markdown with blanks, as Jinja writes them (MiniJinja), that Sonny
fills and fills again whenever what they read changes, with no call from
the agent and nothing more in its history: `source('ci').latest.text`
and `.events` (what one of your sources printed lately, newest first;
`.topics`, each topic's newest event however old, such as each pull
request's last word, which the lookout keeps for 200 topics; `.up` and
`.down_since` while the lookout says it is down; `source('ci:TOPIC')`
reads that topic's events alone, as a subscription to `NAME:TOPIC`
hears them), `file('state.json')` (a file in its folder, `| fromjson`
making JSON fields of it; one in a folder kept from agents, `~/.sonny/keys`
and the config's `[sandbox] unreadable`, is refused with `read_denied`,
whatever link or path leads there), `modified('state.json')` (when it
last changed, none while it is not there, refused as `file()` is), `tasks()` and `task('NAME')`
(where its tasks stand, as `/status` reads them), `now()`, and `| ago`
and `| time` for a time in seconds; Jinja's own filters, such as
`selectattr`, `sort`, `truncate` and `tojson`, work as well, and so do Python's
methods on strings, lists and maps, such as `file('x.py').splitlines()`
to pick out the lines that matter. A blank never runs a command or reaches the network, so an agent
that wants something no source covers writes it to a file from its own
commands. The tool host fills the template once as it is posted and
answers what it shows; a template that does not read as one, names a
source you have not set up, does not fill now (a file not written yet,
a field a source's events lack), or fills to more rows than a note draws
is refused (`live_template`, `margin_note_too_long`), so a broken note
never reaches the margin. A template's error names its line and quotes
the blank that failed (``line 1, `file('pr.json')`: ...``). The window then
watches only what the last fill read, once a second (a source's log, a
file, the tasks as the footer counts them, the minute for a clock), and a
fill that fails later keeps what it showed with why under it. Under its
title a filled note says what it follows (`follows 🛠 ci, tasks,
state.json`, a source by its icon), and a source that is down says since
when, so a live note never passes for a written one. Every live template,
a note's, a memory fact's or an automation's message, is checked the same
way as it is written and refused as `live_template`; one shown in a window
fills again as what it read changes, while one that goes into a prompt
fills once as it goes, so the prompt never changes under the model.

![A live block after the agent's first try was refused, still showing the pull request open with, under it, line 1, `fromjson`: not JSON once pr.json was cut short](../docs/sonny/live-template-says-what-failed.png)

An agent can show something live in the conversation too, with its `live`
tool: asked the time, or which pull requests are open, it gives Markdown
with the same blanks, drawn as a `◇ live` block where it called the tool
and kept filled there as a note is. The tool host fills it once as it is
called and answers what it shows and when, so the agent writes its reply
knowing what the block says; that answer is all the agent's history keeps,
however often the block changes after. The host does not know where the
tasks stand, so a block that reads them answers that it fills only in the
window, never a count of none. Only blocks in view, or within a
view of it, are looked at, once a second; one scrolled far back is filled
again once it comes near.

![A live block in the conversation: the agent asked which pull requests are open answers with a block that follows a source and lists them](../docs/sonny/live-block.png)

![A note of your own in the margin, filled from its blanks: follows 🛠 ci, tasks, release.json; the CI source's latest run, a release file's state, and the lead's task fix-avg with how long its turn took](../docs/sonny/margin-template-note.png)

A source whose events name a `topic`, such as one per pull request, gives
each topic's newest event as `.topics`, so a note can list where each one
stands now, however long ago it last changed:

```toml
[sonny.notes.prs]
title = "open pull requests"
live = true
markdown = """
{% for pr in source('prs').topics | rejectattr('fields.state', 'eq', 'merged') | sort(attribute='fields.number') %}- **#{{ pr.fields.number }}** {{ pr.fields.title }}
  CI {{ pr.fields.ci }} · {{ pr.fields.review }}
{% endfor %}"""
```

Notes of
your own go in your config as `[sonny.notes.NAME]`, their `markdown`,
`live = true` for blanks to fill, and a `title`, and show over the agent's in every margin, with no buttons:
they are yours to change there. A note with `opens: "AGENT"`,
such as the lead's to-do for a task's question, gets a `↗` that opens that
agent in the pane, where you answer it. A file, `/status`, `/background` or a side
chat opens over the margin, its title's `←`, Esc and Ctrl+[ going back to it;
Esc in the margin closes it, and `/margin` brings it back. The margin
opens by itself when the agent puts up or changes a note, once the window
leaves the conversation its 100 columns (`text_width`) and the margin 40 more, even
after Esc closed it, under whatever is open over it, as VS Code's
`reveal` shows a task's output; `[sonny] margin_opens = "unless-closed"`
leaves it closed after Esc until `/margin`, and `"never"` opens it only
with `/margin`. It never closes by itself: emptied, or opened to look at
with nothing in it, it stays until Esc. In a narrower window Tab with nothing typed shows
the margin. Where the margin
cannot show, because the window is narrower or it is closed, each note is
drawn in the conversation where it was put instead of its marker, as
many rows as the margin draws it in, and it goes back beside the
conversation once there is room again. The agent's plan sits over the
notes, one plan however often it changes; each `plan` call in the
conversation is a row of how far it had got, and where the margin cannot
show, the newest is the whole checklist.

At rest the pane has two parts. On top, Sonny's: the project's agents.
The first row is the project, which is its lead: the lead's mark, the
project's title and `lead`, a link; it is the way back from a task. No
head and no counts stand over it: the footer counts the project's agents
under the composer. The tasks hang two columns under it: every task that
needs you, failed or works, in that order, each its mark, its title and
its name, a link, the names in one column; a task's helpers counted under
it (`└ 2 helpers, 1 working`), and a workflow as a row with its strip under
the agent that runs it. A task with several agents is one row, its most
pressing agent's mark, its title and a muted `4 agents`, with those of
its agents that need you, failed or work under it, two columns in, each
its mark and its name, a link; `alt+←` and `alt+→` step through them as
through any row. Too long for its row, a title is cut at a word;
the mark and the name stay. The list is the project's, so it is the same
in the lead's window and in each task's: from a task, the lead and the
other tasks are one click away. The agent the window is on has its whole
row on the band your words sit on, from the pane's inset to its edge, its
title and name in bold and the name plain, not blue; with `NO_COLOR` it
is the bold alone. Idle and done tasks are not there: `/status` has them,
and opens the whole list in the same place. Under a muted rule, the
agent's: the margin, its plan and notes. Sonny draws the list from what
`/status` reads, as it draws the footer's counts; it is no tool call and
no note, so no agent writes it. With no task in the list it is not drawn,
and the pane is the margin alone; the pane opens for it as it does for a
plan. A click on a row, or `enter` with it picked, goes to its agent.
While Projects is open, the pane draws the picked project's agents the
same way, with no row on the band.

![The project's agents above the margin at 150, 120, 60 and 44 columns, from the lead's window, from a task's and with Projects open, in a dark theme](../docs/sonny/margin-agents.png)

![The same in a light theme](../docs/sonny/margin-agents-light.png)

![The same with NO_COLOR: the agent you are on is its bold alone](../docs/sonny/margin-agents-no-color.png)

The notes are kept by agent in
`~/.sonny/margin/`, with the newest node of the agent's history they
were brought up to; the calls stay in its history. A window opened later
reads the `margin` calls and closes made since that node, however far
back they are, so a note changed while no window was open shows as it is
now.
A note is drawn the way the conversation and the pane draw things:
Markdown with its tables and math, Mermaid diagrams, HTML pages,
pictures, and code in syntax colors.

![A margin taller than its window, scrolled to its top: two notes that wait on the person, two it follows filled live from sources, then a pinned checklist, every note whole, beside a reply that reads whole on its own](../docs/sonny/margin-scroll-top.png)

![The same margin scrolled to its end: the whole checklist and the pinned note under it](../docs/sonny/margin-scroll-bottom.png)

![A checklist file longer than the most rows a note draws folds at them, its last row saying how many more lines and that enter opens it](../docs/sonny/margin-fold.png)

![The agent puts a diagram and a live table in the margin while it works; × takes the table away, /status opens over the margin and Esc goes back, Esc closes the margin and /margin brings it back](../docs/sonny/margin.gif)

![Margin notes in Markdown with a table and math, a Mermaid diagram and a picture, each pinned to a row in the conversation](../docs/sonny/margin-rich.png)

![Further down the same margin: the picture, an HTML dashboard page, and a file note in syntax colors](../docs/sonny/margin-rich-more.png)

![The plan over the margin's notes, and each plan call a row of how far it had got](../docs/sonny/margin-plan-wide.png)

![The same conversation in a narrower window: the notes drawn where they were put, and the newest plan as the whole checklist](../docs/sonny/margin-inline-narrow.png)

![/status laid over the margin: its title's ← goes back, and the footer counts the note the margin holds](../docs/sonny/margin-status.png)

![The margin opened by itself with the lead's first notes, two tasks' tables shown as the tasks keep them](../docs/sonny/margin-opens-with-a-note.png)

![The lead took its only note away: the margin stays open, empty, until Esc or /margin](../docs/sonny/margin-stays-once-empty.png)

![Closed with /margin, then the lead put up a new note: the margin opened again with it](../docs/sonny/margin-opens-again.png)

![The lead heard that wire asks you and keeps it on your list in the margin, its ↗ ready to open wire](../docs/sonny/margin-opens-task.png)

![A drag selects two lines and copies them, a double click takes len(values), a triple click a whole line, and the wheel scrolls back](../docs/sonny/fullscreen-copy.gif)

![A click on calc.py:2 opens calc.py beside the chat at line 2, in syntax colors](../docs/sonny/pane-code.png)

![A click on order.rs#L40-L44 marks the whole range, including a wrapped row and a blank line](../docs/sonny/pane-citation-after.png)

![A README beside the chat with its logo, a screenshot and a badge's words, from Markdown and HTML pictures](../docs/sonny/pane-readme-pictures.png)

![The same README further down: its Mermaid diagram drawn, and a details block with its summary, code and keys](../docs/sonny/pane-readme-html.png)

![A Mermaid diagram clicked in the conversation, drawn across the pane](../docs/sonny/pane-mermaid.png)

![An HTML page clicked in the conversation, drawn in the pane](../docs/sonny/pane-html.png)

![A folder beside the chat as a tree: docs opened in place, what git says of each file at its row's end, ignored build dim](../docs/sonny/pane-tree.png)

![The tree, then a guide opened from it, then the math notes it links to; ‹ goes back to the guide and to the tree as it was left, › forward again](../docs/sonny/pane-tree-back.gif)

![A Markdown file's math beside the chat, drawn as the reply draws it, in dollars and in brackets](../docs/sonny/pane-math.png)

![A screenshot the agent named in its reply, drawn in the conversation](../docs/sonny/chat-picture.png)

![/status beside the conversation, its times still counting](../docs/sonny/pane-status.png)

![A side chat beside the conversation, answering a question about it](../docs/sonny/pane-side.png)

</details>

---

## Demo recordings

`demo/` contains the scripted model and fixtures used to generate the screenshots and recordings above.

<details>
<summary><strong>Full details: demo recordings</strong></summary>

`demo/` has the scripted model and folder the recordings use.

</details>
