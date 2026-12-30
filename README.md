<p align="center">
  <img src="docs/images/agentdocker-lockup.png" alt="AgentDocker" width="420">
</p>

<p align="center">
  <strong>Local orchestration for AI agents.</strong><br>
  Run agents from different vendors as one team on your computer: one writes,
  another vendor's agent reviews the exact commit, and one command says whether
  the change may land.
</p>

<p align="center">
  <a href="https://github.com/brandopakel/AgentDocker/actions/workflows/ci.yml"><img src="https://github.com/brandopakel/AgentDocker/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/brandopakel/AgentDocker/releases"><img src="https://img.shields.io/github/v/release/brandopakel/AgentDocker?label=release" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT licence"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux-lightgrey" alt="macOS and Linux">
  <img src="https://img.shields.io/badge/rust-2024-orange" alt="Rust 2024 edition">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="docs/GUIDE.md">Guide</a> ·
  <a href="#the-docker-analogy">The model</a> ·
  <a href="docs/ARCHITECTURE.md">Architecture</a> ·
  <a href="https://github.com/brandopakel/AgentDocker/releases">Releases</a>
</p>

---

Coding agents are cheap to start and easy to lose track of. Run three of them against one repository and you get the same failure modes distributed systems solved decades ago: two agents editing the same file, an agent reasoning about context another agent just invalidated, and no shared channel to say "I've got this one" or "here's what I found". AgentDocker gives agents the primitives to coordinate, using the shape everyone already knows from containers.

![AgentDocker Board showing three agents working on a sample map app. Offline tests are waiting for the map tile cache.](docs/images/board.png)

The CLI and desktop app talk to a local daemon over a Unix socket. Docker and the browser connector are optional.

If you know [herdr](https://github.com/herdrdev/herdr), the two are complements rather than rivals: herdr owns the terminals agents live in, AgentDocker owns what they may touch, what they changed, and who else needs to know. See [Where AgentDocker sits](docs/ARCHITECTURE.md#where-agentdocker-sits). The same goes for [Dax](https://getdax.app/) (a macOS menu-bar companion whose Shepherd window embeds herdr) and [Paprika](https://paprika.ai/) (a hosted Kanban board where agents pull cards over MCP): they say what the work is and where it lives; AgentDocker helps agents coordinate their work, surfaces conflicts, and records what happened. A herdr, tmux, screen or zellij session is recognised and shown with the agent (an agent in a herdr pane with no hooks of its own shows herdr's working, waiting or idle), and a local board of cards with acceptance text, pulled once over a `task:<id>` lease, is in the app. There is no herdr prompt/focus bridge and no Paprika card-to-lease bridge.

AgentDocker runs on **macOS and Linux**, on ARM64 and x86-64. The Mac app is not notarized by Apple. Windows is not released yet.
The app is described screen by screen in [Desktop UX](docs/DESKTOP-UX.md).

## The Docker analogy

| Docker | AgentDocker | What it is |
|---|---|---|
| image | **agent spec** | How to launch an agent: runtime, model, command, workdir, env, labels |
| container | **agent** | One running instance with an id, name, status, pid, and logs |
| `dockerd` | **`agentd`** | Per-host daemon: registry, supervisor, message bus, lease arbiter, watcher, event log |
| `docker` CLI | **`agentdocker`** | `ps`, `run`, `stop`, `logs`, `inspect`, `send`, `watch`, `claim`, `journal`... |
| network | **messages & topics** | Direct, project-wide, topic (pub/sub), and broadcast messaging with durable addressed inboxes |
| volume lock | **lease** | Time-limited exclusive/shared claim on a file, directory, branch, task, or anything |
| compose project | **project** | Derived from the working directory: the repository (every worktree of it), else the directory. Agents group by it automatically |
| layer | **worktree** | An agent's own writable checkout (`run --isolate`), integrated when validated |
| `docker events` / `logs` | **events** / **journal** | A live stream of everything the daemon does, and a per-project narrative of what changed and why |
| `docker export` | **handoff bundle** | Everything the daemon knows about an agent's work, handed to another agent or another machine |
| pull request | **channel** | The room two agents share when they turn out to be changing the same files, where they talk and review each other's work |

Agents don't need an SDK. Anything that can exchange a line of JSON over that local IPC — a shell hook, a Python script, an MCP tool call — is a first-class participant. That is what makes it model- and vendor-agnostic: Claude Code, Codex, Gemini CLI, Cursor, and hand-rolled agents all coordinate through the same daemon.

Idle message delivery needs a provider input adapter or live channel as well. Claude Code uses the Claude channel, Codex uses the Codex input adapter, Antigravity CLI uses its live terminal channel (`agentdocker agy`, `agentdocker start`, or a session AgentDocker launches on macOS and Linux, with turn-end standby as a fallback), and the OpenCode plugin wakes an idle session through OpenCode itself. Hooks and plain MCP tools on their own deliver at the next prompt or tool boundary and do not wake a model. Capabilities and limits are in [Claude input](docs/CLAUDE-CHANNEL-INPUT.md), [Codex input](docs/CODEX-INPUT.md), and the [guide](docs/GUIDE.md#hooks).

## Install

On macOS or Linux, install the latest stable [release](https://github.com/brandopakel/AgentDocker/releases)
and check that it includes the guided launcher.

```sh
curl -fsSL https://raw.githubusercontent.com/brandopakel/AgentDocker/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
agentdocker start --help
agentdocker runtimes    # Claude Code, Codex and Antigravity CLI are the supported tools
```

The installer checks the archive’s SHA-256 checksum. On macOS it installs
the desktop app and its commands when a desktop archive is available.
Installed this way, AgentDocker opens on a Mac without a security prompt.
On Linux it installs the commands by default. The daemon starts on demand.
If `start` is unknown, check the release notes for a build with guided start
before continuing. [Other installation options](#other-installation-options)
include prereleases and building from source.

## Quick start

Start an **Implementer** and a **Reviewer** with `agentdocker start`, pull a card,
review the commit and check it with `agentdocker gate`.
You’ll make one local change in a separate Git worktree. No remote or pull
request is needed.

For cross-vendor review, sign in to two supported tools from different vendors.
With one tool, use two separate sessions for the same steps and both
agents will be from the same vendor.
Open three terminal tabs at the root of a Git repository with at least
one commit. Use a fresh
branch and worktree name, and make sure `greeting.txt` does not exist.
If you added `~/.local/bin` to `PATH` above, do the same in each new tab.

**1. File a card in the first tab.** Keep this tab for your own commands.
Copy the card key printed by the last command.

```sh
git worktree add -b first-review ../first-review HEAD
agentdocker task create "Add a greeting" --column ready \
  --acceptance "greeting.txt contains just the line Hello."
```

**2. Start the writer in the second tab.** Choose **Implementer**, then
choose a tool. Review any proposed setup before applying it. Answer the
tool’s own permission prompts in its terminal.

```sh
cd ../first-review
agentdocker start
```

Give the writer this prompt, replacing `KEY` with the card key.

> Pull card KEY with `agentdocker task pull KEY`. Read its acceptance text,
> claim `greeting.txt`, create it and stage it with Git. On `first-review`, run
> `agentdocker commit -m "Add a greeting"`. Release only the file lease,
> run `agentdocker task move KEY review` and give me the full commit ID.
> Leave the branch local.

**3. Start the reviewer in the third tab.** Stay in the original checkout.
Run the same launcher, choose **Reviewer** and pick the second tool if available.
The reviewer must stay off the writer’s branch.

```sh
agentdocker start
```

Replace `KEY` and `COMMIT` with the card key and the writer’s full commit ID.

> Run `agentdocker task show KEY` and inspect `git show COMMIT`. Check the
> change against the card. If it passes, record
> `agentdocker verdict first-review --head COMMIT --pass`.
> Otherwise use `--changes` and explain what needs fixing.

Each agent runs its own commands. If the CLI asks for an identity, the agent
can get its ID from the `whoami` tool and pass it with `--as`.

**4. Check the result in the first tab.** The board shows who took the card.
The gate checks the current local tip of the writer’s branch.
If you installed the desktop app, `agentdocker ui` opens it with the same
cards on the project’s **Board**.

```sh
agentdocker ps --project .
agentdocker task list
agentdocker gate first-review --head "$(git rev-parse first-review)"
```

`gate=approved` means the reviewer passed that commit. If the reviewer
requested changes, have the writer fix them and the reviewer check the new
commit. A later commit makes an earlier pass stale. The gate reports the
result and leaves merging to you.
For a pull request, the [gate also checks review threads and CI](docs/GUIDE.md#board-plans-and-files).

For a larger change, [group cards in a plan](docs/GUIDE.md#board-plans-and-files)
and keep decisions for future sessions in [project memory](docs/ARCHITECTURE.md#project-memory).

## Other installation options

With Homebrew, use `brew install brandopakel/tap/agentdocker` for the commands
on macOS or Linux; the Mac app comes with the installer above.

Stable packages target macOS and Linux on ARM64 and x86-64. Download a prerelease
explicitly from the [releases page](https://github.com/brandopakel/AgentDocker/releases).
Mac builds are ad hoc signed and not notarized by Apple.
A prerelease refuses to roll back to an older one whose state schema differs, and
preserves the installation when it refuses; never restore an older delivery
ledger over already acknowledged input. Native Codex launch, managed secret
input and live daemon replacement are experimental.
[The trial requirements](docs/LOCAL-TRIAL.md#stage-5--other-machines-and-systems)
distinguish a preview from completed platform acceptance.

The release workflow attaches a build provenance attestation to every archive it
publishes.
`gh attestation verify <archive> --repo brandopakel/AgentDocker --signer-workflow brandopakel/AgentDocker/.github/workflows/release.yml`
confirms that an archive was built from this repository by that workflow; an
older archive without one fails the check. The SHA-256 file beside an archive is
published from the same place as the archive, so it catches a damaged download,
not a replaced one.

End users download native executables; Rust build caches are development files.
CLI/daemon tarballs are separate from self-contained desktop archives, with no
duplicate app copy in the CLI download. Packaging enforces a 100 MiB desktop
payload and 40 MiB download ceiling per architecture; see
[size and build-storage checks](docs/TESTING-AND-BENCHMARKS.md#download-size-gates).

**macOS:** a copy of the app downloaded in a browser is marked by macOS as
downloaded and will not open until you allow it once in **System Settings →
Privacy & Security → Open Anyway**, following
[Apple's instructions](https://support.apple.com/102445). Company policy may
prevent that exception. The installer and Homebrew are not affected.

Set `AGENTDOCKER_INSTALL=cli` on the installer to get only the commands, or
`AGENTDOCKER_INSTALL=desktop` for the desktop on Linux. Set
`AGENTDOCKER_VERSION` to a release tag to select that release. See
[distribution setup](docs/DISTRIBUTION-SETUP.md#every-route-one-installation)
for Homebrew and updates, or [local build](docs/LOCAL-BUILD.md) for source
installs. To start the daemon at login, run `agentdocker daemon install`.

### Manual setup

The launcher offers setup for the selected tool. To inspect the configuration
or connect tools separately, use these commands as needed.

```sh
agentdocker setup --dry-run   # preview supported MCP, hooks and coordination skills
agentdocker setup codex --preview  # save a reviewable plan for only the chosen integration
agentdocker setup --apply PLAN_ID # apply that exact plan; --undo PLAN_ID can undo it
agentdocker setup --git-hook  # in a repository: plan a pre-commit hook that refuses a commit over a path another agent holds (fails open when the daemon is down); --apply PLAN_ID installs it
agentdocker discover          # agent processes running right now that nobody registered; `adopt --all` brings them in
agentdocker ui                # the desktop app: the same, live, in a window
```

Both ordinary `setup <runtime>` and **preview → apply** retain a private receipt
for scoped undo. Ordinary setup prints its plan ID and the undo command; use
`setup --show PLAN_ID` to review it or `setup --undo PLAN_ID` to reverse unchanged
configuration. **Preview** lets you inspect the changes before applying them.

Supported provider setup also installs a portable coordination skill, shared with
MCP onboarding, so agents can discover the workflow without a repeated reminder.
`agentdocker skill` exports it for other skill-capable tools. See
[skill setup and discovery limits](docs/GUIDED-SETUP.md#shared-coordination-skill).

The daemon keeps scanning for agent processes on its own and announces them as `agent_discovered` and `agent_vanished` events, so nothing has to be typed for a running Claude Code, Codex, or Antigravity CLI session to show up. A Claude Code agent team shows as its lead and its named teammates, and a teammate's edits are protected by the same leases as any other session's.

### Limitations

- **One host.** Agents on two machines do not see each other; a hand-off bundle carries work across, a shared registry does not.
- **Waking an idle session.** A session started plain outside AgentDocker takes queued messages at its next prompt. To wake while idle, start through `agentdocker start` (or `agentdocker setup --shell`, which wraps interactive `claude`, `codex`, and `agy` launches), or launch with each tool's live channel: Claude Code with `--dangerously-load-development-channels server:agentdocker` (accepting Claude's consent prompt; see [Claude input](docs/CLAUDE-CHANNEL-INPUT.md)), Codex through `agentdocker codex` / its [input adapter](docs/CODEX-INPUT.md), or Antigravity CLI through `agentdocker agy` on macOS and Linux (plain `agy` can also be armed with `agentdocker standby`). The app and `agentdocker ps` tell you when a recipient cannot be woken. **Reconnect here** (or `agentdocker reconnect <name>`) resumes an eligible ended Claude Code, Codex, or Antigravity CLI session under its own record and queue.
- **Platforms.** The CLI, daemon and desktop app are released for macOS and Linux.

### Report what you find

Open an [issue](https://github.com/brandopakel/AgentDocker/issues) with the output of `agentdocker daemon status` and `agentdocker desktop status`, the agent tool and version (`agentdocker runtimes`), and the step that went wrong.

## Tour of the primitives

Try leases, messages and the journal in a separate scratch project. These
shell loops give you two processes to control from your own terminal.
The commands below are examples to try individually.

```sh
# 1. There is no step 1: the first command that needs the daemon starts it
#    (listening on ~/.agentdocker/agentd.sock, logging to ~/.agentdocker/agentd.log).

# 2. Launch two agents. Any command works; here they are shell loops.
agentdocker run --name writer   --runtime custom -- sh -c 'sleep 300'
agentdocker run --name reviewer --runtime custom -- sh -c 'sleep 300'
agentdocker ps                    # grouped by project, with each agent's branch and head
agentdocker ps --project .        # only agents in this project
agentdocker discover              # agent processes running outside AgentDocker; `adopt <pid>` registers one

# 3. Coordinate on a resource. The second claim is refused, and says by whom.
agentdocker claim --as writer   src/ --note "refactoring the parser"
agentdocker claim --as reviewer src/parser.rs        # -> conflict: held by writer
agentdocker claim --as reviewer src/parser.rs --wait 60   # queue for it, by --priority then arrival
agentdocker leases
agentdocker waiting     # who is queued for what
agentdocker activity    # observed working/idle, unknown, or blocked with its holders

# 4. Talk. Addressed messages remain queued until acknowledged.
agentdocker send --from reviewer --to writer "ping me when src/ is free"
agentdocker inbox --as writer
agentdocker watch --as writer &                       # live delivery from here on
agentdocker send --from reviewer --to topic:repo/reviews --kind notice "PR #<n> approved"
agentdocker send --from reviewer --to project "heads up: I'm touching src/ next"   # everyone in this repo

# 5. Be reachable yourself. You are an agent too.
agentdocker me                                        # you are now the agent `user`
agentdocker watch --me &                              # questions and messages, live
agentdocker ask --from reviewer --to user "merge or rebase?"   # blocks until you answer
agentdocker questions --me                            # what is waiting on you
agentdocker answer <message id> "rebase"              # the asker unblocks

# 6. See what happened.
agentdocker changes               # the ledger: files that changed in this project, and who held each
agentdocker blame src/parser.rs   # the same for one file
agentdocker journal               # what happened and why, one line per release, note, or commit
agentdocker release --as writer --all --summary "rewrote the tokenizer"   # your line in the journal
agentdocker events --replay 20   # the last 20, then live until Ctrl-C (`events` alone streams from now)
agentdocker logs -f writer
agentdocker stop writer

# An agent that should outlive a daemon restart says so, and comes back
# under its own id — with its read set, journal cursor, checkpoints and
# leases, and a note saying what changed while it was down.
agentdocker run --name keeper --restore -- claude

# Keep a service up. `on-failure` counts and backs off; stopping it on
# purpose clears the policy, so it stays stopped.
agentdocker run --name indexer --restart on-failure:3 -- ./index.sh
agentdocker top      # the fleet, live: who is working, blocked, waiting
agentdocker daemon reload   # hands over to a new agentd without stopping agents;
                            # experimental: needs `[experimental] reload = true` in
                            # agentd.toml, or AGENTDOCKER_EXPERIMENTAL_RELOAD=1 in
                            # the daemon's environment, refused otherwise

# And set the rules. `~/.agentdocker/policy.toml` is yours; a project's
# `.agentdocker/policy.toml` may narrow it and never widen it.
#   [[rule]]
#   name = "migrations are mine"
#   deny = ["claim:path:/repo/migrations/**"]
#   [quota]
#   tokens = 500000
#   [inbound]                 # what a browser account's agent says, through the
#   connector = "hold"        # remote connector: accept, hold for you, or refuse
agentdocker claim --as writer quota:tokens --amount 50000 --shared

# Or hand it to tmux, and keep only the coordination. tmux owns the
# terminal, so you reach it with `tmux attach -t reviewer`; AgentDocker
# still knows its project, leases, read set and journal cursor.
agentdocker run --name reviewer --in-pane -- claude
```

Processes started with `agentdocker run` get `AGENTDOCKER_SOCKET`, `AGENTDOCKER_AGENT_ID`, and `AGENTDOCKER_AGENT_NAME` in their environment, so inside an agent the CLI already knows who it is:

Supervised native commands also receive the owning daemon's `AGENTDOCKER_HOME`. These settings override conflicting `-e` values on launch and restore; stale container-token settings are removed and client autostart is disabled inside the child.

```sh
agentdocker claim path:src/lib.rs      # --as defaults to $AGENTDOCKER_AGENT_ID
agentdocker send --to reviewer "done"  # --from too
```

An agent you did not start through the daemon (an interactive Claude Code session, say) joins with `agentdocker register` and leaves with `agentdocker deregister`. Run it *from inside* the agent — a hook, an MCP server, or the agent's own shell — so that `$$` is the agent's process and not the terminal that launched it:

```sh
agentdocker register --name claude-main --runtime claude-code --pid $$
```

From outside, name the process instead: `agentdocker adopt <pid>`, or `agentdocker discover` to see what is running and `agentdocker adopt --all` to bring all of it in. Either way, if the agent is living in a `tmux` pane, a `screen` window, a `zellij` session or a herdr session, that is recorded with it and shown in `ps`, so you can reach it with the tool that already owns its terminal.

## Adapters

### Give any MCP-capable agent the tools directly

`agentdocker mcp` is an MCP server over stdio. Point a host at it and its model gets `list_agents`, `activity`, `contests` (with `enter_contest` and `submit_entry`), `send_message`, `read_inbox`, `wait_for_messages`, `ask_human` (and `answer_question`, `open_questions`), `claim`, `renew`, `release`, `list_leases`, `inspect_agent`, `whoami`, the working-set tools (`observe_paths`, `check_stale`, `read_set`, `read_journal`, `mark_journal_read`, `journal_note`, `overlap`), and the recovery tools (`save_checkpoint`, `resume_checkpoint`, `handoff`, `validate`), plus instructions on when to use them. The server registers the host as an agent when it starts (named `<runtime>-<pid>` unless you pass `--name`) and deregisters when the host closes it; if the host was itself started by `agentdocker run`, the existing identity is reused.

```sh
# Claude Code
claude mcp add agentdocker -- agentdocker mcp --runtime claude-code --name reviewer

# Codex: ~/.codex/config.toml
[mcp_servers.agentdocker]
command = "agentdocker"
args = ["mcp", "--runtime", "codex"]

# Cursor (.cursor/mcp.json) / Gemini CLI (~/.gemini/settings.json) / Antigravity CLI (~/.gemini/config/mcp_config.json) / anything else
{ "mcpServers": { "agentdocker": { "command": "agentdocker", "args": ["mcp", "--runtime", "cursor"] } } }

# OpenCode (~/.config/opencode/opencode.json): its own shape
{ "mcp": { "agentdocker": { "type": "local", "command": ["agentdocker", "mcp", "--runtime", "opencode"], "enabled": true } } }

# Docker Agent (docker agent / cagent): in each agent's YAML; `agentdocker setup docker-agent --agent <file>` writes it with the full path
agents:
  root:
    toolsets:
      - type: mcp
        command: agentdocker
        args: ["mcp", "--runtime", "docker-agent"]
```

`agentdocker setup opencode` writes that entry (a file with comments is left for you to edit) and installs the AgentDocker plugin at `~/.config/opencode/plugins/agentdocker.js`, OpenCode's counterpart of the Claude Code hooks below: an edit, write or patch to a file another agent holds is refused with the holder and its note, reads are recorded, messages and the journal reach the model, the turn's end gives back automatic leases, and a message that arrives while the session is idle wakes it (through OpenCode's own `session.promptAsync`, no consent flag needed). A message leaves the queue only after the turn that carried it completes, so an interrupted turn loses nothing. An edited plugin is never overwritten; restart OpenCode after setup so it loads the plugin.

`agentdocker setup antigravity` writes the Antigravity CLI's entry (`--runtime antigravity`) and, on macOS and Linux, adds one named hook, `agentdocker`, to `~/.gemini/config/hooks.json`: a session of `agy` then registers itself, is told what waits at its start, at each prompt, between tools and when a turn ends, has its edits leased and a held file refused, and reports its model. A session started with `agentdocker agy` or `agentdocker start`, or launched by AgentDocker, wakes while idle through its live terminal channel (with turn-end standby as a fallback); plain `agy` waits for its next prompt unless armed with `agentdocker standby`. The hooks file is shared by every Antigravity surface on the machine; the adapter answers only for the CLI.

MCP exposes voluntary coordination tools. Automatic edit-lease denial requires a hooks or plugin adapter — Claude Code hooks, Codex hooks, Antigravity CLI hooks (macOS and Linux), or the OpenCode plugin — and applies to their covered edit tools; shell/script writes are not guarded by those matchers. Adapters fail open if coordination is unavailable.

### Claude Code: hooks make it automatic

The MCP server gives the model tools it *may* call. Hooks make coordination happen whether or not it thinks to:

```sh
agentdocker hook install claude-code          # writes ./.claude/settings.json (or --user for ~/.claude); nothing when ~/.claude already runs it
agentdocker hook uninstall claude-code        # takes them out again; a file it made is deleted
```

| Claude Code event | what the hook does |
|---|---|
| `SessionStart` | registers the session as agent `claude-<session>`; tells the model who else is running, hands it queued messages and the project journal since it last looked |
| `PreToolUse` on Read/Grep/Glob | records what is about to be read, so a later change to it is noticed |
| `PreToolUse` on Edit/Write/MultiEdit/NotebookEdit, and on every file a Codex `apply_patch` names | refuses the edit if the file changed since it was read; otherwise claims `path:<file>` first, and if another agent holds it, the edit is **denied** with the holder's name and note |
| `UserPromptSubmit`, `PostToolUse` | delivers messages from other agents as context, as they arrive; a prompt also carries new journal entries |
| `Stop` | releases every lease, quoting the model's last message as the journal summary; if messages arrived while it was working, blocks the stop so the model reads them first (`--no-wake` disables) |
| `SessionEnd` | releases and deregisters |
| `Notification`, `PermissionRequest` | marks the session waiting for you; a permission prompt carries one line of what it is for (the tool and, say, the command's program and, for a few tools, one known subcommand, never its arguments, or a file's path; a search shows the tool alone) to Needs you — observed only, never answered |
| `SubagentStart`, `SubagentStop` | keeps the session working while its subagents run; a subagent is never an agent of its own |
| `CwdChanged` | reads the session's branch and commit again from where its shell went |

The hook fails open: if `agentd` isn't running, Claude Code carries on as if the hook weren't there.

### Teams: `Agentfile.toml`

Describe several agents in one file and manage them together, the way a compose file manages containers:

```toml
version = 2
name = "backend"                      # every agent gets label team=backend

[agents.writer]
runtime = "claude-code"
prompt = "Implement the parser in src/parser.rs"
model = "${WRITER_MODEL:-opus}"       # from the environment, with a default
effort = "high"
workdir = "."                         # relative to this file
isolate = true                        # its own worktree and branch

[agents.reviewer]
tty = true                            # a terminal, for an interactive agent
runtime = "codex"
command = ["codex", "Review whatever writer changes and message it"]
env = { RUST_LOG = "info" }
labels = { role = "review" }

[agents.summary]
runtime = "claude-code"
prompt = "Summarise what writer changed for the project"
after = "writer exits 0"              # only once writer has finished successfully
```

```sh
agentdocker agentfile check   # what `up` would start, with every ${VAR} expanded
agentdocker up                # starts writer and reviewer, then summary once writer exits 0
agentdocker up reviewer       # just one
agentdocker down              # stops them
```

An entry with a `command` is launched as written. With `version = 2`, an entry for Claude Code, Codex or Gemini CLI may say `prompt`, `model`, `effort`, `args` and `config` instead, and AgentDocker builds the command and wires itself in where your configuration lacks it. A file without `version` is the format before versions and reads as it always did; `agentdocker agentfile upgrade` rewrites it as version 2, keeping its comments.

`after` takes one condition or a list (`after = ["build exits 0", "lint exits 0"]`). While an entry waits, `up` stays and says so; if what it waits on exits otherwise, is stopped or fails to start, the entry is never started — nor is anything waiting on it — and `up` says why (`summary  not started: writer exited 1`) and exits unsuccessfully. `up summary` alone takes an earlier exit 0 of `writer` as success when it was `writer`'s own — its record says no stop was asked of that run, and it ran as this file gives `writer` now (command, working directory, environment and the rest) — and not when `writer` was stopped, whatever it then exited with. For an agent `up` is watching, only an exit 0 whose event it received counts, so one seen after its event stream has ended (a daemon reload ends it) does not.

### Waiting instead of failing

`agentdocker claim --wait 120 src/parser.rs` blocks until the holder releases (or the lease expires), then takes it — or reports the conflict after two minutes. Waits are served oldest first; `--priority N` (-9 to 9) puts a wait ahead of lower ones, and when waits form a ring the lowest priority's is ended with a deadlock error. The MCP `claim` tool has the same `wait_secs` and `priority`.

## The working set

The daemon observes what every agent read, holds, changed, and which branch it is on, and derives from that what no single agent can.

### Stale context

Before reading files, record what you are about to inspect:

```sh
agentdocker observe --as reader src/lib.rs
# Read src/lib.rs with your normal tool.
agentdocker stale --as reader src/lib.rs
agentdocker reads --as reader
```

`stale` exits unsuccessfully when recorded content changed, including uncommitted edits that leave HEAD unchanged. Observe and reread the reported paths before editing. The Claude Code and Antigravity CLI hooks and the OpenCode plugin do this automatically. Codex's hook leases the files a patch touches but does not record reads or check for stale content, so a Codex session, like an MCP-only client, uses `observe_paths` and `check_stale` explicitly. Read sets persist across daemon restarts and stay specific to the agent's physical checkout.

### The journal

Where the ledger records every file change, the journal records what happened and why, one line per release, note, commit, arrival, or handoff, per project. Every reader has a cursor, so `agentdocker journal --new` shows what you have not looked at yet, a starting Claude Code, Antigravity CLI or OpenCode session is handed what it missed (a Codex session is told the project's memory and brief, not the journal), and a resumed session is not told everything twice.

### Worktrees and overlap

`agentdocker run --isolate --name writer -- codex …` launches an agent in a linked worktree of its own (branch `agent/writer`, in the project's worktrees folder, `.agentdocker/worktrees/`, which is kept out of git), or `agentdocker worktree-create --as writer --branch agent/work` creates an independent checkout by hand in the same folder and prints its path. `agentdocker overlap` lists the paths that more than one checkout has changed — merge conflicts before they happen — and `--as writer` narrows it to one agent's checkout. Commit the source's changes and run `validate`; `integrate --as writer <that path> --validation <id>` previews integration and `--apply` prepares an uncommitted merge to review with Git.

### Sessions: run an interactive agent, and attach to it

`run` gives an agent pipes by default, which is fine for a batch command and useless for an agent that wants a terminal. `--tty` gives it a real one:

```sh
agentdocker run --tty --name writer -- claude          # an interactive agent, supervised
agentdocker attach writer                              # your terminal, connected to its
                                                       # Ctrl-] detaches; the agent keeps running
agentdocker logs -f writer                             # or just watch, without typing
```

The terminal belongs to the daemon, so attaching and detaching are only a client coming and going: the agent does not notice, and its output still lands in the log either way. The window size follows yours, so full-screen agents lay themselves out correctly.

Closing the client window or detaching keeps a managed PTY session running. Independent session owners retain child identity, terminal I/O, logs and exit status across a coordinator crash; a clean daemon shutdown still stops managed agents. `--restore` relaunches a command under the same identity and does not preserve a model conversation.

### Channels: when two agents are on the same thing

A lease keeps two agents out of one file. A channel is what happens when they are in it anyway.

The daemon already knows which checkout changed which path, so the second checkout to touch a path is a collision and it opens a room for the agents involved — no one has to notice or ask:

```sh
agentdocker channels                                  # the rooms in this project, who is in them, how the reviews stand
agentdocker channel open --as writer "settle the parser" --with reviewer   # or open one deliberately
agentdocker send --from writer --to channel:<id> "I'm taking src/parser.rs"  # a group message: members only

# Or set them against each other deliberately. The measure is fixed before
# anyone starts, only passing validations of your own are ranked, and a
# margin inside the noise floor is a tie for the channel to settle.
agentdocker contest open --as lead "make the parser faster" --noise 0.05 --entrant writer --entrant reviewer
agentdocker contest submit --as writer <contest> <validation>   # from `agentdocker validate`
agentdocker contest show <contest>
agentdocker review-request --as writer <id> --note "the lexer is untouched"
agentdocker review --as reviewer <id> --changes "handle the empty input"   # blocks until you say otherwise
agentdocker review --as reviewer <id> --approve "good now"
agentdocker channel close --as writer <id> --resolution "writer's version landed"
```

A channel is a message destination with a membership rather than a subscription: an agent put in one hears it without asking, and offline members get it in their inbox. **Review is the tie-break.** When two agents have both done the work, what settles it is what the others say about it, not who finished first: a request for changes blocks until that same reviewer clears it, approvals count toward landing, and only a reviewer's latest word counts. Verdicts record the HEAD they were given, so you can read a verdict against the code it saw. A channel closes when the work is final or when its last member leaves, and closed channels are pruned.

### Resume with verified context

```sh
agentdocker validate --as worker -- cargo test --workspace
agentdocker checkpoint --as worker parser-step --task "Fix the parser" \
  --assumption "Inputs use UTF-8" --next "Review boundary cases" --release-leases
agentdocker checkpoints
agentdocker resume --as replacement <checkpoint-id>
agentdocker resume --as replacement <checkpoint-id> --acknowledge
```

Review the returned assumptions, stale paths, and matching validation evidence before accepting. Changed content blocks acceptance; re-establish the affected context and save a new checkpoint. Acceptance persists across restart and binds the handoff to one replacement session. Validation records identify the code before and after execution and retain the command's log; changed code, failed checks, timeouts, and surviving subprocesses do not count as passing evidence.

### Hand work to another agent

```sh
agentdocker handoff reviewer --as worker --task "Finish the parser" --note "tests are in src/parser.rs" --transfer-leases
agentdocker handoffs --as reviewer
agentdocker resume --as reviewer <handoff-id> --acknowledge
agentdocker export --as worker > bundle.json      # carry it to another host by hand
agentdocker import --as replacement < bundle.json
```

A handoff is a checkpoint addressed to someone, with everything the daemon already knows about the sender bundled around it: the leases it holds, what it read and at which versions, the changes it made, its uncommitted diff when it worked in a worktree, the messages it never read, and its journal entries. The recipient is told by message and accepts with `resume --acknowledge`; that is when ownership moves — leases transfer if the sender asked, the read set is seeded so staleness carries over, and the recipient continues reading the project journal where the sender stopped. An exported bundle imported on another host is accepted the same way, once the content matches; leases never cross hosts.

## Sandboxes (optional)

An agent can optionally run in an image with no networking or host mounts by default. `--mount-checkout` adds its checkout and a scoped, authenticated coordination endpoint. Docker Desktop uses a private engine-volume relay; Podman VMs use the selected machine transport. `agentdocker grant-access --as writer --container-root /workspace --token-file /private/path/token` issues the credential; containers receive only the separate `container.sock`, the token file, and their mapped checkout, and set `AGENTDOCKER_SOCKET`, `AGENTDOCKER_TOKEN_FILE`, and `AGENTDOCKER_AGENT_ID` inside. The host control socket is never mounted. Docker and Podman are supported as engines for this, including image builds with recorded provenance and container supervision across daemon restarts; none of it is required to use AgentDocker. See [`docs/CONTAINER-ENGINES.md`](docs/CONTAINER-ENGINES.md).

## What it solves

**Race conditions.** A lease is an exclusive or shared claim on a *resource key* such as `path:/repo/src`, `branch:feature/x`, or `task:ISSUE-42`. Path keys are hierarchical, so a lease on a directory covers every file beneath it, and file protection uses canonical physical paths, so aliases and agents from different projects cannot obtain separate exclusive claims on one checkout. Separate worktrees can edit independently; logical project-relative paths support cross-worktree overlap analysis. Every lease has a TTL, so a crashed agent can never wedge the system, and the daemon releases held leases when exit is observed. A stop request reports `stopping` and retains protection until then. A refused claim tells the requester exactly who holds what and the note they left.

**Lost context.** The registry makes participating agents visible; leases carry notes about their work. The daemon records best-effort file-change attribution through unexpired exclusive physical leases, otherwise marks a change external. Durable read sets let supported hooks and explicit MCP calls detect changed content, including uncommitted edits, and require rereading before an edit. The journal hands a newcomer what happened while it was away. Generic adopted processes are not automatically observed.

**No common channel.** Messaging is direct (`--to writer`), project-wide (`--to project` reaches everyone working in the same repository), channel (`--to channel:<id>`, the room the daemon opens when two agents turn out to be on the same work), topic-based (`--to topic:repo/reviews`, subscribed with MQTT-style patterns like `repo/#`), or broadcast (`--to all`). Addressed messages remain in each recipient's inbox until acknowledged, including messages shown by `watch`. MCP reads retain messages by default; the agent calls `acknowledge_messages` with IDs it received. CLI users can run `inbox --as <agent> --ack <id>...`. In the desktop Messages workspace, opening a conversation marks the displayed rows read for the person; it never takes an agent's queued input. Archived history, threads and separate drafts remain available after reading. When the daemon does not report conversations, the app shows Inbox instead of Messages, where **Clear** clears one received message and **Clear shown** clears every one on screen. A full inbox rejects the whole send without discarding earlier messages. Polling and streaming consumers can recover unacknowledged messages after reconnecting; a topic keeps its messages (a thousand per topic for a week unless configured) for subscribers that join later, and an agent resumes after the last one it acknowledged. Payloads are JSON with a free-form `kind` (`chat`, `task`, `handoff`, `question`, `answer`, `notice`), so agents on different models can agree on a vocabulary without the daemon caring.

## Architecture

```
┌────────────────────────────── host ──────────────────────────────┐
│                                                                  │
│   claude-code ─┐                                 ┌─ agentdocker  │
│   codex ───────┤   NDJSON over Unix socket       │   (CLI)       │
│   antigravity ─┼──────────────►  agentd  ◄───────┤               │
│   custom ──────┘                   │             ├─ MCP adapter  │
│                                    │             └─ hooks        │
│               ┌────────────────────┼─────────────────────┐       │
│               │  registry   supervisor   bus   leases    │       │
│               │  inboxes    events       logs  watcher   │       │
│               │  ledger     journal      store           │       │
│               └──────────────────────────────────────────┘       │
└──────────────────────────────────────────────────────────────────┘
```

Five crates:

- `crates/core` — `agentdocker-core`: the data model, the wire protocol, and the pure coordination logic (`LeaseTable`, `Registry`, topic matching, the journal, handoff bundles, the runtime table). Coordination operations are pure and take `now`; host environment defaults live in `agentdocker_host::dirs`.
- `crates/host` — host filesystem, process, Git, runtime-inventory and container-engine inspection shared by the executables.
- `crates/agentd` — the daemon: Unix-socket server, process supervisor with log capture, broadcast bus, inbox queues, lease reaper, project watcher, agent discovery, event stream, SQLite write-through store so state survives restarts.
- `crates/cli` — `agentdocker`: a thin client over the same protocol, plus the adapters: `agentdocker mcp` (stdio MCP server) and `agentdocker hook` (Claude Code, Codex, Antigravity CLI, OpenCode, and git pre-commit hooks).
- `crates/ui` — `agentdocker-ui`: the native Iced desktop over the same socket. Projects combine discovered sessions with pinned folders and restore the last selection. Messages keeps archived conversations, questions, threads and separate drafts (Inbox when the daemon does not report conversations). Tools reviews integration setup; Settings holds appearance and installation. Each project includes sessions, channels, activity, coordination, a working VT terminal, and bundled CLI commands. `agentdocker ui` opens it.

[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) covers the protocol, lease semantics, delivery guarantees, and the engineering design.

## Development

Use `make install` to build and install the desktop locally. The
[local build guide](docs/LOCAL-BUILD.md) covers installation previews, old
hand-copied launchers, rollback and switching after active sessions finish.

```sh
bash scripts/verify.sh quick     # before every push to a pull request, including the first
bash scripts/verify.sh check     # full workspace checks, also run by CI on each push
bash scripts/verify.sh package   # for a packaging or release change: crate packaging and the release build (CI runs it on every PR)
cargo test --workspace           # the plain test run, apart from the gates
```

Set `RUST_LOG=debug` for verbose daemon logging and `AGENTDOCKER_HOME` to point the daemon and CLI at an alternate directory (handy for running several isolated daemons; a home whose path is too long for a Unix socket name gets its sockets in a short private directory automatically — `agentdocker daemon status` shows where). Clients start `agentd` on demand; `AGENTDOCKER_NO_AUTOSTART=1` makes them fail instead, and `agentd` run by hand in the foreground still works. Before merging, the project checks the reviewer’s verdict on the current commit, open review threads, required CI jobs and the health of the target branch. CI runs again on main after the merge. See the [testing and benchmarking standard](docs/TESTING-AND-BENCHMARKS.md).

## License

MIT — see [LICENSE](LICENSE).
