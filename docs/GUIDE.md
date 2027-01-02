# Using AgentDocker

Everything the product does, in the order you meet it: install it, wire in
the agents you already run, watch them from the app, and reach for the CLI
when you want more than the app shows.

If you want the reasoning instead of the instructions, read
[ARCHITECTURE.md](ARCHITECTURE.md). This page is the manual.

- [Install and first run](#install-and-first-run)
- [The desktop app](#the-desktop-app)
- [The console](#the-console)
- [Command reference](#command-reference)
- [MCP tools](#mcp-tools)
- [Hooks](#hooks)
- [Tutorials](#tutorials)
- [Behaviour by area](#behaviour-by-area)

---

## Install and first run

Start an **Implementer** and a **Reviewer** with `agentdocker start`, pull a card,
review the commit and check it with `agentdocker gate`.
The [quick start](../README.md#quick-start) walks through one local change
with tools from different vendors.

```sh
curl -fsSL https://raw.githubusercontent.com/brandopakel/AgentDocker/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
agentdocker start --help
agentdocker runtimes    # Claude Code, Codex and Antigravity CLI are the supported tools
```

The installer selects the latest stable release for macOS or Linux.

### Your first review

For cross-vendor review, sign in to two supported tools from different vendors.
With one tool, use two separate sessions for the same steps and both
agents will be from the same vendor.
Open three terminal tabs at the root of a Git repository with at least
one commit. Check that
`agentdocker` is on each tab’s `PATH`, the branch and folder below are new
and `greeting.txt` does not exist. In the first tab create a worktree and a
Ready card. Keep the printed card key.

```sh
git worktree add -b first-review ../first-review HEAD
agentdocker task create "Add a greeting" --column ready \
  --acceptance "greeting.txt contains just the line Hello."
```

In the second tab, change to `../first-review` and run `agentdocker start`.
Choose **Implementer** and a tool. Review any setup it offers. Ask the
writer to run `agentdocker task pull KEY` with the printed key, claim the
file, make and stage the change and run `agentdocker commit -m "Add a greeting"`.
Have it release only the file lease, run `agentdocker task move KEY review`
and give you the full commit ID.

In the third tab, stay on the original branch. Run `agentdocker start`,
choose **Reviewer** and pick the second tool if available. Have the reviewer
run `agentdocker task show KEY` and inspect `git show COMMIT`. Have it run
`agentdocker verdict first-review --head COMMIT --pass` after a clean
review, or use `--changes` with its findings. Replace `COMMIT` with the
full ID it reviewed.

Back in the first tab, check the board and the current local tip.
If you installed the desktop app, `agentdocker ui` opens it with the same
cards on the project’s **Board**.

```sh
agentdocker ps --project .
agentdocker task list
agentdocker gate first-review --head "$(git rev-parse first-review)"
```

A pass reads `gate=approved`. Another commit makes it stale. See
[how the gate works](#board-plans-and-files) for pull requests and CI.

### Installation details

On a Mac the installer sets up the desktop app — with the `agentdocker` command and
the daemon inside it — through the app's own installer, so `agentdocker desktop
update` and rollback work from the first install; on Linux, or with
`AGENTDOCKER_INSTALL=cli`, it puts the two commands under `~/.local/bin`. A
release that has no desktop archive falls back to the commands and says so.
Installed this way, AgentDocker opens on a Mac without a security prompt.

With Homebrew, use `brew install brandopakel/tap/agentdocker` for the commands
on macOS or Linux; the Mac app comes with the installer above.

**macOS:** a copy of the app downloaded in a browser is marked by macOS as
downloaded and will not open until you allow it once in **System Settings →
Privacy & Security → Open Anyway**, following
[Apple's instructions](https://support.apple.com/102445). Company policy may
prevent that exception. The installer and Homebrew are not affected.

The release workflow attaches a build provenance attestation to every archive it
publishes.
`gh attestation verify <archive> --repo brandopakel/AgentDocker --signer-workflow brandopakel/AgentDocker/.github/workflows/release.yml`
confirms that an archive was built from this repository by that workflow; an
older archive without one fails the check. The SHA-256 file beside an archive is
published from the same place as the archive, so it catches a damaged download,
not a replaced one.

For source installs, the CLI and daemon declare Rust 1.89 as their minimum
and the desktop app declares Rust 1.95. The checkout pins its build toolchain
in `rust-toolchain.toml`. To install the commands from a release, replace
`<release-tag>` with its Git tag. Use `--rev <reviewed-commit>` in place of
`--tag <release-tag>` to select a specific commit. The `--locked` flag keeps
dependency versions fixed.

```sh
cargo install --git https://github.com/brandopakel/AgentDocker --tag <release-tag> agentdocker --locked
```

To install from a local checkout, run the following at its root.

```sh
cargo install --path crates/cli --locked   # agentdocker, which is also the daemon
cargo install --path crates/ui  --locked   # the desktop app
```

`agentdocker` and `agentd` are one executable: invoked as `agentd` it is the
daemon, and packages ship `agentd` as a link to `agentdocker`. A `cargo install`
makes only `agentdocker`; the daemon still starts on demand, as
`agentdocker daemon run`. `agentdocker daemon install` names `agentd` in the
service it writes, so add the link first:
`ln -s agentdocker "$(dirname "$(command -v agentdocker)")/agentd"`.

The Linux desktop archive needs a graphical session and its native display
libraries (X11/XCB, keyboard, rendering and fonts); the archive does not install
distribution packages. Before launching an extracted archive, run `ldd` on its
`agentdocker-ui` executable and resolve any `not found` dependencies for your
distribution. The CLI-only installer does not install the desktop or those
libraries.

Stable releases and prereleases provide packages for macOS and Linux.
For a local build of the
[Windows port](WINDOWS-PORT.md), the following commands apply to an extracted
package. From PowerShell in its `AgentDocker` folder:

```powershell
.\agentdocker.exe desktop install --from . --local-preview
```

The installed app and CLI are under
`$env:LOCALAPPDATA\AgentDocker\desktop\bin`; open `agentdocker-ui.exe` there.
In that directory, use `.\agentdocker.exe desktop update --check` to check for a
preview, `desktop update --local-preview` to verify and preview it, and add
`--apply` to activate. `desktop rollback --local-preview` restores the retained
previous version. Updates apply on the next launch; running sessions keep their
current binaries. Windows uses its own preview channel, separate from the stable
and Mac/Linux feeds. It is unsigned and requires explicit preview consent.

On macOS and Linux, `desktop update`, `install` and `rollback` each print one
JSON report, and the report says what happened as a word beside its other keys.
`update.outcome` is `not_published`, `up_to_date`, `available`, `needs_consent`
(the newer release is a preview build: pass `--local-preview`), `previewed` or
`applied`. After an install, `daemon.outcome` says what became of the running
daemon: `no_daemon`, `unchanged` (the release was already active, so the daemon was asked nothing;
it may still be an earlier release's, and `daemon.serving` says which), `reloaded`,
`reloaded_silent` (it accepted the reload and nothing answers since: check
`agentdocker daemon status`), `refused` (it keeps serving the earlier release
until it is restarted) or `unknown`. `--check` only looks and `--apply`
installs: the two together are refused.

`desktop status` says what is installed without starting the daemon: the active
and the previous release, and under `condition` what the installation's files
say of it. `installation` is `absent`, `active`, `deactivated` (releases are
kept and none is active, as after an uninstall) or `interrupted` (launchers or
commands are in place and no release is active: an install stopped before it
was activated, or an uninstall, which deactivates first, stopped before it had
removed them; the `agentdocker` in `.local/bin` runs nothing then, so the
commands `way_out` names are typed with the program that read the status, a
package's or a kept release's). For an active one, `launcher` says whether the application
people open is the active release's (`published`), another release's (`stale`,
with `launcher_release`), an earlier release's kept because the active one
supplies none (`kept`), an older form that follows the active release by itself
(`earlier`), `missing`, or not this installation's (`foreign`); `links` says
whether the commands in `.local/bin` are all there (`complete`, `partial` with
`missing_links`, or `none`). `foreign` lists what is in the installer's places
and is not its own, which it never replaces or removes, and `way_out` says what
to do about each thing that is wrong. Each command it names is written for the
installation that was read: for any but your home's it carries that `--prefix`,
quoted for a shell, since a command without one acts on the home's. The advice
follows the release that is active: one that supplies its own application has
it published again by installing the same package again; an older one that
supplies none, and runs under the application a later release left, is told to
install a current package, since installing its own again is refused while no
application can run it. The same words end the refusal of an
install, a rollback, an uninstall or a prune that finds such a thing in its way.
It only reads: it cannot tell an uninstall from a first install that stopped
before it made anything outside its own folder, since nothing on disk records
either, and it does not say whether another command is running now.

`desktop prune --preview` reports removable old builds; omit `--preview` to remove
them. A prune also sweeps what earlier commands left in the installation's
folder: what a prune that stopped left in `retired`, the activation records in
`generations` that nothing points at, and an update's download once its version
is installed or passed over (a download newer than the active release is still
to be applied, and stays). The preview lists these under `sweep`, and under
`unswept` whatever is in those folders and is not recognisably the installer's,
which is never removed: a download's folder that holds any file but the ones an
update writes is kept whole, and so is anything put into one of these folders
while it is being removed. An install, an update and a rollback make the same
sweep when they finish and report its count as `retention.swept`; the record
the pointer just left stays until the next one. `desktop uninstall --preview` reports launcher and command-link removal; omit `--preview` to
apply. Both classify each entry on its own: owned links (including dangling links
to binaries dropped by a newer build, scanned up to a bounded limit) and owned
launchers go, while unrecognized or edited files stay and are listed in `retained`
with the reason rather than refusing the whole uninstall. An
uninstall deactivates first and removes the commands and the launcher after.
One that fails part-way says where it stopped and prints the command that
finishes it; one that is stopped any other way leaves the same thing, nothing
active and some of its pieces, which `desktop status` reports as `interrupted`
and running the uninstall again removes.
Uninstall leaves the tools' configuration and repositories alone, and is refused
while any tool is still wired or any known repository holds AgentDocker footprints:
run `agentdocker setup --remove` and `agentdocker repo clean` first, or Claude Code,
Codex, the rest and repository hooks would keep entries pointing at the removed
binary with nothing left to take them out. `--keep-setup` leaves tool wiring and
`--keep-repos` leaves repository footprints. Loaded
launchers move into a private retirement directory until they close; a later
activation, prune or uninstall removes their verified files. Retirement is capped
at eight directories and 256 MiB. Plain uninstall
refuses while a service references the installation, even if stopped: run
`daemon uninstall` or `connector uninstall` for that service first.

On macOS and Linux, `desktop uninstall --purge` removes everything AgentDocker
installed on the machine when asked: owned daemon and connector user services
(clearing any recorded Tailscale Funnel still pointing at its target), the desktop
store (`versions/`, `generations/`, `downloads/`, `retired/`, `pins/`,
`launcher.json` and locks), all owned command links and launchers, temporary files
(`$TMPDIR/agentdocker-files`, config lock files, and distinct socket or workspace
directories), and the verified state home (`$AGENTDOCKER_HOME`, removing AgentDocker's
own files and folders — `state.db` and its SQLite sidecars, daemon socket and lock,
logs, config, connector state, setup receipts, repository ledgers, hook stamps, and
runtime session, channel and draft folders; see [ARCHITECTURE.md](ARCHITECTURE.md)
for the exact inventory — only after verifying `state.db`, `.agentdocker-home` or
verified receipts, ledgers or connector records; an unverified custom home, any
foreign files, and legacy git checkouts under `<home>/worktrees/` or sibling
`<home>.worktrees` stay and are named with `git worktree remove` /
`agentdocker repo clean` hints). Purge is always previewed first:

```sh
agentdocker desktop uninstall --purge --preview
agentdocker desktop uninstall --purge --expect-plan <plan-id>
```

The preview reads `state.db` read-only to show how many cards, memories and plans
would be removed alongside a backup command, lists any live AgentDocker processes
that must stop first, lists everything to remove and everything retained with the
reason (including external items AgentDocker cannot remove: OS notification or
Automation permissions, provider transcripts and approvals, and Homebrew packages),
and prints a plan id that `--expect-plan` binds to the full removal list. Purge
refuses while any non-service AgentDocker process is running or the daemon lock is
held; after stopping owned user services it takes the daemon lock (acquiring an
existing lock file without creating one when the home is unverified, and reporting
in the result whether the lock was held) and re-checks for live processes before
changing the installation or state home. On startup, the desktop app also sweeps
its own temporary viewer copies under `$TMPDIR/agentdocker-files` whose newest
modification time inside each copy folder is older than 24 hours; `--purge` sweeps
all of them.
Use `desktop --prefix <directory>` for
an isolated installation. Start menu shortcuts and PATH changes are not installed.
Windows pruning keeps the exact versions referenced by recognized services,
including their working directories and explicitly selected files. An unknown
wrapper, program, option or ambiguous path keeps all builds. Preview shows which
versions remain protected; a stopped registration still prevents uninstall.

You do not start the daemon. The first client that needs it starts it, on
`~/.agentdocker/agentd.sock`. To have it survive a reboot:

```sh
agentdocker daemon install    # launchd, systemd user unit, or Windows login task
agentdocker daemon status     # what is running, and where
```

Linux service definitions preserve spaces, dollar signs and percent characters in selected paths.
On macOS and Linux, `daemon install`, `daemon uninstall`, `connector install` and
`connector uninstall` verify that any existing launchd plist or systemd user unit
matches an exact definition template emitted by AgentDocker (including earlier
releases' formats with their recorded paths and arguments) before replacing or
removing it; symlinks and hand-edited or foreign files are refused and left
untouched.

On macOS, installation registers the launchd definition and explicitly requests
an immediate start, just as `daemon start` does. A GUI domain in on-demand-only
mode can leave automatic starts or crash recovery pending; explicit startup
does not establish recovery after a crash, login or reboot in that mode.

On macOS, daemon and connector service operations wait up to five seconds for
launchd to confirm removal before replacing a job or removing its definition.
A timeout or an unrecognized manager error stops the operation.

On Linux, `daemon uninstall` stops and disables the user service before
removing its definition, then reloads systemd. If stopping or disabling an
installed service fails, its definition remains available for diagnosis and
retry. If the definition was already missing, those failures are tolerated.
The browser connector follows the same order with `connector uninstall`, and on
both macOS and Linux also checks `connector/funnel.json` after stopping the
service, clearing a recorded Tailscale Funnel only when it still points at that
connector's target (sparing a live process or a Funnel pointed elsewhere) and
removing a stale `serve.json`.

On Windows, installation creates a Task Scheduler task for the current user
and starts it immediately. It runs with limited privileges at login without
storing a password; an interactive sign-in is required. `daemon start`, `stop`,
`restart` and `uninstall` operate on that task. A supervisor retries a failed
daemon up to three times with two seconds between attempts; a clean shutdown
stays stopped. Ten minutes of continuous operation resets that retry budget.
Installed builds register stable CLI and daemon launchers, so activation and rollback
preserve service paths. Portable builds register their extracted paths; after moving
that folder, run `daemon install` from the new build and keep the old folder until
that succeeds. An ownership record in the daemon
home prevents replacing or removing a task whose action or user was changed
outside AgentDocker. `daemon install --dry-run` previews the task without
registering it.
`daemon status` prints the daemon's `authority`: `serving`; `offering` while a
handover it offered is open; `candidate` when it started while another daemon's
handover offer was open; `transferred` once it has handed coordination off. While
offering or a candidate, its writes answer `transferring` until that offer is
settled. A transferred daemon's offer is already settled, and it stays fenced:
its writes keep answering `transferring`. A daemon whose storage failed refuses every request until it restarts;
`daemon status` then says it answers, with its pid and version, and prints the
failure as its authority, where it would otherwise print `not running`.

On macOS and Linux, `daemon status` looks at the daemon without starting or
creating anything, and says what it saw: serving; answering but not ready;
connected but not answering; nothing listening while the daemon recorded in
its lock file is alive (it may be starting or stopping); not running; or that
the socket cannot be reached. The service line reads the service's
definition and its manager separately, and says `state unknown` when the
manager cannot be asked. When a daemon serves and the service manager names
a different process, or none, a `note` line says the serving daemon is not
the service's; with either process unknown it says nothing. `daemon status
--json` prints all of it as one object (`service`, `daemon` with its
`reading`, `the_service`: true, false or null, and `log`).

For an on-demand or portable home without an ownership record, `daemon status`
reports no owned service and checks the daemon directly. It does not start
PowerShell to enumerate unrelated scheduled tasks.
Task Scheduler operations allow up to 60 seconds per PowerShell invocation,
including interpreter and module startup. A timeout stops that invocation and
reports failure; it does not automatically retry a possibly completed change.
Daemon readiness and stop deadlines remain separate.

Then start agents from your terminal with arrow keys (macOS and Linux):

```sh
cd <your-project>
agentdocker start           # pick role -> tool -> inline setup if needed -> launch with idle wake
```

Optionally wire your shell so typing `claude`, `codex`, or `agy` in a project
terminal opens the same guided menu (with `Esc` starting the plain tool and
non-session commands like `claude -p`, `claude doctor`, `codex exec`, and
`agy acp` passing straight through):

```sh
agentdocker setup --shell          # preview only, leaves the startup file unchanged
agentdocker setup --apply PLAN_ID  # use the ID printed above
```

Open a new terminal and run `agentdocker runtimes`. It says whether this
shell loaded the wrappers. To take them back, run `agentdocker setup --undo
PLAN_ID` with the same ID.

Or bring in agents already running on the machine:

```sh
agentdocker runtimes        # what is installed, and whether we are wired into it
                            # (HOOKS `outdated (CwdChanged)` names the events setup would add)
agentdocker setup           # register the MCP server and install hooks
agentdocker discover        # agent processes nobody registered
agentdocker adopt --all     # register all of them
agentdocker me              # register yourself, so agents can ask you things
agentdocker ui              # open the app
```

`setup` is the step that matters most, and the one that is easy to skip.
An agent that has not been wired up is still *seen* — it appears in `discover`
and in the app — but it cannot tell the daemon what it is holding or
reading, so it reports nothing it is doing. See
[Why an agent reads "idle"](#why-an-agent-reads-idle).

An agent that works **inside the browser** — Claude's or ChatGPT's extension
in its side panel, whichever vendor's — is a different case. `runtimes` finds
the extension in each Chrome, Brave, Edge, Arc, Chromium or Vivaldi profile
(`Claude in Chrome <version>`) and says under the table that its sessions run in
the browser and on the vendor's side: nothing on this machine speaks for them,
so AgentDocker cannot list, message or lease for them, and no setup changes
that. What *is* on this machine is at most a bridge the browser launches for a
command-line tool (`claude --chrome-native-host`, for a terminal Claude Code
that drives the browser). That bridge is the tool's helper, not a session:
`discover` never lists it and `adopt <pid>` refuses it by name, because
registered it would sit in a project called `chrome` looking like your browser
agent, connected — and it is neither.

When the browser agent has something a terminal agent should know, the way in
is the one the vendors give hosted agents: a remote MCP connector.
`agentdocker connector serve --tunnel tailscale` serves one on loopback — one
per machine, for every project on it — exposes it through Tailscale Funnel on
this machine's own stable `*.ts.net` name (`--tunnel cloudflared` for a quick
tunnel instead), prints the URL to add as a custom connector in Claude or
ChatGPT and a pairing code for the consent page, and each consent becomes an
agent in the project chosen on that page (any folder on this machine) with the
messaging tools and nothing that touches a checkout. The connector belongs to
your account, so any client of it — the side panel, the web or desktop app, a
terminal reaching your account's connectors — comes in as that agent, and
nothing tells them apart: it is named `claude-connector-xxxx` or
`chatgpt-connector-xxxx`, never called a browser, and `connector grants` shows
what each client said it was. A call from a Codex session is refused with the
way to AgentDocker's own MCP server, which Codex uses as itself. It stays
registered until revoked but counts as connected only while it is heard from:
an hour after its last tool call, `ps` and the desktop show it `not connected`
until it calls one again. `connector
install` runs the same as a login service; `connector status` and the
desktop's Tools screen show its address and pairing code, which works for one
consent and is then replaced. On macOS and Linux,
open a browser tool's **Details** and choose **Enable with Tailscale** or
**Enable with Cloudflare** to install and start the connection at login. The
first needs Funnel enabled; the second gives a new address after each restart.
Setup preserves different existing service settings. Each browser account must
still consent to its project connection. Desktop setup admits the vendors' own
addresses through `--allow-from anthropic` and the automatically refreshed
`--allow-from openai` feed. [The remote connector](REMOTE-CONNECTOR.md) has the whole contract.

Everything respects `AGENTDOCKER_HOME`, so a throwaway daemon for
experiments costs nothing:

```sh
AGENTDOCKER_HOME=/tmp/ad-scratch agentdocker ps
```

---

## The desktop app

`agentdocker ui` opens the native Iced window. Its four destinations are
**Projects**, **Inbox**, **Tools**, and **Settings**. The app uses the local
daemon directly. See [the desktop guide](DESKTOP-UX.md) for every interaction.

### Projects and sessions

Choose a project in the sidebar or use **Add project…** to pin an existing folder.
The app remembers the selected project and keeps quiet projects available.

- **Current** shows live sessions. **History** keeps completed runs, including
  older runs with the same name. No records are deleted by these filters.
- **Needs input** shows unanswered questions from this project. Select a session
  and use **Answer** to open its question.
- Select a session for **Open terminal**, **Stop session…**, or **Details**.
  Stopping requires **Confirm stop** within five seconds. External agents stay
  in the terminal or application where they started.
- **Launch agent…** starts an installed CLI in the selected project. **Connect**
  adopts a process under **Running here, not connected** for coordination; it does not
  install provider integrations.
- **Activity** shows the recent project journal, newest first. **More** also
  holds **Files in use**, **Command line**, and project pin/forget actions.
  Channels and `#all` are not in the app; `agentdocker channels` and
  `agentdocker history <conversation>` read them.
- **Pause…** on the project header asks for a reason and tells every agent in
  the project to hold; the daemon refuses their new leases until **Resume**.
  What an agent already holds, it keeps; only you can pause or resume.
- **Board** shows each card on a line. Its train marks the station it
  reached. An amber signal says *Waiting* and a red one says *Blocked*.
  Open a Done or Cancelled group at the bottom to see its cards.
  Add a card at a lane heading, drag a card to move it or click to open
  its fields, comments and history under the row. Agents pull the next ready
  card. A lane heading shows its count and turns red past its limit.
  The toolbar searches,
  shows only high-priority cards, those waiting on something, those waiting
  for you, those nobody holds, those an agent holds, yours and your agents'
  (cards you hold and those held by agents you launched from the app, your
  own terminal or a card, or by Claude Code and Codex sessions you started
  yourself in a terminal app or IDE) or those with some tags,
  switches between the map and a table of every card (`v`), between roomy and
  compact cards (`d`), switches boards, and edits a board's lanes, tags and
  rules. `n` adds a card to the first lane, `/` searches, Esc closes what is
  open. An open card keeps its plan, files and links (open, copy, add,
  remove) and starts an agent on itself.
- **To-do**, in the sidebar, is every project's open cards that are yours,
  your agents' or nobody's that you filed; the circle ticks one done, the
  row opens it on its board.
- **More → Plans** is the project's plans (specs in Markdown that cards
  carry out) and its files: write and save a plan, set where it stands, open
  the cards that carry it out; add a file, open one with its app.

On narrow windows the selected session replaces the list, with **Back to sessions**
to return. Wide windows show actions beside the list. The human `user` identity
remains available for coordination and inbox delivery but is omitted from the
session list.

If a live session says **Receiver version removed**, reopen the session with the current installation. Its receiver can keep working while it runs, but AgentDocker can no longer restart it from the removed version.

### Why an agent reads "idle"

Without fresh provider observations or recent coordination, activity is unknown.
Recent coordination can establish working; an explicit provider stop produces
provisional idle that expires or is superseded by newer activity. An agent
with no hooks of its own in a herdr pane takes herdr's word instead, for as
long as herdr keeps saying it; a Codex whose conversation runs in Codex's
shared app-server takes that server's word the same way, ahead of herdr's.
Process presence, provider configuration and
observed activity are separate facts.
See [messaging](ARCHITECTURE.md#messaging).

A Claude Code session you start in a terminal sees messages only at its next
prompt, unless it was started with the channel flag
(`--dangerously-load-development-channels server:agentdocker`); during the
channels research preview no setting replaces the flag. `agentdocker setup
--shell` previews the terminal wrappers. `agentdocker setup --apply PLAN_ID`
installs them. The `claude` function passes the flag on each launch through
AgentDocker. The Claude Code card in Tools offers **Wake terminal sessions**.
The app's own launches already carry the flag.

### Inbox and tools

**Inbox** holds questions and direct messages. Answer drafts survive navigation
and failed sends. Successful delivery does not prove the agent consumed an answer.

**Tools** starts with installed tools. **Details** reveals executable paths,
versions and MCP/hooks configuration. **Other supported tools** expands the rest
of the inventory. **Review setup**, **Apply reviewed changes**, and **Undo this
setup** use saved plans. Ordinary `agentdocker setup <runtime>` also saves an
undo receipt and prints its ID; `setup --show ID` reviews it and `setup --undo ID`
reverses only unchanged configuration. `setup --remove [runtime…]` takes
AgentDocker's wiring out of every tool (or the ones named) without a receipt:
MCP entries and hooks that run AgentDocker, its skills and OpenCode 2 plug-in while
still as installed, and the shell block; everything else in those files stays,
and it saves a receipt `setup --undo` puts back. `--remove --preview` saves the
plan to review and `--apply` first. A removal also reaches every file a setup
receipt names (a project's hooks file, a repository's `pre-commit` hook, an
agent file), puts each file back in the bytes it had when it says what it said
then, deletes a file setup made and the folders made for it, and leaves no
backup beside any of them. `setup --leftovers` lists anything of AgentDocker's
still in the tools' files and exits 1 when there is any;
[Taking everything back](GUIDED-SETUP.md#taking-everything-back) is the
contract. **Check connections** provides bounded diagnostics;
actual provider delivery requires a real round trip.

### Usage

**Projects → Usage** and `agentdocker usage` report the tokens providers reported.
Choose the last day, week or month and group reported tokens by agent, model,
provider, project or hour; the CLI and the MCP tool also group by **card**
(`--by card`: the board card, as a `task:<id>` lease, the agent held when each
response was made) and by **role** (`--by role`: the agent's roles then, as
one label such as `reviewer`). A response is charged to what was held when it was
made, even when its record arrives after the card was released, the lease lapsed
or the roles changed. `~` marks a partial count; `—` means the source did
not report that counter. The CACHED column is each row's share of input tokens
read from the prompt cache. The COST column is the provider-reported estimated
cost, summed only over the responses that carried one: Claude Code's telemetry
events do (below), and Claude Code calls its figure an estimate; transcripts do
not, so a row fed from transcripts alone shows `—`, and one fed from both shows
its sum marked `~`. These are token totals and the provider's estimates, not a
bill. With a price table of your own in `agentd.toml` (below), an **EST. COST**
column (**Est. cost** in the app) appears after COST, only when a price matched
some row: your prices applied to the tokens reported, `~` where some of the
row's usage had no price or some samples did not say, `—` on a row no price
matched. It is your estimate, kept apart from what the provider reported and
never added to it; the line under the table, and the app's tooltip, say so.
The report shows
the available time range, gaps and where collection stands, as its
`Collection:` line: `off`, `starting` (switched on, no pass begun yet),
`discovering` (a pass is walking its folders for the files to read),
`discovery incomplete` (the walk stopped early, at a bound or a folder it
could not read, so some files may not be counted; the next pass walks again),
`reading` (with how many files are left) or `caught up` (with how long ago).
A pass runs about every half minute, so a collection that has caught up reads
`discovering` and `reading` again for the moment each pass takes. `unknown` is
said only of a daemon too old to say whether collection is on. The app's chip
on the usage screen says the same word. The CLI
names each agent, project or card row (`codex-<pid>`, `<project>`, `AD-12`) while
AgentDocker still knows it, and shows its ID once it is gone; `(unattributed)` is
usage no session could be matched to, and a null card or role row is usage made
while the agent held no card or no role. `agentdocker task show <card>` (and the
`get_task` tool) says what a card has cost to date from the same records.
Local-output instrumentation records successful hook, stdio MCP and
managed/native Codex input writes and authenticated browser MCP response bodies
when collection is enabled. The separate
overhead line counts UTF-8 protocol bytes, including forwarded content and
wrappers. It is always marked partial: missing reports and older writers are not
measured, and a completed write does not prove a model consumed it. Browser
counts exclude HTTP headers, OAuth/token responses and consent pages. Counts are neither provider tokens nor a bill, and
are never added to the provider totals. No matching records still means
*not measured*, rather than zero; output text is not saved in accounting tables.
Shared native Codex MCP tool replies are assigned only to the conversation
verified for each call. Unverified replies stay unmeasured. If a batch mixes
conversations or unverified replies, only each verified reply's JSON bytes are
counted; shared array framing is excluded. Native hook and queue writes are
counted separately.

The MCP `usage` tool reads the same stored report and advertises that it is
read-only; querying usage does not enable collection or change its settings.

Collection is off by default. To enable it, add this section to your existing
`~/.agentdocker/agentd.toml` (or the file under `AGENTDOCKER_HOME`), preserving its
other settings:

```toml
[usage]
enabled = true
retention_days = 30
```

The running daemon picks it up on its next collection cycle. It reads supported
local Codex and Claude Code logs; it retains accounting metadata, not message
text. Optional `codex_roots` and `claude_roots` are arrays of absolute directories
without parent (`..`) path components; use a direct path rather than one that
walks up to a parent. Invalid roots produce an explanatory query error. Empty
arrays use the provider defaults. Turning collection off retains available
totals. Increasing retention does not restore previously discarded history.
Tracking metadata has a 256 MiB budget (database indexes and other state take
additional space). When a new record cannot fit, the report says that the storage
limit was reached and keeps totals partial. Existing dedupe records are preserved
so copied or replayed logs cannot count twice. Retention may free space, but the
fixed tracking budget cannot be increased through configuration. Do not
delete accounting tables to make space: doing so can invalidate deduplication.
AgentDocker's emitted-byte coverage is partial when collection is enabled;
without matching output records, overhead is **not measured**.

#### Cost from Claude Code's telemetry

Claude Code can send its own accounting as OpenTelemetry events: one
`api_request` event per API response with its estimated cost (`cost_usd`), the
input, output, cache-read and cache-creation tokens, the model, the request id
and the session id. The daemon can take them, on this machine only. In `agentd.toml`:

```toml
[usage]
otlp_listen = "127.0.0.1:4318"
```

The address must be loopback (`127.0.0.1` or `[::1]`) with a port; anything a
peer on the network could reach is refused, nothing listens, and `agentdocker
usage` answers with the reason until the line is fixed. The running daemon binds
the address within thirty seconds and follows later edits the same way. Under its
table `agentdocker usage` says where the receiver is taking events, or why it is
not (a port another program holds, which it tries again every thirty seconds). It is independent of `enabled`, which governs the
transcript collector: either alone works, and with both on a response reported
by both is counted once, taking its cost from the event and its tokens from
whichever arrived first.

Then tell Claude Code where to send: in the `env` object of
`~/.claude/settings.json`, or exported in the shell that starts it,

```
CLAUDE_CODE_ENABLE_TELEMETRY=1
OTEL_LOGS_EXPORTER=otlp
OTEL_EXPORTER_OTLP_PROTOCOL=http/json
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

`agentdocker setup claude-code --preview` prints these lines, with the daemon's
configured address in them, as a note in its plan; it writes neither your shell
nor your Claude settings for them. New sessions pick the environment up;
running ones do not. The receiver keeps the `api_request` events as usage
samples — attributed to the agent whose session the event names, exactly as a
transcript record is, and charged to the card and roles that agent held when the
response was made — and acknowledges every other event and the `/v1/metrics`
export without reading them. An `api_request` event it cannot count (one with no
session or request id, say) is answered as OTLP's partial success, which Claude
Code logs, and the report's gaps count it for that hour, so its totals say they
are partial. No prompt, tool argument or other event content is kept. It takes the JSON
encoding only (`http/json`); protobuf or compressed exports are refused with a
message that says what to set.

#### Your own estimate from a price table

No prices are shipped. To see an estimate beside the reported cost, add your own
prices, in US dollars per million tokens, to the same section:

```toml
[usage]
enabled = true

[[usage.price]]
provider = "acme"
model = "fable-*"
input = 3.0
cache_read = 0.3
cache_write = 3.75
output = 15.0

[[usage.price]]
model = "gizmo-7-mini"
input = 0.4
cache_read = 0.1
cache_write = 0.0
output = 1.6
```

`model` is a name or a pattern over one (`*` any run of characters, `?` one),
compared without case; `provider`, when given, must be the provider the usage
reported, and left out the entry prices any provider — some tools' transcripts
name none, so leave it out for those. All four numbers are required, each zero
or more; the first entry that matches a row's provider and model prices it.
A missing or negative number, a value of the wrong type, a missing or empty
model, an unknown field or more than 256 entries is an error in the table
alone: `agentdocker usage` answers with it, naming the entry, until the file is
fixed, while collection and the telemetry receiver go on. The estimate prices
the uncached share of the input total, cache reads, cache writes and output.
Where some response in an hour did not report its input total but some
reported cache tokens, that hour's uncached input cannot be told and is left
out, so the estimate is marked `~`. It knows nothing of a provider's actual
rates, plans, cache discounts or subscriptions, so it can be wrong even when
your prices are right: it appears as EST. COST, never in the COST column and
never added to it, and nothing is fetched from any network.

### Accounting storage

Run `agentdocker usage-storage --home /path/to/agentdocker-state` to inspect an
existing private state directory. The command prints JSON and starts no daemon.
It opens a separate read-only connection and does not initialize, migrate,
checkpoint or vacuum the database. SQLite may maintain shared-memory read locks
in its WAL sidecar. It does not change accounting retention or
recover records omitted at capacity.

The logical tracking budget is separate from allocated SQLite table/index pages.
The report measures all `usage_` tables and their indexes in one read snapshot,
including discovery and tracking metadata. Payload and unused space are included
in those pages; do not add them again. Whole-database page/free-page totals also
cover unrelated coordination state. Main-file, WAL and shared-memory lengths are
separate before/after observations; a changing WAL cannot be attributed entirely
to accounting. These measurements do not estimate injected tokens or billing.

Inspection refuses unsupported state and stops without partial totals if it
exceeds 128 accounting btrees, 131,072 pages or ten seconds between page steps.
Operating-system I/O itself has no hard timing guarantee. Use this on demand;
the normal Usage screen and report do not scan database pages automatically.
Missing state and refused scans produce an error with no partial JSON report.

### Standalone transcript scans

`agentdocker usage-scan --codex /path/to/rollouts --claude /path/to/transcript.jsonl`
prints token accounting for explicitly selected local files or directories.
Repeat either provider flag for up to sixteen inputs. Directories discover JSONL
files using the same bounded walker as collection; missing/unreadable inputs or
incomplete enumeration refuse the report. No provider, authentication or daemon
connection is used. Daemon configuration, accepted records and cursors are unchanged.

Records from the selected snapshots are ordered globally before the shared
accounting logic deduplicates copied logs, handles cumulative baselines and marks
conflicting records. Unknown counters stay unknown. `--by model|provider|hour`
selects grouping; `--since` accepts a duration or RFC3339 timestamp and `--until`
accepts RFC3339. Without a lower bound, the scan includes the earliest selected
sample. The upper bound defaults to the captured scan start. Ranges use UTC-hour
rounding, shown explicitly in the JSON report.

`scan_complete` describes the selected file snapshots. Unsupported records,
conflicts and partial tails leave visible gaps/partial coverage. Nonempty inputs
without recognized accounting records add a gap; an empty or entirely unrecognized
selection reports unknown counts. Supported format families are listed. Complete coverage
applies only to those snapshots, not all account activity or the remaining current
hour. The output contains paths and accounting metadata, never prompt/response
text. Injected-byte overhead is still unknown.

Each parser pass reads at most 4 MiB/4,096 records; prefix validation is separate.
Records above the 1 MiB parser limit produce gaps. The whole operation limits captured input to 8 GiB,
100,000 parsed samples, a 64 MiB metadata allowance, 1,024 reader gaps and five
minutes between operations; discovery retains its 10,000-file limit. These are
operation limits, not a hard RSS or OS-I/O deadline. A file that grows during the
scan, such as a session still being written, is read to the length captured when
the scan started. An input replaced by another file, shortened, or changed at the
same length with new change metadata, or an exhausted limit, refuses without a
partial JSON report. A scan cannot tell that a file which also grew had bytes it
already read rewritten in place: the daemon's collector catches that on its next
pass, and a scan keeps no state to check it. Temporary private accounting state
is removed before success; cleanup failure is an error. This command has no saved
progress and does not reconcile gaps in the daemon's retained history.

### Terminal and settings

**Project terminal** in the project header opens a shell in that project’s folder.
Each current agent also has a **Terminal** action: a managed agent opens its live
PTY inside AgentDocker; an external macOS Terminal session brings its existing
tab forward after checking the process identity. Other terminal hosts report
when focusing is unavailable.

**Open terminal** attaches to a managed live PTY. **Detach** leaves the agent
running. Copy uses the selected terminal range, or the visible screen when nothing is selected; paste respects bracketed-paste mode,
F6 leaves terminal focus, and Control+] detaches. Rejected input is reported;
already sent input is never automatically replayed.

**Settings** controls light/dark appearance, text sizes, terminal palette and row
spacing. Project selection and appearance are saved privately in `workspace.json`;
`ui.json` remains the settings compatibility file. Settings also opens installation,
rollback, launcher removal and retained-version cleanup. These operations preview
exact changes and preserve running releases; see [DISTRIBUTION-SETUP.md](DISTRIBUTION-SETUP.md).

---

## The console

Open **Projects → More → AgentDocker commands** to run a bundled `agentdocker` subcommand
in the selected project. Output stays in the window; **Previous** and **Next**
recall commands. This field runs CLI arguments without a shell.

Type the command without the leading `agentdocker` (though typing it
anyway is forgiven):

```
ps --all
journal --new
runtimes
leases
activity
channels
inspect <agent>
```

Streaming commands — `watch`, `events`, `logs -f`, `top` — never finish on
their own, so the console stops them after twenty seconds and shows what
they said. Run those in a real terminal.

---

## Command reference

Every command, by what you are trying to do. `--help` on any of them for
the flags.

### Exit status

A command ends with a status that says what class of thing went wrong, so
a script or an agent driving the command line can branch without parsing
text; the words and any details still go to stderr as `Error: … (Code)`.

| Status | Meaning | Daemon answers |
| --- | --- | --- |
| 0 | done | — |
| 1 | something unexpected: an internal error, a change made but not confirmed (look before retrying), or a failure that is not the daemon's answer (no daemon, a broken connection) | `internal`, `unconfirmed` |
| 2 | a usage error, the argument parser's own; also an invalid request, or a command that could not be started | `invalid`, `launch_failed` |
| 3 | nothing by that name, or too many | `not_found`, `ambiguous` |
| 4 | held or taken by somebody else | `conflict`, `name_taken`, `deadlock` |
| 5 | refused: not the caller's to do, the project is paused, or it acts as an agent, or registers a process, from inside another agent's session or from a sender that cannot be traced | `forbidden`, `paused`, `identity_mismatch` |
| 6 | not now: the daemon, its storage, an engine or a build is unavailable, busy, handing over, timed out or cancelled | `storage_unavailable`, `unavailable`, `engine_unavailable`, `build_failed`, `backpressure`, `timeout`, `cancelled`, `transferring`, `event_history_lost` |

The class holds wherever the answer was read — a `daemon reload` refusal, an
`attach` the daemon refuses or ends with an error — and `adopt --all`, which
tries every process, ends with the class of the first refusal after naming
each one by pid.

### What a command prints

A command has two readers, and each gets its own. A script, or an agent,
reads what it has always read: every column, every cell whole, no colour, the
same JSON and the same id alone on its line. A person at a terminal reads a
table that fits the terminal and a state in its colour.

`ps`, `leases`, `task list` and `task show` print for a person when stdout is
a terminal and plainly when it is not (a pipe, a file, a command substitution);
the other commands print plainly everywhere. Two flags on those four say
otherwise:

- `--format human` prints for a person even where stdout is not a terminal
  (into a pager, say), and `--format plain` prints as a script reads it even
  at a terminal.
- `--color auto|always|never` is colour in what a person reads. `auto`, the
  default: a non-empty `NO_COLOR` turns it off; otherwise a `CLICOLOR_FORCE`
  that is set and not `0` turns it on; otherwise `TERM=dumb` turns it off;
  otherwise it is on at a terminal. Plain output is never coloured, whatever
  is asked.

What a person reads:

- **A table fits the terminal's width.** Each column is one of three things
  to its row: what the row is a row of (an agent's id, a card's key, a
  lease's id), which is never left out and never shortened; something always
  shown, the longest of which is shortened with `…` when room runs out; or
  something a narrow terminal does without. Those go first, the least needed
  first, and a last line names them: `not shown at this width: MODEL, PID`.
  A row is one line. On a terminal too narrow for even that (every
  shortened column at its least), the table gives way to a block a row: what
  the row is a row of on a line of its own, then each field on a labelled
  line, nothing left out and nothing shortened. A process nobody registered
  has no agent id, so wherever `ps` lists one its process id stays. The
  width is the terminal's own, and one that says it has no columns is taken
  as the narrowest; where stdout is not a terminal, `COLUMNS` when it is set,
  and otherwise nothing is fitted.
- **A state has a tone**, the same five the app uses: quiet (ended, nothing
  known), positive (running, done), attention (stopping, in review, a lease
  with under a minute left, an agent not connected), alert (failed, blocked,
  expired, a container at a dead end) and on its way (created, ready, in
  progress). The word and the tone are of one state. The word always says
  the state; the colour
  only adds weight, and what is not known is never given the colour of good
  news. The colours are the terminal's own sixteen, so its palette decides.
- **An answer that did not come is said.** `ps` reads what each agent is
  doing, the day's tokens and whether an ended one comes back; when one of
  those reads fails, a last line says which could not be read, rather than
  leaving its column looking like a column of nothing. An ended agent whose
  answer was for another run of it reads `whether it comes back is not
  known`, where a script still reads only how it ended.
- **A time has its zone** (`YYYY-MM-DD HH:MM +00:00`), the offset that
  moment had where the reader is, so a summer moment read in winter keeps
  summer's; and a holder or an author is named where the daemon knows the
  name.
- **A report that could not be written is an error.** Only a reader that
  went away (a pager closed) ends it quietly.
- **Nothing somebody wrote can act on the terminal.** A control character in
  a name, a title, a note or a comment is written out (`\e`, `\n`,
  `\u{202e}`), as is a mark that reorders text.

Each stream is decided for itself: stdout in a pipe with stderr at a terminal
prints plainly on stdout.

### Look at the fleet

| Command | What it does |
|---|---|
| `ps` | Agents grouped by project, with MODEL (the model the session last reported for its current conversation when known, the model named at launch when none has been reported, and `-` only when neither is known; when both are present and differ, the reported model is shown), STATUS (a managed container refused at a dead end says `start unknown: stop it before retrying` or `preparation unfinished: stop it before retrying` rather than `created`, [Container engines](CONTAINER-ENGINES.md) says why; a run that ended says how where the daemon saw it — `ended by signal 15`, `ended, found gone`, `never started`, `deregistered` — and otherwise its status, `exited (code unknown)` where nothing proved how; then, for an ended agent, whether it comes back — `restart 2 of 3 in 4s`, `restart 2 starting`, `restart waiting: daemon handing over`, `gave up restarting (on-failure:3, 3 restarts)`, or `restart cleared by a stop (was on-failure:3)`), INPUT readiness and, when usage collection is on, each agent's TOKENS over the last 24 hours (input and output, in three figures); a TEAM column when a Claude Code agent team is running (`lead of <team>`, or `<name>, teammate of team-lead in <team>`); a THREAD column, where any agent's provider says something of its own conversation, with the role a spawned Codex thread was given and whose thread spawned it (`reviewer of <agent>`, `child of thread <id>`); `--input-details` adds the one fix for each session that cannot take messages now; on an interactive terminal, stderr also notes when live sessions hold no role (`agentdocker role` assigns one), and prints one shell-wrapper footer line when a listed live session waits for its next prompt because it was started outside AgentDocker's live channel and the shell wrapper is not loaded (using the same shell status as `setup --health` and `runtimes`: `agentdocker setup --shell`, a prepared `setup --apply <id>`, a new-terminal or mismatched startup-file note, or `agentdocker start` in an unsupported shell; silent when loaded or when no listed session waits for that reason) |
| `top` | The fleet live, redrawing as the daemon reports changes |
| `activity` | What each agent is up to, in three words — STATE (working, blocked, done, failed, stopped), STATUS this moment (busy, waiting, idle) and WAITING FOR from you (permission, input, sandbox, question) — with CARDS for verified holds in key order, a block's resource and holder, and *(weak evidence)* where the word is inferred rather than reported; `ps` prints the three as one cell, `working · waiting · permission` |
| `usage` | Tokens the providers reported, filtered explicitly with `--agent <id>` (`--as` alias) or `--project <id\|path>`, one row per agent (`--by model\|provider\|project\|hour\|card\|role`: card is the board card held when each response was recorded, role the agent's roles then), each count with its coverage (`~` where some samples did not say, `—` where none did), the share of input read from cache, the provider-reported estimated cost where its telemetry said one, an EST. COST column only when a `[[usage.price]]` entry of yours matched some row (your prices on the reported tokens: an estimate beside the reported cost, never added to it, not a bill), a FIGURES column saying whether the row's counts are `exact` (the provider's own count for each response) or `estimated` (differences between its running totals are in it; `—` where older totals cannot say), and under the table what the totals cover: the range answered, retention, gaps, whether collection is on and where the telemetry receiver listens, and AgentDocker's emitted-byte overhead with partial coverage, or *not measured* without matching records; `--since 24h`, `--json`. `AGENTDOCKER_AGENT_ID` does not narrow this query. |
| `inspect <agent>` | Everything known about one agent, as JSON |
| `logs <agent>` | An agent's captured output, at most 16 MiB kept per agent (the newest 8 MiB and the 8 MiB before them); `-f` to follow, `--compress` for an rtk view |
| `validation <id>` | The retained log of one validation; `--compress` for an rtk view |
| `events` | The daemon's event stream; `[[webhooks]]` in `agentd.toml` posts a signed copy of chosen kinds to an address you name (see [webhooks](ARCHITECTURE.md#events)) |
| `webhook deliveries <name>` | A webhook sink's latest attempts to post, oldest first: the event, which attempt, whether it was delivered, will be retried (and when) or was given up, the receiver's status code or a word for why there was none, and how long it took; `--limit` (up to 200), `--json` |
| `ping` | Check the daemon is reachable. A daemon that is not serving says so after its uptime: offering coordination to a successor or a candidate opened while another daemon's handover offer was open, whose writes answer `transferring` until that offer settles; or handed off, its offer settled, staying fenced with its writes still answering `transferring`. A daemon whose storage failed refuses it, and the refusal prints the failure with the daemon's pid and version |

At a terminal, `agentdocker ps` lists up to five live sessions that need
your help just below the table, on stderr, in table order. Each line names
the session and gives one step. A live command such as `agentdocker attach`
goes here so it stays whole even in a narrow window. An ended session keeps
its bring-back command in INPUT on `ps --all` so you can find it beside the
right past session. A command uses the live name when safe and unambiguous,
otherwise enough of the ID to pick that session, starting with 12 characters.

If more sessions need help, the last line gives the count. Run
`agentdocker ps --input-details` for all the explanations in place of the
short list. A session waiting for its own check-in needs no action. Plain
output (`--format plain` or a pipe by default) keeps the original table,
including the inline attach command, without the new list.

An agent that has ended shows the exit code that was recorded for it: `exited (0)`, `exited (1)`. `exited (code unknown)` means no code was recorded, and says nothing of why the process ended: the daemon found a process it only watches (a registered or adopted session) gone without seeing it end, or the process ended without a code, as one ended by a signal does. `up` says the same of an entry as `exited with unknown code`; an entry waiting for that one to exit 0 is not started, since an unknown code is not a 0.

### Start, adopt and stop

On the **Name** line of `agentdocker start`, press Enter to use the role
you picked or type another name. With no role, the default is the tool's own
word, such as `claude`, `codex` or `agy`. If another live session already has
the default, the next one gets a number (`reviewer-2`, for example). A name
you type must not be held by any live session, in this project or another.
To skip the Name line, use `--name`. For a tool already set up,
`agentdocker start --tool codex --name writer --no-guide` skips the whole
picker in your terminal. A session started from a card is named after its
tool. An Agentfile keeps the name you gave each entry.

Run `agentdocker ps` to see each name. It marks generated names so you can
rename them. Use a whole name or a unique ID prefix. For example,
`agentdocker rename codex-2 writer` gives the live session a new name.
The name stays with the session across daemon restarts and reconnects. If
someone took it while the session was away, it comes back with a number.

When you start a new session in the terminal picker, **Permissions** comes
after the tool is ready. Press Enter for **Ask before acting**. AgentDocker
adds no permission flag, so the tool's own settings decide when it asks.
Choose **Full access** only if you trust the tool to run commands and change
files inside and outside this project without asking you.

| Tool | Ask before acting | Full access |
|---|---|---|
| Claude Code | Uses Claude Code's settings | `--dangerously-skip-permissions` |
| Codex | Uses Codex's approval and sandbox settings | `--dangerously-bypass-approvals-and-sandbox` disables both approvals and the sandbox |
| Antigravity CLI | Uses the Antigravity CLI's settings | `--dangerously-skip-permissions` |

Permission options you type after `--` take precedence. The picker tells
you which option it used. The choice applies to this session alone. It is
never remembered for a new session or added to one an agent, card or crew
starts. **Back** returns you to the default. A plain shell launch keeps only
your own options.

When you reconnect, Claude Code and the Antigravity CLI keep the recorded
launch choice. A reconnect run by an agent leaves out their bypass options
and any explicit full-access override for a supervised Codex launch.
Codex restores permissions from the saved conversation in your terminal.
AgentDocker cannot override those permissions on a terminal reconnect.

`agentdocker ps` shows `full` under **ACCESS** and the app's Agents view
shows **Full access** when AgentDocker knows you started with full access.
The tool or your organisation can still restrict it. A blank means unknown,
including when permission settings came from a profile or an older session.

| Command | What it does |
|---|---|
| `start [--tool <tool>] [--name <name>] [--unmute] [--no-guide] [-- <tool options>]` | Guided arrow-key terminal launcher (macOS and Linux): when this project has ended sessions that held a role and can be brought back, Step 1 offers `Bring back <name>` (newest first, one per name, up to five, filtered when `--tool` or a shell wrapper fixes the tool) above the project's roles and brings the chosen session back through the same path as `agentdocker reconnect`. Otherwise pick a role from the project's palette (or press `r` to assign a role to an existing live roleless session), choose whether to replace or share if that role is held, pick an installed tool (`claude-code`, `codex`, `antigravity`; defaults to a cross-vendor tool when a counterpart seat is live), run one-key inline setup if unwired, choose permissions and (for Antigravity) idle wake, confirm the name, and launch the session with its role, idle wake, and sanitized launch options armed from the start (`prepare_launch` by `(pid, born)` for Claude Code and Antigravity; person-verified `role_assign` from the launcher for Codex). Running bare `agentdocker` with no arguments inside a git or `Agentfile.toml` project opens `start` directly; outside a project it prints concise help, and outside a person's interactive terminal (`stdin`/`stdout`/`stderr` TTY, `TERM != dumb`, `CI` and `AGENTDOCKER_NO_GUIDE` unset, outside every agent session) bare `agentdocker` exits 2 with usage. When `setup --shell` is enabled, interactive terminal invocations of `claude`, `codex`, or `agy` inside a project open this menu when arguments match the per-tool interactive allow-list (empty args, known session flags, `codex resume <uuid>`, or a lone multi-word prompt containing whitespace; single-word subcommands like `claude doctor` or `codex exec` and non-session flags pass straight through plain); `Esc` runs the plain tool, choosing **Start plain (don't ask again in this project)** mutes the project in `~/.agentdocker/guided-start.json` (`agentdocker start --unmute` re-enables it), unreachable daemons or pre-launch errors (including Antigravity pre-spawn checks) fail open to the plain tool with a one-line stderr notice, and every plain `claude` launch still carries `AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1` and `--dangerously-load-development-channels server:agentdocker` so idle terminal wake is preserved. Arrow keys move, Enter confirms, Backspace steps back, Esc cancels/starts plain (after a 50 ms prefix wait so split arrow sequences are not misread), and Ctrl-C restores the terminal and exits 130 without launching anything |
| `run <command>` | Launch a command as a supervised agent; `--in-pane` starts it in a new tmux session instead, and a pane launch that fails says what it found and the next step: `retry` when nothing reached tmux, `review` when its command may have run and its pane is gone (an isolated checkout is kept until `worktree-remove`), `inspect` when that is not known. A launch that runs Codex (runtime `codex`, or a program named `codex` at any runtime) is held to the model its command gives Codex: `--model` the command does not state (`-m`, or `-c model=`), or contradicts, is refused, so say the model in the command or leave `--model` out. `--provider` is refused beside `--oss`, `--local-provider` or `--profile` in the command, which choose a provider without naming it |
| `codex [--name <name>] [--resume <uuid>] [-- <codex options>]` | Start Codex in this terminal so AgentDocker can reach it: the same Codex and conversation, run through AgentDocker's launcher, so a message wakes it even while it is idle, and it can hold a role (`role --as <name> reviewer`, or the app's Roles menu) like an agent the app launched. `--resume <uuid>` reopens that persisted root conversation UUID on AgentDocker's live channel. The binary behind the `codex` on `PATH` is used; experimental |
| `codex-input-resolve --agent <agent>` | Review the Codex questions a stopped managed Codex session (`run --codex-input`) kept, read-only. One whose response may have reached Codex keeps the session from starting again; after looking at the Codex conversation, close it with `--request '<id>' --confirm <confirmation> --note "<why>"` as the preview prints them. Nothing is sent to Codex; the intent goes to the journal first. A question whose publication is uncertain is shown but cannot be resolved here, and a never-answered one is closed by the session's own start ([details](CODEX-INPUT.md#a-question-open-when-its-controller-stopped)) |
| `register` | Announce an already-running process as an agent. `--pid` names its process: this command's own shell (`--pid $$`) or another of its parents. From inside an agent's session any other is refused `identity_mismatch` (exit 5), and a process an agent already holds is registered only from inside that agent's own session; from your own terminal, any process may be named |
| `discover` | Agent processes nobody registered |
| `adopt <pid>` | Register one of them; `--all` for all. Its pid is checked as `register --pid`'s is: from inside an agent's session only a process that session may name, else refused `identity_mismatch` (exit 5); from your own terminal or the app, any |
| `stop <agent>` | Signal an agent to stop. Its record says so from then on (`"stop_requested": true` in `inspect`), even if it exits 0, until it next starts under the same id. How hard it was asked is kept with it (`"stop_intent": "graceful"` or `"kill"`), and a stop that had not reached the agent's session when the daemon was restarted is sent again by the daemon that comes back, at that strength |
| `restart <agent>` | Replace a managed container after confirming it exited |
| `reconnect <agent> [--detach] [--claude <path>] [--codex <path>] [--agy <path>]` | Bring an ended Claude Code, Codex, or Antigravity CLI (macOS and Linux) session back under its own record — same agent id, name, roles, queued messages, cards, and leases — scoped to the current project first. In an interactive terminal it runs in your own terminal, even if AgentDocker supervised it last time. `--detach` (or non-interactive callers) relaunches under the daemon in the background, printing the bare id on stdout and an `agentdocker attach` notice on stderr. `--claude`, `--codex`, and `--agy` choose the tool binary when not recorded or on PATH. Refuses, with the reason, while live, when another live session holds the conversation, on an unsupported runtime (naming what works instead), in another checkout, or while unconfirmed delivery remains |
| `provider report <agent> --kind <kind>` / `resume <agent>` / `retry <agent>` | What an adapter says about a session's provider: `report` a limit or interruption (`usage`, `rate`, `budget`, `billing`, `concurrency`, `context`, `authentication`, `transport` or `unknown`; `--reset-at`, `--quota-group` and `--model` only when the provider said so), `resume` queued delivery after checking the limit (received input is not replayed), `retry` the session's bound input receiver after the daemon gave up restarting it |
| `deregister` / `rm` | Mark an external agent finished / forget a finished one |
| `role <name>…` | Give an agent (`--as`) roles from its project's palette (`roles`) — `role --as codex-1 reviewer tester` — in place of what it held; `--add reviewer` and `--remove tester` change one at a time, `--clear` takes them all away. Running `agentdocker role` (or `agentdocker role --as <agent>` with no role arguments) in a person's interactive terminal opens the arrow-key role picker; non-interactive calls require explicit arguments. Roles are yours to give: run from an agent's own shell it is refused. A command that names no sender speaks as you only from a terminal outside every agent: where a provider's own variables are set (`CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`) it asks for `--as` instead, even when the provider's process cannot be found. An agent's `send --to role:reviewer` reaches every reviewer in the project, in the role's room (one thread, where the sender hears the answers); `handoff role:reviewer` needs the role's one holder |
| `roles` | A project's roles, each with its colour: the five every project offers (lead, implementer, reviewer, explorer, tester) and your own. `roles add "Security reviewer" --color red --description "…"` makes one, `roles set reviewer --name "Code review" --color pink` changes one (its address stays), `roles rm tester` takes one out. `roles set reviewer --tools review_verdict,review_gate,get_task` offers its holders only those MCP tools and the few every agent keeps (`--tools` works on `roles add` too), `roles set reviewer --all-tools` offers every tool again; the list shows a limited role's tools. Only you change them, and nothing holds a role until you give it; run from an agent's shell, including a Codex conversation's shared server, they are refused. `--project` names another project |
| `standby [<agent> <duration\|off>]` | Arm an Antigravity CLI session to stand by for messages at the end of each turn, for up to the duration (`8h`, `30m`, `90s`; at most 24h), or end its standby with `off`. Omitting arguments (`agentdocker standby` or `agentdocker standby <agent>`) in a person's interactive terminal opens the arrow-key picker; non-interactive calls require both arguments. `ps` and the session's terminal tab title say how long is left, and say so when it has stopped listening. You arm any session; an agent (`--as`) may shorten or end its own, and arm itself only in a session started with `agentdocker agy`. Esc in that session gives the prompt back at once |
| `agy [--standby <duration\|off>] [--no-prompt] [--allow-agentdocker-tools] [-- <agy options>]` | Start the Antigravity CLI in this terminal on AgentDocker's live terminal channel, so that an arriving message wakes it while it sits idle (ten seconds after an Esc that cancelled a turn), holding while you type or while an unsent draft sits in its composer, with the turn-end standby armed (eight hours unless said) as the fallback whenever the composer's screen is not recognised or stdin or stdout is not a terminal. Its pre-launch grant (`prepare_launch`) is keyed on the launched process's PID and birth; if the grant expires unused or the process exits before registering, the daemon emits a `launch_grant_expired` event and sends you a notice naming the project and PID. It is given a first prompt of its own unless `--no-prompt` or a prompt after `--` is given: its hooks have told it who it is, where the work stands and what messages wait, and the prompt asks it to answer *ready* and call no tool, so no permission prompt of agy's stops it (a waiting message that asks for work is taken up at once; a conversation resumed with `-- --conversation <id>` or `-- -c` is told it was resumed). The session registers through its hooks, reports its model and can be woken without you typing. `--allow-agentdocker-tools` lets AgentDocker's own MCP tools run without agy asking in this session (off unless you give it; never shell commands or another server; refused from inside an agent's session; agy's own settings are not changed). Needs the hook set up (`setup antigravity`). Not on Windows |
| `rename <agent> <name>` | Give a live agent a name of your choosing (up to 64 characters, unique among live agents); its id and everything addressed by id are unchanged |
| `deregister --as <agent>` / `rm <agent>` | Mark an external agent finished, without signalling its process / forget a finished one. `rm` on a live agent says which of the two applies: `stop` for one AgentDocker started, `deregister` for one it did not. A finished record that holds nothing is forgotten by itself thirty days on, or after `[agents] retention` in `~/.agentdocker/agentd.toml` (`"off"` keeps every record) |
| `up` / `down` | Start or stop the agents in an `Agentfile.toml`. An entry with `after = "build exits 0"` starts once `build` has exited 0; `up` stays while it waits (`waiting: build exits 0`), and if `build` exits otherwise, is stopped or fails to start, it and everything waiting on it are not started (`not started: build exited 1`) and `up` exits unsuccessfully. `up test` alone takes an earlier exit 0 of `build`, from another `up`, as success when it was `build`'s own: its record says no stop was asked of that run, and it is still the run of the entry as this file gives it now (the same command, runtime, working directory, environment and the rest of how it runs; not renamed). Edit `build` in any of those ways, or give it `isolate = true`, and bring it up again before `test`. An earlier `build` that was stopped does not count, whatever it exited with (`not started: build was stopped`), and neither does one whose record cannot show this (`not started: build ended before this run; …`); the record is kept, and the answer with it, across a daemon restart and until retention forgets it. For an agent `up` is watching, only an exit 0 whose event it received counts, so an exit 0 seen after `up` has said its event stream ended does not |
| `agentfile check` / `upgrade` / `schema` | Read an `Agentfile.toml` the way `up` will — any version upgraded, `${VAR}` expanded from this environment, commands built — and show what would start, without starting it (`--json` for a program; an agent's `env` is shown as names, never values, and command arguments as they will run, so a secret belongs in `env`, not in `args` or `prompt`); rewrite a version 1 file as version 2 in place, keeping its comments and saving a setup undo receipt (`agentdocker setup --undo <id>`; `--print` to see it instead); print the JSON Schema of the format, for editors (`#:schema <url>` on the file's first line) |
| `heartbeat` | Report that an agent is alive |

### Talk

| Command | What it does |
|---|---|
| `send` | Message an agent (or `role:<name>`, the one agent with that role in your project), the project, a topic, or everyone. An agent reaches only its own project and you; its `all` means its project, and you can still send anywhere. A `--link kind:target` (repeatable) travels beside the text: a path, a commit, a pr, a url, a task, a message or a memory for the reader. A task is named by its card's key or id (`--link task:AD-12`), here and wherever a command takes `--link`. `--idempotency-key <key>` is your own token for this one send (a UUID, say): repeating the command with the same key after a lost answer queues nothing and prints the first message id again, for up to 24 hours; the daemon keeps the newest 4,096 keys in memory, so after they turn over or it restarts the same key is a new send (see [the protocol](ARCHITECTURE.md#messaging)). |
| `delivery <message>` | Where one of your messages stands with each agent it was queued for: answered, delivered, received by the model, shown to its session, or why it is still waiting (next prompt, a browser agent's check-in, paused, blocked, ended). Never "read": nothing says a model read it. `send` prints the id; `--json` |
| `watch` | Stream messages for an agent or matching topics. Topics keep their messages: `watch --as <agent> 'repo/#'` first shows what each matching topic kept since the last topic message that agent acknowledged there (everything kept, the first time), then streams live; `inbox --as <agent> --ack <id>` on a topic message moves that topic on past it. A topic line shows its `seq:`; without an agent, topics are live only unless `--after-seq <n>` replays from that point. One watch replays at most a topic's newest 500, 5,000 in all, and says how many older ones it did not replay |
| `inbox` | Messages queued while an agent was not watching |
| `ask` | Ask an agent — or the human — and wait for the answer. `--kind question\|permission\|access` says what is being decided; `--option "Label: what it means"` (repeat) offers choices, `--multi` lets several be chosen, `--no-other` takes only those; `--stale-after <secs> --stale-action keep_waiting\|withdraw\|answer:<label>` says what happens when nobody answers in that time; see [Three kinds of question](#messaging-and-delivery) |
| `answer` | Answer a question somebody is waiting on: words, or `--choice <label or number>` (repeat for a multi-select), `--other <words>` for an answer of your own, taken as written (never read as an option's label or number), and `--note` for words beside a choice. A card for a remote sender's held message takes `Release` or `Drop` |
| `questions` | Questions waiting for an answer, each with its kind, `[stale]` when its window passed, and its options numbered |
| `conversations` | What you can read: every conversation with its unread count, newest first |
| `history <conversation>` | What was said in one conversation, oldest first; `--read` marks it read through the last line shown, for you or for `--as <agent>` (the agent's own shell, through `AGENTDOCKER_AGENT_ID`), never the other |
| `thread <message>` | One message and the replies under it |
| `search <query>` | Find archived messages by text (`--project` narrows; `--as <agent>` searches only what that agent could list) |
| `me` | Register yourself as an agent named `user` |

A successful `send` prints the message ID on stdout. Acceptance and recipient
warnings go to stderr: a queued message can still be waiting for another prompt
in a session without an input receiver. Each warning names where the session
stands and the one thing that would get it taking messages — the same fix
`agentdocker ps --input-details`, the INPUT column's words and the desktop
give: `agentdocker reconnect <ref>` for an ended Claude Code, Codex, or
Antigravity CLI (macOS and Linux) session that can be brought back (`ps --all`
reads `Session ended · agentdocker reconnect <ref>`, using `<short id>` when
a record in another project, a newer record or a live one shares the name,
and `Session ended` alone when a row cannot be brought back), a live-channel
reopen command for a live session
started outside AgentDocker's channel, `agentdocker setup <runtime>`
first for a session nothing of which ever reached AgentDocker, a live Codex from Launch agent, waiting out a provider
limit, reviewing a paused delivery, ending a working session's turn with Esc, or the agent's own read of its inbox. `agentdocker reconnect` and
**Reconnect here** start an ended session again; no fix resubmits the
session's initial prompt, and once its receiver is back, queued delivery offers
the same unacknowledged message again. Provider limits remain separate from receiver
health. When the daemon does not report readiness, `send` prints `recipient input readiness unavailable from this daemon` rather than imply that every recipient can wake.

While you type a line in a live Codex's terminal (one started with
`--codex-input` or Launch agent) or in an Antigravity CLI terminal (`agentdocker agy`
or a session AgentDocker started), a message from anyone else waits until you
have stopped for three seconds or pressed Enter, so it never starts a turn that
prints over your line; your own messages never wait. Meanwhile its INPUT reads
**Waiting for the person to stop typing** (and `events` shows `input held` on Codex).
If you stop typing in an Antigravity CLI terminal with an unsubmitted draft still
sitting in its composer, incoming wakes continue to wait without clearing or
submitting your text, and INPUT reads **Waiting for an unsent draft in its composer**
until you send or clear the draft.
AgentDocker types no message into any other terminal or multiplexer pane:
other sessions take messages through their provider's own input.

A working session is offered what waits for it between its tool steps. If a pause or a resume is still waiting after one step, its INPUT reads **Pause did not reach this session** or **Resume did not reach this session**; if a message at least 30 seconds old is still waiting after three steps in a row, it reads **Messages waiting until its turn ends**. What waits is kept and arrives when the turn ends. To end the turn now, press Esc in the session's terminal; for a session AgentDocker started in the background, `agentdocker attach <name>` takes you to it first.

To bring an ended Claude Code, Codex, or Antigravity CLI (macOS and Linux)
session back under its own record — keeping its agent id, name, roles, queued
messages, cards, and leases — run `agentdocker reconnect <name>` (or press
**Reconnect here** on its row or Details in the desktop app, or pick
`Bring back <name>` in `agentdocker start`). Name lookup checks the current
project first; when several ended sessions share a name, the newest
reconnectable one wins and `reconnect` prints `Bringing back <name> (<short id>,
ended <when>)` — adding `in <folder>` when the session belongs to another
project — before starting (older namesakes, and any name shared across projects,
show `agentdocker reconnect <short id>` in `ps --all` and the app so each row's
command targets that exact row wherever it is run). Pass `--claude <path>`, `--codex <path>`, or `--agy <path>` to
override the tool executable; pass `--detach` to keep a supervised session in
the background and print its bare id on stdout with an `agentdocker attach`
notice on stderr.

For Claude Code, Codex and the Antigravity CLI, `agentdocker reconnect` and **Bring back** in `agentdocker start` run the session in your own terminal, even if AgentDocker supervised it last time. AgentDocker supervises a session started with `--detach`, from somewhere that is not an interactive terminal, with **Reconnect here** in the app, with `agentdocker run`, or from an Agentfile.

When you bring Codex back in your terminal, its saved conversation keeps the
same agent and queue, including earlier delivery receipts. If AgentDocker
cannot verify the conversation or a message is still unconfirmed, it keeps
the queue and stops the attempt. In `agentdocker inspect <name>`, check that
the saved conversation and working directory belong to the session you meant.
For an unconfirmed message, use **Review delivery** while the session can
still answer. If it has already ended and cannot confirm delivery, keep its
files intact. Check the conversation in Codex before deciding whether to
send the message again in a new session. A session that reopened and then
ended unexpectedly is reported separately from a failed reconnect.

Until Claude's channel connects, `agentdocker ps` reads **Waiting for you to
accept Claude's prompt**. If you brought it back in your terminal, the line
below reads **Its prompt is in the terminal where you brought it back.**
For a detached session, `reconnect` prints `The session is waiting for you to
accept Claude's prompt; agentdocker attach <name> takes you to it; Ctrl-]
leaves it running.` on stderr. Attaching takes you to the prompt without
typing or accepting anything.

Recorded launch options from
AgentDocker-owned launches and explicit environment values (such as
`CLAUDE_CONFIG_DIR` or `CODEX_HOME`) carry over without replaying any original
prompt, and reconnect restores each session's own last active model (the model
reported for its conversation when known, otherwise its launch model) through
that tool's session model option (`--model` for Claude Code and Antigravity
CLI, `-c model=...` for Codex) without modifying the tool's global settings
file — replacing any stale launch `--model` if the model was switched inside
the session so two sessions of the same tool never inherit each other's model,
pinning an alias launch (such as `--model opus`) to the resolved model ID
reported for that conversation, and keeping a Claude `[1m]` context-window
suffix from launch or Claude settings when the base model matches. Thinking or
effort level is restored when it was passed at launch or is part of the model
ID itself (as on Antigravity CLI); an effort level changed inside a Claude Code
or Codex session is not yet recorded separately. If a recorded model ID does
not map to a safe CLI flag, reconnect leaves the tool on its current default
and notes it once (on stderr in the CLI and as a status toast in the desktop
app) so you can choose the model inside the session.
For Codex, permission overrides like `--yolo` are restored from Codex's
saved conversation rollout on foreground reconnect and passed directly on
supervised reconnect; for managed Antigravity reconnect (desktop **Reconnect
here** or `--detach`), AgentDocker sends its fixed resume-standby prompt rather
than any previous prompt, and that fixed prompt appears in the conversation
transcript. Externally started sessions with no recorded launch options note on
stderr that they return with the tool's defaults; unsupported or ambiguous
recorded options refuse without modifying the record. Complete Claude's startup
channel consent when prompted; the AgentDocker MCP entry must include
`--claude-channel` (see [Claude channel setup](CLAUDE-CHANNEL-INPUT.md)). Hooks
alone cannot start an idle turn. A copied instruction is not executed by
AgentDocker.

### Share a resource

| Command | What it does |
|---|---|
| `claim` | Claim a lease on `path:`, `branch:`, `task:`, or anything. Claiming what you already hold renews it; `--fresh` asks for a new lease only, so a lease you already hold that would stop another agent (on the resource, over or under it, in a conflicting mode) is in the way too (with `--wait` the command asks again until it is released or the wait is spent; a daemon older than the command is told apart by asking it, and nothing is claimed from one): for a slot one process at a time may use, whoever its workers claim as |
| `renew` / `release` | Extend or give up a lease you hold. `release` takes the lease's id or the resource it is on, as `claim` took it (`release task:build`, `release src/main.rs`), and prints the id it released for a resource: the lease on exactly that resource, never one on a folder above it or a file beneath it, and `not_found` when you hold none there. A word of hex digits alone is read as a lease id, so a file of such a name is written `./abc` or `path:abc`; `--all` releases everything you hold |
| `request-release <resource>` | Ask whoever holds it to let go: each holder gets a `release_request` message with your `--reason`; the answer comes back to you as a `release_response` message. Asking again for the same resource repeats the pending request rather than sending another |
| `respond-release <request>` | Answer a release request put to you, by its message id: `--accept --summary "…"` has the daemon release those leases for you and journal the summary; `--decline --reason "…"` keeps them and says why |
| `leases` | Every lease held right now |
| `waiting` | Claims waiting for a resource, in the order they will be served: higher priority first, then oldest |
| `task` | The board of work. `task create "Fix login" --acceptance "SSO works" --lane ready --priority high --size m --due YYYY-MM-DD --tag auth --blocked-by AD-7 --link pr:#<n>` files a card and prints its key (`AD-12`); `--parent`, `--description` and `--blocker "waiting on legal"` say more, and `--board` files it on another board. `task create-many cards.json` files up to 50 at once, all or none, each able to name another of the batch by its `ref` as its parent or in `--blocked-by`. `task pull --as <agent>` takes the next ready card (the first in the board's pull source, free and waiting on nothing; it says how many are held or waiting when there is none), `task pull AD-12 --as <agent>` that card, from any open lane when nobody holds it; either holds it as a `task:<id>` lease (four hours; `renew` extends it, an exit releases it; a card whose hold lapsed is taken over only with `--take-over-from <holder>`; a refused pull says what it found — `free`, `named`, `held`, `lapsed`, `ended` or `archived` — and the step past it). A card that waits on something off the board (`--blocker "waiting on legal"`) is not taken while it waits; when nobody holds it and what it waited on has happened, any agent of the project takes it with `task pull AD-12 --unblock "legal signed off"`, which clears the wait and keeps those words and what it waited on as a comment on the card and a line in the journal, so nobody has to remember who filed the card or wait for you to clear it. `task move AD-12 review --comment "ready for eyes"` moves it to a lane by slug, name or category (`--after`/`--before` another card places it; anybody in the project moves a card: it stays its holder's, who is told when it was somebody else, except that a card somebody else sends back to Backlog or Ready is freed for the next taker; moving a card is not taking it, and an agent takes one nobody holds by pulling it by name; back to Ready or to Done ends the hold). `task show AD-12` is the card in full: fields, comments, history, what it waits on, and its time in each lane (a `time` line: each lane's total, `×n` for the stays, `(now)` on the lane it is in, then `pull to done` for a card that was pulled and is done, and a note when its history does not show all its time, which it then leaves out rather than guesses). `task update AD-12 --assignee bob --priority low --tag ui` edits it (`--size ""`, `--due ""`, `--parent ""`, `--no-tags`, `--no-blocked-by`, `--no-links` clear). `task comment AD-12 "…" [--reply-to <comment>]`, `task comment-edit <comment> "…"`, `task comment-delete <comment>`. `task archive AD-12`, `task unarchive AD-12`, `task archive-lane done`. `task boards`, `task board-create Sprint --template agents` (classic, agents or simple), `task board-update sprint --lanes lanes.json --pull-source approved`. `task search "logn page"` finds cards by words, slips forgiven, a key exactly. `task start AD-12 --runtime codex` starts an agent on a card nobody holds that waits on nothing, and hands it the card. With `--runtime antigravity` it starts the Antigravity CLI told the card as its first prompt, in its own worktree, standing by for messages for up to 59m30s after each turn; past that, nothing reaches it until someone types at its prompt (`agentdocker attach <name>`). It needs `agentdocker setup antigravity`, agy to trust the project (open it in agy once), and is not available on Windows; the worktree it is given is trusted for that session alone, and agy's own settings are not changed. agy asks before it runs an `agentdocker` command or one of AgentDocker's tools: answer in its terminal, or give `--allow-agentdocker-tools` on your start to let AgentDocker's own MCP tools run without asking in that session (off unless you give it; never shell commands or another server; a rule's start never has it). `task rules`, `task rule-add "Stale review" --idle review --days 14 --comment "Still waiting?"` (or `--enter LANE`; `--move LANE`, `--archive`, `--start RUNTIME [--max N]`), `task rule-off\|rule-on\|rule-rm <id>`. `task tags`, `task tag ui --color teal [--rename frontend]`, `task tag-rm ui`; `--plan` on `create` and `update` names the plan a card carries out. `task list [--board B] [--lane L] [--assignee me --as <agent>\|mine\|none] [--open] [--query words] [--tag T] [--archived] [--limit 100] [--offset N]` (a page, each card with how long it has been in its lane; it says when the board goes on and where the next page starts); `--assignee mine` is your cards together with those held by your agents — launched with `run` or `up` from your own terminal, the app's launch, or `task start` and start rules, or a Claude Code or Codex session you started yourself in a terminal app or IDE (root's install, or one whose signature verifies), or over SSH, with no agent's session anywhere above it (their records carry `launched_by=user`, so `ps --label launched_by=user` lists them; a session inside a multiplexer server such as tmux cannot be told apart from an agent's and is not counted) — and, with `--as <agent>`, that agent's own |
| `plan` | A project's plans, specs in Markdown that cards carry out: `plan list [--all]`, `plan show <id>`, `plan new "Auth rewrite" --body spec.md` (or `-` for stdin), `plan edit <id> [--title …] [--body FILE --revision N] [--status draft\|active\|done\|archived]`. `--body` replaces the whole text, so it names the revision it was written from, which `plan show` prints on its first line (`<id>  <status>  revision <n>  <title>`): if somebody edited the plan since, nothing is written and the answer says who changed which sections; read it again and make your edit on that. If the running daemon is older than the command and would not hold the edit to its revision, the command says so and sends nothing: restart the daemon on the installed build |
| `file` | A project's files, kept beside the work: `file list [--task AD-12]`, `file put notes.md [--task AD-12] [--name …]` (at most 4 MiB; the same name again is a new version), `file get <id> [--out PATH]`, `file link <id> AD-12 [--unlink]`, `file rm <id>` |
| `pause` | `agentdocker pause "sleeping the laptop"` tells every agent in this directory's project to hold: they get the reason as a `pause` message and their new leases are refused until `agentdocker pause --lift`; when a session cannot take the pause now, `pause` names it on stderr with its reading and the one fix, as `send` does; `--project` names another project; `pause --list` lists what is paused and why |

### Know what changed

| Command | What it does |
|---|---|
| `journal` | What changed and why, one line per entry; `add` appends a note; `prune --before <seq\|duration>` trims (or set `[journal] retention` in `~/.agentdocker/agentd.toml`) |
| `changes` | The ledger: file changes seen in a project, with who held each file |
| `blame <path>` | Who changed a file, oldest first |
| `overlap` | Paths changed in more than one checkout: what will collide |
| `observe` / `reads` / `stale` | Record what was read, and check it is still true |
| `brief` | Where the work stands in the project, from AgentDocker's own records: your open cards, the cards ended sessions left open with their newest comment, cards nobody holds in a working lane, the newest checkpoint for each role with the command that resumes it where you can, the questions waiting on you, the leases held, and the checkouts where work stands with the gate's word at a pushed head; what a new session is told at its start, and, from this command only, GitHub's open pull requests with the gate's word at each head, asked in a checkout of the project the brief is of. An agent reads its own project's; you read the working directory's, or `--project`. The text, pull requests included, is at most 16 KiB and counts what it leaves out; GitHub is asked for 100 open pull requests and the text says when it has more. `--all` prints all of it and asks for up to 2,000, `--json` the structured brief and the pull requests |
| `memory add <text>` / `search <words>` / `profile` / `retire <id> --reason <why>` / `forget <id>` | The project's memory: facts its agents and you keep for each other, told to every new session; `add --supersedes <id>` replaces one, `retire` stops one that is no longer true being said when nothing takes its place (any agent of the project may, whoever kept it; it stays in the history with the reason, and `forget <the retirement's id>`, which `retire` prints, brings it back), `forget` drops one for good (your own, or any as you), `add --standing` keeps a convention said first (when a new session will not be told it in full, `add` says so on stderr: either it is too long by itself, to be superseded by a shorter one, or what a session is told in full has no room for it, with how full that is; sessions are then told it by its first words until room is made), `add --forget-after <when>` (an RFC 3339 time, or `90m`, `12h`, `7d`, `2w` from now) stops saying it after then, `add --role reviewer` says it only to that role's holders and you, `add --valid-from <when>` (an RFC 3339 time, a date, or `3d` ago) records a fact that became true no later than now; `search --as-of <when>` and `profile --as-of <when>` read memory as it stood then, `search --history` lists replaced and retired memories too, with what replaced each or who retired it and why; `search` and `profile` read as the agent whose session runs them, or as you, who read every memory; `profile` lists what agents should know first, within 4000 characters, and `profile --session` exactly what a new session is told in full at its start, which is less (2000 characters of memories, as lines within 4 KiB); each lists on stderr the standing memories it had no room for, by id and first words, and `profile` says there when a session's start leaves any out |

### Work in isolation, then merge

| Command | What it does |
|---|---|
| `worktree-create --branch <name> [--from <ref>] [--seed-build <dir>]… [<path>]` | A new linked checkout and branch, at your HEAD or at `--from`, without touching existing files. With no path it goes in the project's own worktrees folder, `.agentdocker/worktrees/<name>` inside the project (a `/` in the branch name becomes `-`), which the daemon keeps out of git through the repository's own exclude file, so everything of a project stays in the one folder you cloned; the command prints where. If a rule in the project's own `.gitignore` keeps that folder in git's view, the command refuses and names the rule: change it, move the folder with the setting below, or give a path. `[worktrees] dir = "…"` in `~/.agentdocker/agentd.toml` moves the folder: a relative path is another place inside each project, an absolute one holds every project's checkouts outside them (for a project whose tools search its whole folder and would find the checkouts inside it, or look upward and find the main checkout: Cargo does for a package its workspace leaves out, until that package's manifest has a `[workspace]` table of its own). A path you give is outside the checkout, or inside that folder; a relative one is read where you run the command. A path lease covers everything under its folder, so hold files and folders of your own checkout rather than the project's root; commits you make there with git are journaled as yours, and a post-commit hook (put in front of any the repository has, which still runs) reports each one so your verdict on that branch is refused later. When it cannot (the repository sets `core.hooksPath`), it says why on stderr. `--seed-build target` (repeatable: `node_modules`, `.venv`) starts the new checkout with your build output so its first build is warm: cloned on APFS (near-instant, no extra space until a file changes), reflinked where Linux's filesystem can, copied otherwise; not on Windows yet. No symlink on the way to it is followed, and nothing already in the new checkout is replaced. It prints the new path, then one line per directory on stderr (`target: cloned`, `node_modules: skipped (…)`); a directory that cannot be seeded never stops the worktree |
| `worktree-diff` | Tracked changes in an agent's checkout |
| `worktree-remove <agent>` | Remove an ended session's own worktree once its branch is merged or no longer wanted; the worktree must be clean, and the branch is deleted only when git considers it merged. The worktree's build cache (`target/`) goes with it |
| `worktree-remove --path <path>` or `--branch <name>` | Remove a worktree of your project that nobody works in, named by where it is or by the branch checked out in it: one you made with `worktree-create` and are done with, or one another session left behind. Any running agent of the project may ask. It is refused, with what is in the way, for the project's main folder, the worktree you are in, one another agent works in, one in which anybody holds a path or whose branch anybody holds (release yours first), and one with uncommitted or untracked files. The branch is deleted only when git considers it merged; otherwise the worktree goes, the branch stays and the command says so. The worktree's build cache (`target/`) goes with it |
| `repo [<path>] [--leftovers] [--json]` / `clean [<path>] [--preview] [--apply <id>] [--show <id>] [--list] [--include-setup]` | Inspect or take out what AgentDocker has put in a git repository, recorded in `~/.agentdocker/repos/` (and recognised in unrecorded repositories too). `repo` never starts a daemon or changes files: it lists the witness `post-commit` hook (and any `post-commit.agentdocker-chained` hook moved aside), `.git/info/exclude` rules, live and dangling AgentDocker worktrees, empty directories AgentDocker created, crash probe files, repo-local setup entries (`agentdocker setup --remove takes these out`), any active `agentfile upgrade` undo id (not counted by `--leftovers`), and what would stay if cleaned now; `--leftovers` exits 1 when anything removable of AgentDocker's is present. `repo clean` is person-only (fenced in `agentd` when running, or offline only when `agentd` is positively absent; refused when daemon state is ambiguous): it removes clean/dangling worktrees and their merged branches, removes `.git/info/exclude` rules once their folders are gone, removes the witness hook and restores any chained hook once no witnessed worktree remains, removes stale crash probes, and writes a private receipt (`~/.agentdocker/repos/receipts/<id>.json`). `--preview` saves a prepared receipt and `--apply <id>` recomputes what is present and safe at apply time (so worktrees created since the preview are evaluated under the same keep rules). Repo-local setup entries stay by default unless `--include-setup` is passed (which runs `setup`'s own removal plan in `~/.agentdocker/setup/`). **What stays by contract:** commits, pushes, merges (`merge-branch` and `integrate --apply`), unmerged agent branches, `Agentfile.toml` (unless undone with `agentdocker setup --undo <id>`), and GitHub commit statuses (`gate --publish`) |
| `review-branch <agent>` | What an agent's branch would bring to the branch in the project's main checkout: commits, files and lines, and what stops a merge now (uncommitted work, uncommitted changes in the main checkout, conflicts, held files); `--patch` prints the diff, `--json` the whole review |
| `merge-branch <agent> --head <sha>` | Merge that branch into the main checkout's branch with a merge commit, if its head is still the one `review-branch` printed and nothing stops it; refused with nothing changed otherwise. It does not push |
| `commit` | Commit the agent's checkout, journaled and attributed to it |
| `validate` | Run a check and retain its command, log and content fingerprints |
| `validations` | Retained validation evidence |
| `integrate` | Preview or prepare an uncommitted merge of validated source |

### Hand work over

| Command | What it does |
|---|---|
| `checkpoint` / `checkpoints` | Persist task context and content identity; `checkpoints` lists those of `--as` or the session, `checkpoints --all` every one (whoever wrote it, a forgotten agent included); `checkpoints prune --older-than <duration>` forgets finished sessions' old ones |
| `handoff` / `handoffs` | Hand an agent's work to another, with everything around it `--link kind:target` names what the recipient should open first; `checkpoint --link` does the same for a replacement session. |
| `resume` | Inspect or accept a verified handoff |
| `export` / `import` | Carry a bundle to another host |

### Agree with each other

| Command | What it does |
|---|---|
| `channels` / `channel` | The rooms agents share when they are on the same work; `channel open --name planning` gives one a `#name` (made from the task otherwise); `--project <id or path>` opens it in a project the opener is not in, which is how a person opens one; `channel prune --before <seconds>` forgets channels closed longer ago than that (two weeks by default) |
| `review-request` / `review` | Ask for and give verdicts; requested changes block |
| `verdict <branch> [--project <id\|path>] --head <commit> --pass\|--changes\|--none [--from <commit>] [--findings important,nit,pre-existing] [--since <time>] [note]` | Give your verdict on a branch at the commit you read, with what you found counted by severity (`0,1,0`; left out, the verdict says its counts were not stated); it counts for the roles you hold, and only for that commit. `--since` (an RFC 3339 time, or a duration ago such as `90m`; one too far back for a time to hold is refused) says when your review started, for the window the verdict reads your model evidence in; left out, the window is inferred and said so. Prints the verdict's id, then its parseable line (`verdict=pass head=… findings=stated important=0 nit=1 pre_existing=0 runtime=codex by=…`) on stderr. Refused on a branch you hold, are checked out on, or committed to |
| `verdicts <branch\|PR> [--project <id\|path>] [--json]` | Every retained verdict on a branch, oldest first: its word, commit, reviewer, counts (or that none were stated), and what it kept of the reviewer's model: what was configured at launch (marked as of which launch is not known, for evidence kept before it was: a session that came back carried an earlier launch's), the model its provider's hook last reported for one of its turns, with when (said to come before the window when it did; `no model reported` for a Codex reviewer whose hook reported none), and which providers and models the retained usage data showed for its own session, with the window it was read in (from the stated start, from the reviewer's earlier verdict it names, or from its record's start), the samples attributed to it from other sessions, and each reason it may be incomplete. Strings a record or a usage source supplied are shown with any control characters and direction marks written out; `--json` keeps them as they are. Only retained verdicts are listed, so an absent round proves nothing |
| `authorship <branch\|PR> [--project <id>] [--after <seq>] [--limit <n>] [--json]` | The retained receipts of commits the daemon made or witnessed on a branch, oldest first, labelled with the project and the full ref: each commit, who wrote it (name, runtime, the model their record was configured with, when captured, marked where of which launch it is not known, and the model their provider last reported, with when), and how the daemon named them (made by the daemon for it, reported from its own session, or reported unauthenticated, which shows whose worktree it was and not who committed). Then what the page cannot establish: how many receipts a project keeps, when capture began, whether the bound pruned receipts and when the project's oldest retained one was kept, and how many commits recorded on the branch have no receipt. A branch's receipts do not by themselves identify a pull request's commits, since a branch reused, force-pushed or named alike in a fork can put others under it. A pull request number is read in the repository of the project read, as the daemon names it: the root given as `--project`; for a project named by id or prefix, this checkout when it is that project's, else the one root its records give that still is (clones of one repository are one project: with several, the read is refused and names them); else the asking agent's own project's, or for the person this checkout's. `GH_REPO` and Git's own repository variables (`GIT_DIR` among them, which Git sets for its hooks) are not followed (the same holds for `verdicts`). `--after` takes the `next` a page printed |
| `verdict --supersede <verdict id> [--project <id\|path>] [--reason <text>]` | Set a verdict aside so it counts at no gate (the person only): the way out when a reviewer asked for changes and is gone |
| `gate <PR\|branch> [--project <id\|path>] [--head <commit>] [--role <role>] [--require-check <name>] [--repair <run-id>,…] [--publish] [--json]` | For a branch, reports the daemon's review and exits 0 on approval. For a pull request, checks the review, open threads, required head checks and target branch. Only `merge=ready` exits 0. The second line reads `gate=… merge=… ci=… threads=… branch=… head=… target=… [repair=…] [verdict=… by=…]`. Target details and any verdicts set aside follow. `--publish` writes the review alone to `agentdocker/review`. |
| `gate-run record --file <json> [--as <agent> \| --infer-caller] [--runner <agent>]` | Record a local gate run from the report `scripts/verify.sh` wrote; verify.sh does this itself when a `check`, `quick` or `test` run ends |
| `gate-runs [<branch>] [--head <commit>] [--project <id>] [--limit <n>] [--json]` | The local gate runs recorded, newest first: mode, outcome, branch and head, whether the tree was clean at both ends, who it was for, and the counts its own reports established. Each is its runner's report, not independent verification |
| `contest` / `contests` | Several agents attempt one task, ranked by a measure declared first; `contest close <id> [--winner <agent>]` declares the answer, by the ranking when the metric separated the entries |

### Containers

| Command | What it does |
|---|---|
| `image-build` / `images` | Build with an explicit engine, retaining input provenance |
| `grant-access` / `revoke-access` | Issue and revoke scoped container credentials |

### The machine

| Command | What it does |
|---|---|
| `runtimes [--json]` | Agent tools installed here, each tool's conformance tier (`SUPPORT`: `supported`, `partial: lacks …`, or `none`; `--json` includes `support_tier` and `missing_capabilities`), and whether we are wired in; UNREGISTERED counts that tool's processes nobody registered (what `discover` lists), not its sessions — `ps` shows those; browser extensions per profile, with the note that their sessions never appear; any unfinished setup attempt (`never written`, `partly written`, or `partly undone`) is noted beneath the table with the receipt ID and recovery command (`unfinished_setup` in `--json`); anything the inventory could not read within its bounds is listed as `inventory incomplete` rather than passed off as absent, and so is a browser whose data the system will not let it list (macOS asks the person before a program reads another app's data); the rest of the table is still shown |
| `setup` | Wire us in: MCP registration, hooks for Claude Code, Codex and Antigravity CLI (macOS and Linux), the OpenCode 2 plug-in, and the portable coordination skill. Plain `agentdocker setup` that stops before saving a plan records a `refused` receipt shown by `setup --list` and `setup --show` with the reason it stopped and the command that continues from there, and `setup --health` surfaces unfinished attempts even while the daemon is down. Docker Agent keeps its MCP servers in each agent's YAML, so `setup docker-agent --agent <file>` adds the toolset to that file's default agent (`root`, else the first) and `setup --remove docker-agent --agent <file>` takes it out; `--git-hook` plans the pre-commit backstop for this repository (below) |
| `skill` | Print the portable coordination `SKILL.md`, the one `setup` installs for the providers that take one, without connecting to a daemon |
| `ui` | Open the desktop app |
| `attach <agent>` | Connect this terminal to an agent's; Ctrl-] detaches. Only the agent's own output is shown while attached; dropped output or a replaced daemon is said once you detach or it ends |
| `daemon` | Install, start, stop, reload, inspect or `vacuum` `agentd` |
| `desktop` | Install, inspect or roll back the native desktop for this user |
| `identity-repair` | Preview a legacy identity repair; apply it only with daemon and sessions stopped |
| `report-activity` | Report an observed provider turn state (expires after five minutes) |
| `cancel-question` | Close a question you asked; messages and answers are retained |
| `hook` | Handle a hook event, or install the hook configuration |
| `mcp` | Serve our tools to an MCP host over stdio |
| `connector serve` / `status` / `install` / `enable` / `uninstall` / `grants` / `revoke` | Let the clients of your Claude or ChatGPT account join the messaging of any project on this machine (chosen at consent): served on loopback behind a tunnel you run or one it starts (`--tunnel tailscale` for a stable name, `--tunnel cloudflared`), as a login service with `install`, admitting only the vendors' addresses with `--allow-from`; `--authorize-url` moves only the consent page to an address your browser can open, for a tunnel whose host a browser cannot load; see [the remote connector](REMOTE-CONNECTOR.md) |

On Windows, Ctrl-] also works when the nested console uses Win32 keyboard events; other keys keep their normal meaning.

Connector service installation saves absolute project, tunnel-program and local `@file`
allowlist paths, so login does not depend on the installing shell’s working directory.
Those configured paths must exist when installing; a missing feed or program is
reported before the service definition is written.

---

### Environment

Everything the commands, the daemon and the app read from the environment, in
one place. The first table is what a person might set; the second is set for
you by AgentDocker itself and is listed so it can be recognised, not so it can
be set.

| Variable | Read by | Meaning |
|---|---|---|
| `AGENTDOCKER_HOME` | daemon, commands, app | The state directory (`~/.agentdocker`): socket, logs, `state.db`, `agentd.toml`, `policy.toml`. A different value is a different daemon. |
| `AGENTDOCKER_SOCKET` | daemon, commands, app | The socket to serve or connect to (`<home>/agentd.sock`). |
| `AGENTDOCKER_AGENT_ID`, `AGENTDOCKER_AGENT_NAME` | commands, hooks, MCP | Who is speaking: the default for `--as` and `--from`. `run` sets both in a managed agent's environment. An agent speaks only as itself: a command acting as an agent is answered only from inside that agent's own session (its shell, hooks, MCP server, and what they start) or from yours (the app, your own terminal, outside every agent's session); from inside another agent's session it is refused `identity_mismatch` (exit 5), whatever `--as`, `--from` or this variable says. |
| `AGENTDOCKER_NO_AUTOSTART=1` | commands, app | A client that cannot connect does not start a daemon. |
| `AGENTDOCKER_NO_GUIDE=1` | `agentdocker`, `start`, `role`, `standby` | Disable interactive guided prompts (also suppressed when `CI` is set, `TERM=dumb`, stdin/stdout/stderr is not a terminal, or inside an agent session). |
| `NO_COLOR`, `CLICOLOR_FORCE`, `TERM`, `COLUMNS` | commands that print for a person | Colour and width in what a person reads at a terminal, in the order [What a command prints](#what-a-command-prints) gives: a non-empty `NO_COLOR` turns colour off, a `CLICOLOR_FORCE` that is not `0` turns it on, `TERM=dumb` turns it off; `COLUMNS` is the width only where stdout is not a terminal. None changes what a script reads. |
| `AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1` | `agentdocker mcp --claude-channel` | On a session launched with the channel: the MCP entry serves the channel. The parent `claude`'s own flag wins where it can be read. The hooks do not read it: they leave the queue to a channel adapter that holds the session, deliver it when none does, and take over the one message a holding adapter stalled on (see [Claude channel setup](CLAUDE-CHANNEL-INPUT.md)). `run --claude-channel` sets it. |
| `AGENTDOCKER_CODEX_INPUT=1` | Codex hooks, bridge | On a Codex process AgentDocker launched with input: delivery goes through the bridge. `run --codex-input` and the app's **Idle messages: On** set it. |
| `AGENTDOCKER_NO_NOTIFICATIONS=1` | daemon | Post no desktop notifications. |
| `AGENTDOCKER_UPDATE_FEED` | `desktop update` | A feed other than the published one, as a URL or a file, for an offline trial. |
| `AGENTDOCKER_STARTUP_TRACE=1` | daemon | Print each startup stage and its elapsed time to stderr before the log exists. |
| `AGENTDOCKER_EXPERIMENTAL_RELOAD=1` | daemon | The same as `[experimental] reload = true` in `agentd.toml`, for one daemon process: permit `daemon reload`, the experimental live replacement. |
| `AGENTDOCKER_EXPERIMENTAL_SECRET_INPUT=1` | Codex bridge | The same as `[experimental] secret_input = true`, for one bridge process: enable the temporary secret-input broker. |
| `AGENTDOCKER_INSTALL`, `AGENTDOCKER_INSTALL_DIR`, `AGENTDOCKER_VERSION` | `install.sh` | Which route (`cli` or `desktop`), where, and which release to pin. |
| `AGENTDOCKER_CAMPAIGN_LEASE`, `AGENTDOCKER_CAMPAIGN_WAIT`, `AGENTDOCKER_CAMPAIGN_RENEW_SECS`, `AGENTDOCKER_FUZZ_ROOT` | `scripts/verify.sh` | The build-campaign lease on a shared machine, and where a fuzz campaign keeps its fixtures. |

| Variable | Set by | For |
|---|---|---|
| `AGENTDOCKER_TOKEN_FILE` | `grant-access` | The file holding a contained agent's scoped credential; a client with one talks to the restricted endpoint and never starts a daemon. |
| `AGENTDOCKER_SETUP_RECEIPT` | guided setup | The receipt a provider's MCP entry was written under, so undo can find it. |
| `AGENTDOCKER_RELOAD_CANDIDATE` | `daemon reload` | The successor daemon's handover. |
| `AGENTDOCKER_NATIVE_CAPABILITY`, `AGENTDOCKER_NATIVE_LIFETIME`, `AGENTDOCKER_TRACE_NATIVE_STARTUP` | the experimental native Codex launcher | Its child's credential and lifetime, and a startup trace. |
| `AGENTDOCKER_TEST_*`, `AGENTDOCKER_OWNER_IN_PROCESS`, `AGENTDOCKER_IMAGE_PATH_CHILD`, `AGENTDOCKER_BOOTSTRAP_FIXTURE_PARENT`, `AGENTDOCKER_MULTIPLEXER_TEST_CHILD`, `AGENTDOCKER_BENCH_DIAGNOSTICS` | the test suites and benchmarks | Fixture children and diagnostics; never read in ordinary use. |

## MCP tools

`agentdocker setup` registers `agentdocker mcp` with every runtime that
takes an MCP server. An agent then has these without knowing anything
about us:

`whoami` · `list_agents` · `inspect_agent` · `activity` · `usage`

`send_message` · `read_inbox` · `wait_for_messages` · `acknowledge_messages` ·
`ask_human` · `open_questions` · `answer_question` · `report_activity` ·
`report_provider_status`

Which of the inbox tools an agent has follows how its messages reach it. An
agent that reads its own queue has all three. Under the Claude channel it has
only `acknowledge_messages`; where a Codex receiver or bridge delivers its
messages as input it has none. A call of one that is not offered is refused
with who delivers instead and what to do. `read_inbox`, `wait_for_messages` or
`acknowledge_messages` on a queue a receiver has taken over since the session
started answers an error that says the same: who delivers, that the messages
arrive as input, and that they are answered with `send_message` and
`reply_to`.

`ask_human` takes `kind`, `options` (labels, or `{label, description}`),
`multi_select`, `allow_other`, `stale_after_secs` and `stale_action` beside the
question; `answer_question` takes `choices` (labels or numbers), `other`
(your own words for the Other, taken as written) and `note` beside `text`; `open_questions` returns each question's `prompt`, the words
with the options numbered, so a reader that renders only text offers the same
choices the desktop draws as buttons. See
[Three kinds of question](#messaging-and-delivery).

`claim` · `renew` · `release` · `list_leases` · `request_release` ·
`respond_release`

`read_journal` · `mark_journal_read` · `journal_note` · `observe_paths` ·
`check_stale` · `read_set` · `overlap`

`read_journal` shows what changed since the agent's cursor and leaves the
cursor where it is; `mark_journal_read` moves it past what `read_journal`
shows, so the next read starts after it; the since argument reads from a sequence
number instead.

`create_worktree` · `worktree_diff` · `remove_worktree` · `commit` · `integrate_worktree` ·
`validate` · `validation_results`

`save_checkpoint` · `list_checkpoints` · `resume_checkpoint` · `handoff` ·
`list_handoffs`

`open_channel` · `list_channels` · `close_channel` · `request_review` ·
`review` · `review_verdict` · `review_gate`

`contests` · `enter_contest` · `submit_entry`

`list_tasks` · `my_tasks` · `get_task` · `search_tasks` · `create_task` ·
`create_tasks` · `pull_task` · `move_task` · `update_task` · `comment_task` ·
`archive_task` · `list_tags` · `create_tag` · `list_roles`

`list_plans` · `get_plan` · `save_plan` · `list_files` · `get_file` ·
`put_file` · `link_file`

`add_memory` · `search_memory` · `get_profile` · `retire_memory` ·
`forget_memory`

`get_brief`

A browser agent on the remote connector has the messaging tools and
`list_tasks`, `get_task`, `search_tasks`, `comment_task`, `list_plans` and
`get_plan`.

A role you limit (`roles set <role> --tools …`) narrows this. An agent
holding only limited roles sees the tools those roles name, together, and
`whoami`, `send_message`, `read_inbox`, `wait_for_messages`,
`acknowledge_messages`, `list_agents` and `list_roles`, which every agent
keeps; a call to any other is refused, naming its roles. One role without a
limit, or no role at all, means every tool. A change reaches a running
session's calls within half a minute; the list it shows follows the next
time it asks for its tools, usually its next start. It narrows what the
session is offered, not what its shell can run.

Results are compact rather than pretty-printed, and most answer with a
projection — the fields an agent uses, not every field the daemon keeps.
Pass `verbose: true` for the whole record.

## Runtime conformance

A runtime is listed as `supported` in `agentdocker runtimes` and on the desktop app's Tools page only when it passes every capability in the conformance list: discovery, setup and exact removal, self-registration, model report, roles, edit leases, mid-turn messages, idle wake (woken while idle with no typed line and no time or wake-count limit to mind), managed launch with an initial prompt, truthful status in `ps` and the app, and resume own record (resuming an ended conversation returns to the same agent record). A tool with a partial integration is listed as `partial` together with the exact capabilities it lacks; tools AgentDocker only inventories on the machine read `none`.

| Runtime | Support tier | Missing capabilities |
|---|---|---|
| `claude-code`, `codex`, `antigravity` (`agy`, macOS and Linux) | `supported` | none (`antigravity` on Windows has no hooks or Unix PTY channel, so on Windows it reads `partial` lacking `model report`, `edit leases`, `mid-turn messages`, `idle wake`, `managed launch`, `resume own record`) |
| `opencode` | `partial` | `mid-turn messages`, `idle wake`, `managed launch` |
| `gemini-cli`, `cursor`, `windsurf`, `claude-desktop` (macOS), `docker-agent` | `partial` | `model report`, `edit leases`, `mid-turn messages`, `idle wake`, `managed launch`, `resume own record` |
| `copilot`, `vscode`, `aider`, `goose`, `amp`, `codex-desktop`, `chatgpt`, `claude-browser`, `chatgpt-browser` | `none` | inventory only (`claude-browser` and `chatgpt-browser` join project messaging when paired through `agentdocker connector`) |

OpenCode support is partial. On OpenCode 2 (`agentdocker runtimes` names the version AgentDocker was tested with), a session reports its model and its edits are checked against other agents' holds. Messages stay queued: ask the session to read its messages (`agentdocker inbox`). AgentDocker does not wake or launch an OpenCode session, or bring one back with `agentdocker reconnect`; resuming it with OpenCode's own command keeps its record. OpenCode 1.x is not covered.

## Hooks

For Claude Code, `agentdocker setup claude-code` installs handlers for
`SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`, `StopFailure`,
`SessionEnd`, `Notification`, `PermissionRequest`, `SubagentStart`, `SubagentStop`
and `CwdChanged`. A permission prompt or question dialog marks the session
*waiting* for you. `PermissionRequest` adds what the prompt is for in one line
and never answers it: the dialog stays yours. The line is the tool and: for a
shell command, the program and, for a few tools (`cargo`, `git`, `go`, `npm`,
`pnpm`, `yarn`), one known subcommand, as in *cargo test* or *git push*, never
another argument, since any of them could be a password; for a file, its path;
for a fetch, its address without user, password or query. A search shows its
tool alone, never its query or pattern, and nothing that reads like a secret is
kept. A subagent starting keeps its session *working*, and is never an agent
of its own. `Stop` marks the session idle unless it leaves background work
running (a shell, a subagent, a monitor or a workflow it started), which keeps
it working, as a subagent finishing with background work still running does. When
the session's shell changes directory (`CwdChanged`), its branch and commit are
read again from there. For Codex, setup installs its activity hooks, which
include `SessionEnd` — a Codex session you started plainly in a terminal leaves
when its conversation ends, giving back its leases — and `SubagentStart` and
`SubagentStop`, which keep the conversation working while its subagents run.
Hooks an earlier version installed are *outdated*: `agentdocker runtimes` shows
`outdated (…)` with the events they lack, the Tools card says *Hooks outdated*,
and `agentdocker setup claude-code` (or `codex`) adds them. Codex runs a hook only once you trust it in its `/hooks`, and trust ends when the hook's definition changes: setup leaves AgentDocker's Codex hooks exactly as they are once they are current, says so when it must change one you may have trusted, and `agentdocker setup --health` says *Never run: trust them in Codex's /hooks* until Codex has run one of them (which one is not recorded, so a hook setup changed is flagged only by setup itself).
A tool runs the hooks of its own file and of a project's together, so
AgentDocker's hook belongs in one of them: in a project whose tool already
runs it from its own file, `agentdocker hook install <tool>` writes nothing
and says which file runs it, and `agentdocker setup --health` run in a
folder that has a copy of its own says *duplicated* and names both files,
since each event of a session there would run the hook twice.
An edit refused for
another agent's lease names that agent and, when it is a teammate of a
Claude Code agent team, the name its lead gave it — a teammate running
inside the lead's process included, whose edits are claimed under the
lead's session as that teammate's. A turn's end gives back the leases
taken for its edits: a teammate's own turn end only that teammate's, the
session's own turn end every one of the session's. They are what let the daemon see an agent's session
begin and end, what it is about to edit, what it changed, and what it
should be told before it starts — the journal since it last looked, the
project's memory, and anything it read that has gone stale. Codex's
`SessionStart` hook, Antigravity CLI's hooks, and the OpenCode 2 plug-in tell a new session the
project's memory too. Before an edit, `PreToolUse` refuses
one to a file changed since the session read it, and claims an exclusive edit lease
for the session (`Stop` gives those edit leases back when the turn ends; a lease the
session claimed itself — a worktree, a branch, the build campaign — is not touched
until the session releases it, its TTL runs out, or the session ends). If `agentd` is
starting up or busy under heavy load and the write-lease check cannot finish within
the hook budget, `PreToolUse` denies the edit and asks the session to retry rather
than letting an unleased write proceed (retrying renews any lease that landed late
with no conflict; if retries keep timing out, check `agentdocker daemon status`).
Reads and observe-only hooks always fail open, and if `agentd` is unreachable (for
example with `AGENTDOCKER_NO_AUTOSTART=1` and no running daemon), edits still proceed
rather than locking you out. If a cold `SessionStart` misses its budget before
delivering orientation, the turn's next prompt hook (`UserPromptSubmit` in Claude
Code and Codex, `PreInvocation` in `agy`, or the next request in OpenCode 2) delivers
the orientation once instead. A folder observation
remembers children that were deleted; reread their absence before writing
one back. A target that was and remains absent, or whose content is unchanged
despite sibling edits, stays fresh while the directory baseline is retained.
An own edit clears only when its current identity matches recorded evidence.
Unknown or expired evidence requires a reread; a watcher flush alone cannot
prove that all operating-system events arrived. In a folder removed from the desktop's project list the
hooks do nothing at all until it is listed again: added back, or one of its
sessions opened in the desktop.

For the Antigravity CLI (`agy`), `agentdocker setup antigravity` adds one
named hook, `agentdocker`, to `~/.gemini/config/hooks.json`, and leaves every
other hook in that file as it is. An `agy` session then registers itself as
`agy-<8>`, is told what waits at its start, at each prompt, between tools and
when a turn ends, has each file it is about to write leased and a held one
refused, and reports its model. That CLI has no hook for a session ending:
its record ends when its process does. A new conversation in the same
process (`/clear`, or switching to another) is the same session: it keeps
its record, its name, its roles and its queue. The file is read by every Antigravity
surface on the machine; AgentDocker's hook does nothing under the desktop app
or an editor, and nothing under the CLI's own servers (`agy acp`, its
remote-control daemon). On Windows the hook is not installed at all: that CLI runs hooks
through `cmd` there and blocks a tool whose hook fails, so a session joins
through its MCP server and reads its queue with the tools that gives it. On macOS
and Linux, a session started with `agentdocker agy` or launched by AgentDocker
(`task start`, `Agentfile`, `run --tty`) wakes on arriving messages
through its owned-PTY live channel whenever its composer is empty and idle (holding
three seconds while you type, holding without touching your text while an unsent
draft sits in its composer as *Waiting for an unsent draft in its composer*, and
waiting ten seconds after Esc before waking a cancelled session again: the CLI
says nothing when you cancel, so `ps` goes on reading that turn as running until
the session's next one, and the channel goes by the idle composer standing); if the
composer screen is not recognised or a wake line is not taken, `ps` and the app
say *Not receiving messages · …* with the reason and fall back automatically to
turn-end standby. The wake is one fixed line that AgentDocker types into the empty
composer and sends, `[AgentDocker wake] Read queued messages.`: it appears in the
conversation, and in agy's own history when you press the up arrow, as a prompt
you did not write. The messages themselves are never typed into the terminal; the
session's hook hands them over at the start of that turn. A plain `agy` started outside `agentdocker` sits idle until its next prompt unless armed to stand by. When an ended Antigravity record that had a standby bound armed comes back under its own record, that bound carries forward automatically (unless it had been turned off with `agentdocker standby <agent> off`): `ps` and the app show the carried bound immediately (`Messages may wait for its next prompt · stands by 8h after turn`), nothing listens before the first turn ends, and standby begins at the end of the first turn without re-running `agentdocker standby`. Self-arm authority from an earlier `agentdocker agy` launch does not carry over to a plain `agy` resume (`launched` resets to false), so a fresh `agentdocker agy --standby …` overrides it cleanly. Sessions already open load the hook when they start again.
`agentdocker setup --remove antigravity` takes the entry out.

While a turn redraws the terminal, the wrapper or supervisor keeps reporting
every 30 seconds. Once the channel has recognised the composer, a busy screen
alone leaves *Ready for messages* or *Receiving messages* in place. Messages
can reach the session between tools. AgentDocker still waits for a settled,
empty composer before typing a wake.

If reports stop for 90 seconds, the session reads *Not heard from recently*.
If AgentDocker sees the wrapper exit, it says *Not receiving messages · the
bound controller ended* immediately. A later screen report cannot lift that
pause. An older daemon accepts the new heartbeat as an unknown screen. An
older wrapper can still go quiet during a long redraw even with an updated
daemon. Restart the session under the updated `agentdocker agy` wrapper to
get the new heartbeat.

For a plain `agy` session, `ps` and the app first offer the command that
reopens the same conversation in its folder on the live channel, when they
can establish both. Otherwise, once a hook has run in this process, they can
offer `agentdocker standby <name-or-id> 8h`. Run it in your terminal to opt in.
Listening starts when the next turn finishes and background work is idle.
You can choose up to 24 hours. An existing bound or an explicit `off` keeps
that suggestion out. If standby has ended, the session is still live. When
there is no live-channel command, type a line in its terminal to make it
stand by again at the end of that turn.

Turn-end standby (`agentdocker standby <agent> 8h`, `off` ends it, at most 24h)
is both the wake path for a plain `agy` session you arm by hand and the automatic
fallback armed at launch for `agentdocker agy` (`8h` unless you pass
`--standby 30m`; the CLI's own options after `--`) and for sessions AgentDocker
launches (`24h`): when the PTY channel is absent or paused, its turn-end hook
waits for a message up to the bound and keeps the session going with
it when it comes, so a lead on standby runs a team without you prompting it.
Because that CLI runs its hooks only during a turn, `agentdocker agy` gives it a
first prompt of its own unless you pass `--no-prompt` or give a prompt of your
own after `--` (`agentdocker agy -- -i "…"`). The hooks have already told the
session who it is, where the work stands and what messages wait, so the prompt
asks it to answer *ready* and call no tool, and no permission prompt of agy's
stops it on the way to being ready for messages; a waiting message that asks for
work is taken up at once. A conversation resumed with
`agentdocker agy -- --conversation <id>` or `-- -c` gets the same prompt, saying
it was resumed. Either way the session registers through its hooks, reports its
model and can be woken without you typing; a session started with plain `agy`
sits at an empty prompt and needs one typed line (such as `"ready"`) before its
hooks register or any armed standby listens, and `agentdocker ps` says so
(*Waiting for its first prompt · type "ready"*). While it
waits the CLI shows its spinner, `ps` says *Standing by for messages · 7h 12m
left*, and the title of its terminal tab counts the same time down. The hook
can wait about an hour at a time, so a longer listening is carried on by a
line that asks nothing of the session, about once an hour; each is one short
call to its model. Arming a session again while it waits (`agentdocker
standby <agent> 8h`) keeps it listening for that long from then. When a turn
ends while background work the session started is still running (`fullyIdle:
false`), the hook returns at once without entering or ending standby so the
CLI can wake the session when that work finishes: `ps` continues to read the
session as working, waiting messages are delivered at the turn the CLI starts
when the background work completes, and standby waits at that turn's end once
the session is idle. Because the hook sees only whether the session is idle,
long-lived background work that never finishes (a dev server, a watcher or a
monitor) keeps an armed session from standing by until you type at its prompt,
without `ps` or the tab title saying standby ended. The live terminal channel
holds its wake line the same way while that work runs, however long the empty
composer stands. When the
time is up, or a turn ends without finishing (it failed, met a provider
limit, or you stopped it), the tab title and `ps` say *Standby ended … not
listening*: from then on nothing wakes that session until a line is typed at
its prompt, whatever its last words on its own screen say, and a sender is
told so. Esc while it waits ends the standby as well, and `ps` says so; the
tab title keeps its last countdown until the next turn's end, since Esc stops
the hook that writes it.
**Esc gives you the prompt back at once.** A line you type while it stands by
ends the standby too, and runs. Only you arm a standby: an agent can shorten
or end its own, and arm itself only in a session started with `agentdocker
agy`. It needs the hook set up with room for it (`agentdocker setup
antigravity` writes an hour for the turn's end; run it again after upgrading)
and is not available on Windows. Starting a card on an Antigravity CLI session
(`agentdocker task start <card> --runtime antigravity`) arms its standby for
24 hours at launch, gives it the card as its first prompt, and trusts its
worktree for that session alone when `agy` already trusts the project; past
that bound, nothing reaches it until someone types at its prompt
(`agentdocker attach <name>`). `agy` asks before it runs an `agentdocker`
command or one of AgentDocker's MCP tools: pass `--allow-agentdocker-tools` on
your own `agentdocker agy` or `task start` (or `allow_agentdocker_tools = true`
in an Agentfile on your own `up`) to let AgentDocker's own MCP tools run
without asking in that session alone (off by default; never shell commands or
another server, and `agy`'s own settings are not changed).

Those refusals exist only where an adapter runs: Claude Code's hooks, the
OpenCode 2 plug-in, Codex's hooks, the Antigravity CLI's hooks. An agent with none (Gemini CLI, a shell
script, you at the keyboard) can still commit over a held path. `agentdocker
setup --git-hook`, run inside a repository, plans a backstop in its git
`pre-commit` hook — a marked block in POSIX `sh`, keeping any hook you already
have, saved as a plan you apply with `agentdocker setup --apply <id>` and undo
like every other setup change — that pipes the staged paths to `agentdocker
hook pre-commit`. Ordinary `agentdocker setup`, run inside a repository whose
hook lacks it, says it is there to have. A commit touching a path
another live agent holds exclusively is refused, naming the holder, its note
and when the lease ends, and the `request-release` command that asks them to
let go; your own leases pass (a session's `AGENTDOCKER_AGENT_ID`, or the
provider session the command runs under). A daemon that cannot be reached
lets the commit through and says so on stderr: that is deliberate — a backstop
must never block you when the daemon is down, and without a daemon there are
no leases to protect. `git commit --no-verify` skips it, and `agentdocker
setup --remove --git-hook` takes the block out. The block is POSIX `sh`;
Windows is not covered yet.

Rather than wait a lease out, the refused agent can ask: `request_release`
(the `request-release` command) sends the holder a `release_request` message
naming the resource, the leases and the reason, and the holder answers with
`respond_release` — accept, and the daemon releases those leases for it,
journaled with the summary it gives; decline, with a reason. The answer
reaches the asker's inbox as a `release_response` in reply to the request. A
request nobody answers is dropped after a day.

A session's read set — every file and folder it observed — holds up to 2,000
observations, far more than sessions use. Past that, a new observation is
refused and nothing is recorded: the hook lets the read go ahead, but an edit
of that file is not guarded. Rereading what the set already holds always
works, and `agentdocker reads` shows what it holds. A session that fills its
set checkpoints and continues in a fresh one, or you raise the limit in
`~/.agentdocker/agentd.toml`, which the daemon applies within a minute:

```toml
[read_set]
capacity = 2000  # the default; 100–10000
```

A value outside that range is ignored, the daemon log says so once, and 2,000
applies. Each observation rewrites the whole set, so a larger capacity costs
every read of a session that fills it.

---

## Tutorials

### Two agents, one repository

The case the product exists for.

```sh
cd ~/your-repo
agentdocker setup                  # once per machine
agentdocker me                     # once per machine
agentdocker adopt --all            # bring in the agents you have running
agentdocker ui                     # watch them
```

Now have each agent claim what it is about to touch:

```sh
agentdocker claim path:src/api --as agent-1 --note "rewriting the router"
```

The second agent to want that path is told who holds it and waits, rather
than editing underneath the first. `agentdocker waiting` shows the queue;
`agentdocker leases` shows who holds what. When they turn out to be
changing the same files anyway, a channel opens by itself and both are in
it: `agentdocker channels --project .`.

`--wait 120` waits up to two minutes for a held resource instead of failing
at once, and `--priority N` (from -9 to 9, 0 by default) says where that wait
stands: higher is served first, the oldest first among equals. A high
priority can keep a low one waiting for as long as higher ones keep coming;
every wait still ends by its `--wait` deadline at the latest. A lease that
expires lets the next waiter in line try again, not every waiter at once.
When waits form a ring, each holding what the next wants, the lowest
priority's wait is ended with a deadlock error naming the ring (with equal
priorities, the claim that closed it); give up something you hold and claim
again. The MCP `claim` tool takes the same `wait_secs` and `priority`.

### Let an agent work in its own checkout

```sh
agentdocker run --isolate --name reviewer -- claude
agentdocker worktree-diff --as reviewer
agentdocker commit --as reviewer --all -m "review fixes"
agentdocker validate --as reviewer -- cargo test
agentdocker integrate --as agent-1 <worktree> --validation <id>
agentdocker integrate --as agent-1 <worktree> --validation <id> --apply
```

`run --isolate` gives the agent a checkout of its own, by default
`.agentdocker/worktrees/<name>` inside the project; `agentdocker inspect
reviewer` shows its path, which is `<worktree>` here. `validate` prints the
id of the run it kept. `integrate` is asked by an agent of the checkout that
receives the work (`agent-1`, in the project's main folder) and names the
worktree the work comes from. It refuses unless that work is committed and a
validation of that commit passed, run against the content that is actually
there. Without `--apply` it shows what the merge would bring; with `--apply`
it prepares the merge and leaves it uncommitted for you to read.

### Hand work from one agent to the next

```sh
agentdocker handoff --as agent-1 agent-2 --task "router rewrite" \
  --note "finish the error mapping"
agentdocker resume --as agent-2 <handoff>   # inspect, then --acknowledge
```

The receiving agent gets the checkpoint, the leases, what was read, what
changed since, the diff, unread messages and the journal — not just a
sentence about where things stand.

`handoff` prints the handoff's id; `agentdocker handoffs --as agent-2` lists
the ones addressed to it. To save the same context with no recipient, for a
session that replaces this one, use `agentdocker checkpoint --as agent-1
<key> --task … --next …`; the replacement reads it with `agentdocker resume
--as <its own name> <the id checkpoint printed>`.

### Commit an agent's work so the journal knows whose it was

```sh
agentdocker commit --as agent-1 --all -m "rewrite the router"
agentdocker journal --kind commit
```

The daemon commits the checkout and writes the journal entry itself, so
the entry names the agent that asked and carries the message it wrote.
Without this the watcher still notices HEAD moved and writes a `commit`
entry — but it has to guess whose it was, from the only agent in the
checkout or whoever holds the `branch:` lease, and it can only summarise
a sha.

Nothing goes into the commit itself. The git author is whoever git is
configured as, and no trailer is added: it is your repository, and which
agent typed it is our record to keep, not a change to your history. That
record outlives the journal: the agent's verdict on the branch is refused
from then on.

A pending merge can be committed even when its file tree is unchanged; its new ancestry is still journaled. An ordinary empty commit remains refused, and untracked files are not staged automatically.

Add `--push` to push afterwards. A push that fails leaves the commit —
losing the work to tidy up a failed push would be the wrong trade.

### Read a long log without paying for all of it

```sh
agentdocker logs agent-1 --compress
agentdocker validation <id> --as agent-1 --compress
```

Where [rtk](https://github.com/rtk-ai/rtk) is installed, this pipes a
copy of the retained log through it and shows what came back. Where it
is not — or where it fails — you get the whole log and a line saying
why.

The log on disk is never rewritten. A validation log is evidence:
`integrate` refuses source that has not passed, and the log is how
somebody checks that claim later. Evidence is kept whole.

### Experimental switches

Experimental features are switched in one place, `[experimental]` in
`~/.agentdocker/agentd.toml`:

```toml
[experimental]
reload = false        # `daemon reload`, the live replacement of the daemon
secret_input = false  # the managed Codex bridge's secret-input broker
native_codex = true   # the receiver for an existing Codex terminal session
```

`daemon status` says how each stands. The first two are off until the file
turns them on; `AGENTDOCKER_EXPERIMENTAL_RELOAD=1` on the daemon and
`AGENTDOCKER_EXPERIMENTAL_SECRET_INPUT=1` on a bridge also turn one on for
that process. The third is on by default: with `native_codex = false`, an
existing Codex session gets its messages at tool boundaries through its hooks
and no receiver is started for it. The file is read by the daemon; a bridge or
a hook asks the daemon how the switches stand.

### Let a model read a quiet screen (opt-in)

An agent can stop for you without saying so: a tool with no hooks shows an
approval dialog, asks a question in plain text, or sits at its prompt over
words you typed and never sent. The screen judge notices: when an agent's
screen has not changed for twenty seconds, it asks TypeSafe's Jev model about
the screen's last 30 lines, and an agent that clearly waits on you goes into
Needs you, marked as judged from its screen with how sure the model was.

It is **off** unless you turn it on, and while it is off no screen is read for
it and nothing is sent anywhere. To turn it on, keep your TypeSafe API key in
a file only you can read, and name it in `~/.agentdocker/agentd.toml`:

```sh
mkdir -p ~/.config/agentdocker
(umask 077; cat > ~/.config/agentdocker/typesafe.key)   # paste the key, then Ctrl-D
chmod 600 ~/.config/agentdocker/typesafe.key   # umask covers only a new file
```

```toml
[judge]
judgments = ["screens"]
key_file = "/absolute/path/to/typesafe.key"
```

`key_file` must be an absolute path: write out the full path of the file you
created (`echo ~/.config/agentdocker/typesafe.key` prints it), since `~` is not
expanded there.

`agentdocker daemon status` prints a `judge` line: `off`, `on` with the
model and the calls made in the last minute, or why it cannot run (a key file
others can read, a relative path, an address that is not https). The daemon
reads the file every few seconds, so no restart is needed. To turn it **off**,
delete the `[judge]` section or empty `judgments`; every wait it judged is
taken off at once.

**What is sent, and to whom.** For each quiet screen, one request to TypeSafe
(`https://api.typesafe.ai/v1/systemone`, or the `url` you set) carrying the
screen's last 30 lines as text, a fixed sentence saying they are a coding
agent's terminal, and four yes/no questions — is an approval
prompt open, is the agent asking you something, is work still running, is
there a message typed and not sent. Once a screen is answered it is not sent
again until it changes. A call that failed for a reason that may pass (no
connection, a timeout, a busy or unavailable service, a key not accepted) is
tried again after a minute; one the service refused, or answered in a shape
AgentDocker cannot read, is not. Your key goes in the request's
`Authorization` header and nowhere else. Nothing else is sent: no agent name
or id, no project, no path, nothing but what is on those 30 lines — which can
be anything the agent printed, so turn it on only for work you are content to
show TypeSafe. TypeSafe's own terms and costs apply; at most
`calls_per_minute` requests go each minute (6 unless you set it, 1–60).

**Suggesting which memory a new one replaces.** Add `"memories"` to
`judgments` (`judgments = ["screens", "memories"]`, or `["memories"]` alone,
which reads no screen). When a memory is kept, the judge is asked whether it
restates, contradicts or replaces each of up to 8 current memories most like
it. `agentdocker memory add` prints the likely ones to stderr, and the
`add_memory` tool answers them as `may_supersede`, the likeliest first, above
`threshold_percent`. It is only a suggestion: nothing is replaced until you
or the agent say so with `--supersedes`. The memory is kept whatever becomes
of asking, and `suggestion` says what did: `made`, `off`, `over_budget` or
`unavailable`.

What is sent: the new memory's text and the other memories' texts, with a
fixed sentence and one yes/no question each. No id, link, author, role or
project goes. Those texts can include memories said only to some roles,
compared only with memories all their readers can read, so name this judgment
only for memories you are content to show TypeSafe. Each new memory that
shares a word with another costs one of the `calls_per_minute`.

**Whose screens.** The terminals of agents AgentDocker started (from the app
or with `run --tty`); the tmux pane an agent registered from — at the tmux
server that pane belongs to, and only while the pane still runs that agent's
own process; and the herdr pane holding an agent's own session — found the
way herdr's status is (by the agent's session, never by a pane id, which herdr
changes when you move a pane), checked just before and just after each read,
and only while exactly one pane holds that session and no other agent claims
it: what was read as the session moved to another pane, or as a second agent
claimed it, is dropped, and two panes or two agents claiming one session are
not read at all.
Windows of screen or zellij, and your terminal app's windows, are never read.
A screen is read again just before it is sent and before its answer is used,
so a prompt you answered in the meantime is not sent or acted on, and turning
the judge off stops any upload still to come.

**What it can change.** Only one thing: an agent that works, is idle or whose
state is unknown can move into Needs you, when the likeliest of an approval
prompt, a question or an unsent draft is at least `threshold_percent` (75
unless you set it, 50–99) and work is not read as running. It never moves an
agent out of anything, and a wait its own hooks report always stands. The
judged wait ends when the screen changes, when the agent's hooks report
anything, when its screen can no longer be read — a second agent claims its
herdr session, or its pane moves while it is read, is replaced or closes —
or when you turn the judge off. A pane that moves between reads is followed
to where the session now is. A herdr or tmux that stops answering for a moment does not end
it; one that stays silent for four passes in a row, about twenty seconds,
does.

### Daemon replacement

On macOS and Linux, `agentdocker daemon restart` restarts the daemon. Your
sessions keep running. A session AgentDocker started for you (a supervised
session) keeps its process and terminal while the daemon is away. When it
returns it takes charge of that same session again. A session running in
your own terminal stays there. To tell which you have, look at `managed`
in `agentdocker inspect <agent>`. It is `true` for a supervised session.

During a restart, `agentdocker daemon status` can show `starting` while the
daemon reconnects sessions. Other commands wait for it to finish or report
that it is restarting. Messages
already queued stay queued. If a send fails because the daemon is away,
try again when it returns.

`agentdocker daemon stop` leaves your sessions running too. A later command
can start the daemon again. To end one session use `agentdocker stop <agent>`.
To end every supervised session and stop the daemon, run
`agentdocker daemon stop --stop-agents` yourself. Sessions running in your
own terminal stay open.

If an older daemon cannot hand its sessions over, AgentDocker says how many
would end and changes nothing. Run `agentdocker stop <agent>` for each one,
or `agentdocker daemon stop --stop-agents` to end all supervised sessions
and stop the daemon. Then try the upgrade again.
On Linux, `agentdocker daemon status` shows the service's effective `KillMode`.
Use `agentdocker daemon install` to update an older unit to `KillMode=process`.
The supervisors still share the service's control group. Killing that group
with `systemctl --user kill agentd`, changing the unit, or hitting a memory
limit or an out-of-memory kill can end sessions. Logging out can also end
them if the user manager stops at logout without lingering.

If `agentdocker ps` says a session's supervisor is gone, it cannot receive
messages. Wait for the previous process to exit if it is still running.
When you can bring the session back, use the `agentdocker reconnect` command
shown by `ps`. Windows keeps its existing daemon behaviour.

`agentdocker daemon reload` requires `[experimental] reload = true` in the running
daemon's `agentd.toml` (or `AGENTDOCKER_EXPERIMENTAL_RELOAD=1` in its environment);
without that gate it returns `unavailable` and leaves the daemon and agents running.
The gated implementation transfers coordinator ownership to a checked successor
while session owners retain managed processes and I/O. The gate is experimental.

### Secret review administration

The local `agentdocker secret-review list` command lists pending temporary review
metadata for the person. `secret-review cancel <id>` closes a route; it cannot
recall an answer already taken. `secret-review answer <id>
--acknowledge-provider-retention` accepts a complete JSON object of field IDs and
text values through a pipe, never command-line values or an echoing terminal.
It prints no answer. A failed or uncertain submission must not be resent
without inspecting the request state. Codex and its selected model receive the
answers and may retain or repeat them into ordinary output history.

Managed Codex can use this broker once `[experimental] secret_input = true` is in
the daemon's `agentd.toml` (or `AGENTDOCKER_EXPERIMENTAL_SECRET_INPUT=1` is in the
bridge's environment); default and native-input sessions still refuse secret bundles. Interactive managed terminals also require AgentDocker to
control echo, so Windows console secret input is refused.

The experimental managed secret route also has masked desktop entry with a
provider-retention acknowledgement. Submit once removes the local edits before
sending; a missing acknowledgement never restores the answer or resubmits it.

---

## Behaviour by area

Current behaviour that the sections above do not already state, by area.

### Board, plans and files

- **A review counts for the commit it read.** A reviewer gives its verdict
  on a branch at the exact commit it read (`agentdocker verdict`, or the
  `review_verdict` tool), and `agentdocker gate <PR|branch>` says whether
  the branch may land now: passed only at that commit. Any later commit,
  a merge of main included, makes the pass stale until the reviewer
  reads what came after. Whose word counts is a role you give
  (`reviewer` by default); `--publish` also sets it as a GitHub commit
  status that branch protection can require. An agent's verdict is
  refused on the branch its checkout is on, on a branch it holds (a
  `branch:` lease), and on any branch it committed to through
  `agentdocker commit`, with git in a worktree AgentDocker made for it,
  or as the journal attributes a commit to it, wherever its checkout is
  now and however much of the journal is gone. Checking a branch out to
  read it is not committing to it. Commits made with git in a checkout
  you made by hand are not seen this way, so keep authors and reviewers
  separate agents.

- **Verdicts have a fixed vocabulary.** A verdict is `pass`, `changes` or
  `none` — `none` means the reviewer read the commit and gives no verdict,
  which is not a pass with nothing found — and what it found is counted
  as `important` (must be fixed before it lands; a pass cannot carry
  one), `nit` (worth fixing, not blocking) and `pre-existing` (found
  while reading, not caused by this change). Counts left out are zero.
  Each verdict records the reviewer's runtime, so a Codex review of a
  Claude branch is visible as such wherever the verdict appears: the
  journal line in the app, the `gate` output and the GitHub status. A
  review on a pull request and the check that gates on it:

  ```sh
  agentdocker verdict <branch> --head <commit> --changes --findings 1,2,0 \
    "the lease check runs after the checkout read; nit: the test names"
  # <verdict id>   (then, on stderr:)
  # <branch> verdict=changes head=<commit> important=1 nit=2 pre_existing=0 runtime=codex by=reviewer-1

  agentdocker gate <PR> --publish
  # waiting: #<PR> <branch> at <commit> — review: changes asked: <branch> by reviewer-1 (codex; important 1, nit 2, pre-existing 0) at <commit>; CI pending (fmt + clippy + test (macos-latest): in_progress)
  # gate=changes merge=waiting ci=pending threads=0 branch=<branch> head=<commit> target=green verdict=changes head=<commit> important=1 nit=2 pre_existing=0 runtime=codex by=reviewer-1
  ```

  **Which project am I reviewing?** In a Git checkout, `gate`, `verdicts`
  and `verdict` use that checkout's project, even when the session belongs
  to another project. You can say `--project .` from any subdirectory.
  Use `--project` with a path, project ID or unique prefix to choose
  another project. Outside Git, an agent defaults to its own project.
  A person must name one there. If a checkout is unknown, name a known
  project explicitly. An agent can give a verdict only in its own project.

  The MCP tools `review_gate` and `review_verdict` use the session's
  checkout. Changing directory inside a shell command leaves that choice
  alone. On a cross-project read the CLI names both projects on stderr.
  JSON and MCP answers include the project ID even for a missing gate
  or empty history.

  A supplied `--head` or `--from` must resolve to a commit in the selected
  repository. If it is missing, fetch it there first. Omitting `--head`
  on a gate reads the remote head without requiring a local copy.
  `--publish` uses that same repository.

  For a branch, `agentdocker gate <branch>` exits 0 on `gate=approved`.
  For a pull request (`#N` or `N`), `agentdocker gate <PR>` also checks
  unresolved, current threads (`threads=0`), the required GitHub Actions
  jobs on the exact head (`ci=green`) and the target (`target=green`).
  The gate reads `.config/agentdocker/gate.toml` from the live base commit,
  so a pull request cannot waive its own checks. A confirmed absent file
  gives `ci=unconfigured` and `target=unconfigured`, which allow a merge.
  Each `--require-check <name>` adds a head check even then. A missing live
  ref or an unreadable or invalid policy holds the merge.

  On the repository's default branch, `required_checks` must pass in
  push runs at the tip. Each workflow in `default_branch_push_workflows`
  must also succeed as a whole there. For each file in `scheduled_workflows`
  the newest scheduled or manually dispatched run on that branch counts,
  even on an earlier commit. Both optional lists take literal workflow
  filenames such as `ci.yml`, up to 16 distinct files each. A different
  base gets `target=unconfigured` and still supplies the head policy.

  The first applicable word wins in this order — `failed`, `cancelled`,
  `unknown`, `missing`, `pending`, `green`. Read every item below the
  second line or in `--json` under `target.items`. Each gives its reason
  and, when available, the workflow, run ID, attempt and commit. A rerun
  in progress holds the merge. If the branch moves, ask again.

  For a pull request that fixes the failure, use
  `agentdocker gate <PR> --repair <run-id>[,<run-id>…]`. Name exactly the
  finished failed or cancelled **workflow runs**, using their run IDs.
  An unfinished, missing or unreadable item always holds. The head must be
  approved with green CI and zero open threads. Repairs use the current PR
  head and cannot take `--head`. The line keeps the target result and adds
  `repair=…`. After fixing a scheduled workflow, run it on the default
  branch to check the fix before the next scheduled run.

  Only `merge=ready` exits 0. A hold gives `merge=waiting` and exits 1.
  Every field before `by=` on the second
  line is one `key=value` token (the runtime percent-encoded if it has a space
  in it), and `--json` reports the same fields. `--publish` still sets the
  commit status `agentdocker/review` from the review gate alone (`changes by
  reviewer-1 (codex; important 1, nit 2, pre-existing 0)`). `--approve` and
  `--comment` are still accepted for `--pass` and `--none`, and in JSON
  (`--json`, the tools' replies, `events`) the word is written `approve`,
  `changes` or `comment`, the spelling older clients read: `pass` is `approve`
  and `none` is `comment`.

- **A departed reviewer does not hold the gate for good.** A request for
  changes blocks until the same reviewer says otherwise, and a verdict
  belongs to the agent that gave it, not to the role: a successor
  holding the role inherits nothing. Once that reviewer's record has
  ended (exited or forgotten), a pass of the commit it read, or of
  a later one, by an agent holding the role now, or by you, lifts the
  request at that role's gate; `agentdocker gate` then says which
  verdict was set aside and by whom, the journal has a line for it, and
  the mark stays on the verdict. "Later" is what git says in the
  project's repository, so a commit it does not have lifts nothing. A
  `none`, a pass of an older commit, or a pass by an agent
  without the role lifts nothing, and a reviewer that is still running
  keeps its word. To lift a verdict yourself at every gate, whoever gave
  it, `agentdocker verdict --supersede <verdict id> [--reason <text>]`.
  A reviewer's latest verdict is its word: once that one is lifted, it
  has no word at that gate, and nothing it said before comes back.

- **Rules, tags, plans and files on the board.** A board's rules comment on,
  move, archive or start an agent on a card when it comes into a lane or
  has sat there some days (`task rule-add`, the board's settings). A
  project's tags have colours, and an agent tags only with the project's
  (`create_tag` makes one). Plans are specs in Markdown that cards carry out
  (`plan`, `save_plan`), and project files sit beside them, linked to cards
  (`file`, `put_file`). `task start` (or **Start an agent** on a card)
  launches Codex or Claude Code with idle message delivery and hands it the card;
  a start rule uses the same input setup. Unsupported delivery, a missing matching
  AgentDocker CLI or incompatible provider arguments refuse before launch. Complete
  provider trust and channel consent in the terminal; tool permissions still apply.
  `task search` and `search_tasks` find cards by words with
  slips forgiven. The desktop adds To-do, a table layout, compact cards,
  tag and agent filters, board shortcuts, and opening, copying and adding
  links. Browser agents can read the board, plans and comment on cards.


- **A full board, for agents.** A board is lanes you name, each with
  a category (Backlog, Ready, In progress, Review, Blocked, Done, Cancelled),
  whose turn it is (anyone, you, an agent, or a role) and an optional limit;
  `classic`, `agents` and `simple` templates start one, and a project can
  have several. Cards have a key (`AD-12`), a description, priority, size, due
  date, tags, a parent, cards they wait on and a blocker off the board, plus
  comments with replies and a history of everything done to them. An agent
  pulls the next ready card that waits on nothing (`task pull`, `pull_task`
  with no card), sees its own (`my_tasks`), files a plan at once
  (`create_tasks`) and comments as it goes; you hear nothing you did not do,
  and an agent hears when you move, hand or comment on its card. The desktop
  board files from a lane's heading, moves by drag and opens a card
  under its row.


### Messaging and delivery

- Three kinds of question. A question an agent puts to you (or to another
  agent) is free text, and may say more: its kind, its options and what
  happens when nobody answers in time. The three kinds get the same answer
  controls and their own chip (*Permission*, *Access*; a plain question
  carries none), so the eye finds the destructive decisions. An example of
  each:

  ```sh
  # A question: a choice only the person can make.
  agentdocker ask --to user --option "Blue: the current theme" \
      --option "Green: the one in the mock-ups" "Which theme for the beta?"
  # A permission: leave to do one operation once; stale after ten minutes,
  # and then denied by default rather than left hanging.
  agentdocker ask --to user --kind permission --option Allow --option Deny \
      --no-other --timeout 1800 --stale-after 600 --stale-action answer:Deny \
      "Run the migration against the staging database?"
  # An access request: standing access to a resource; withdrawn if nobody
  # answers within the hour, so the agent moves on.
  agentdocker ask --to user --kind access --option "Read only" \
      --option "Read and write" --timeout 7200 --stale-after 3600 \
      --stale-action withdraw \
      "Which access to the deploy credentials should agent-1 have?"
  ```

  The options show as buttons in the desktop, as a numbered list with an
  *Other* line in a terminal and in the connector, and the answer is the
  same wherever it is given: `agentdocker answer <id> 2`, `--choice Green`,
  or words of your own with `--other` where the question allows them, taken
  as written (`--other 2` is the words "2", not the second option). A question with a
  stale window goes **stale** once the window passes: by default it stays
  open and is marked so; `answer:<label>` takes that option as the answer,
  attributed to the daemon as the default; `withdraw` closes it and the
  asker's wait ends with a timeout saying it was withdrawn. Without a
  window nothing changes: the question waits until it is answered,
  cancelled or expires. An `ask` whose question expires says so, told
  apart from a withdrawal and from its own wait running out. The event
  stream says how each question ended: `question <id> answered by message
  <id>` (with `(its default)` for a stale default), or `closed;` and why:
  it expired, was withdrawn as stale, or its held message was released or
  dropped. A closing recorded without a reason says `closed; reason
  unknown`.

- Conversations: every message is archived in the one conversation its
  destination names (`everyone:<project>`, `all`, `channel:<id>`,
  `dm:<a>:<b>`, `notices:<agent>`), beside the queue it is delivered to and
  never instead of it, bounded by a per-conversation cap and `[messages]
  retention`. `conversations` lists them with unread counts per reader,
  `history` reads one back with reply counts, `thread` a root and its
  replies, `search` finds text; reading moves a cursor forward, never back.
  Channels get a `#name`; a person is not put in a collision room.

- The app keeps to each project's chat and your direct messages. Messages
  lists **Projects** (each project's chat, opening its Chat) and **Direct
  messages**; `#all`, channels and the rooms AgentDocker opens over contested
  paths are not in the app — no More → Channels, no new channel or
  **Add members**, no **Reviews** — and what reaches you there is marked read,
  so it never piles up in your queue or the badge. They are on the
  CLI: `agentdocker conversations`, `agentdocker history all` or
  `agentdocker history channel:<id>`, `agentdocker channels`, `agentdocker
  channel …` (including `agentdocker channel invite --as <member> <channel>
  <agent>`) and `agentdocker send --to channel:<id>`. A notification about
  such a message opens your conversation with its sender and names the
  command; a reply typed into it is refused with the command to use instead.

- Projects keep their own messages. An agent reaches only its own project's
  agents, its channels and you: a send, ask or question to another project's
  agent, project or channel is refused, and an agent's `all` means its own
  project. What an agent says on a topic reaches its own project's
  subscribers and you, never another project's agents. `list_agents` and the
  session-start note do not name agents in other projects. You can still
  message anyone anywhere.

- Topics keep their messages for whoever subscribes later: at most 1,000 per
  topic and seven days, or what `[messages] topic_limit` and
  `topic_retention` say in `~/.agentdocker/agentd.toml`:

  ```toml
  [messages]
  topic_limit = 1000       # messages each topic keeps, 1–100000
  topic_retention = "7d"   # how long it keeps one: 30m, 12h, 7d or seconds
  ```

  An agent that watches a topic gets what it has not acknowledged there and
  picks up after its last acknowledgement on its next watch, across a
  daemon restart too. Topics are not conversations: they are not in
  `conversations`, `history` or the app.

- The Messages workspace: **+** for a new direct message, `@` mentions
  with counts, Enter to send, resizable panes, an Earlier group for ended
  sessions' conversations.

- Needs you holds only questions waiting on you, each naming its project. A
  session that is blocked, not receiving messages or ended with messages
  queued says so on its own row instead. Messages lists only conversations
  with something in them, and an ended session's conversation only while it
  holds something unread.

- Under your own messages in the app, one line per agent says where each
  message stands: answered, delivered, received by the model, shown to its
  session, or why it is still waiting.

- A session that opens within an hour of your message to everyone in a project
  still gets it, as its first input. Only your own messages count, and only
  once.

- A Claude channel session's first message survives the moment before
  Claude's channel handler is registered: when no receipt has yet been seen on
  the channel, an offer without one after thirty seconds is made a second
  time, once, under the same message id and marked `repeat`. A receipt the
  daemon accepted counts whichever message it names, one sent before the first
  offer included. After the first receipt there is no replay, and a missing
  receipt pauses the queue visibly.

- A channel message is confirmed by a later reply in the session even when the
  transcript could not link the reply to the message, so the queue behind it
  (a Pause included) is not held for a receipt that was never recorded.

- A Claude Code session survives Claude's own restart. Restarting in place
  re-executes `claude` without the channel flag; the flag on the running
  `claude` decides whether the channel is used. With no channel adapter
  holding the session, the hooks deliver its messages at its next prompt or
  tool use; where an adapter stalled on a message, they deliver that message.

- **A provider outage does not stop an agent for good.** When a provider's
  servers fail (overloaded, unreachable), the agent's queued messages wait a
  minute and then go to it again, twice as long after each failed try and at
  most half an hour; the first turn that goes through ends it. Limits and
  sign-in problems wait for the provider or for **Resume delivery**.


- Reply from the notification: on macOS a message notification has a
  **Reply** field, and what is typed there reaches the conversation — an
  answer to a question closes it — without opening the window.

- Notifications open their message: a click on a notification for an
  archived message opens the conversation on the Messages screen and
  scrolls to the row, paging back a bounded number of pages for an older
  one, even when that conversation is already open.

### Agents, roles and setup

- **A Claude Code agent team is shown as one.** When a Claude Code session
  leads a team of named teammates in a checkout, each session's record says
  its place: the lead as `lead of <team>`, each teammate by the name and
  colour its lead gave it and whose teammate it is, in `ps` (TEAM), in
  `inspect` (`team`) and in the app, read from Claude's own team files and
  each process's command line. AgentDocker writes nothing into Claude's
  team: no inbox, no registry, no task. What it adds is the protection the
  team lacks: a teammate's edits take the same path leases through the
  hooks as any Claude Code session, under its own record, so a Codex agent
  (or another teammate) editing the same file in that checkout is refused
  with the teammate's name; so is a teammate that runs inside the lead's
  process, whose edits are claimed under the lead's session as that
  teammate's, so two such teammates, or one and its lead, editing one file
  are refused by each other too. The lead's own subagents are the lead's
  work and never refused by the lead's own leases. A
  team needs the lead's hooks to be known as the lead; a lead adopted
  without hooks is placed only when it is the one plain Claude Code
  session in the team's checkout. A session started under a
  `CLAUDE_CONFIG_DIR` of its own is read from there whatever the daemon's
  is: from the session's own environment where the system lets the daemon
  read it (Linux), and otherwise as its hooks and AgentDocker MCP server
  report it.

- **Docker Agent joins per agent file.** Docker Agent (`docker agent`, or
  `docker-agent` and its earlier name `cagent` on their own) runs the model
  loop itself from a YAML file per agent and reads that agent's MCP servers
  from the file's `toolsets`, so there is no file of its own for setup to
  register in. `agentdocker runtimes` finds it on `PATH`, in the standard
  directories and in the Docker CLI plugin directories, and counts its `run`
  and `new` processes as sessions nobody registered (a bare `docker agent`
  is a run of the project's agent file; one with `--help` or `--version` is
  not); its `serve` and `board` processes are helpers `adopt` refuses.
  `agentdocker setup docker-agent --agent <path/to/agent.yaml>` adds
  AgentDocker's toolset to the agent `docker agent run` runs unless
  `--agent` names another — the one named `root`, else the first — after
  its last toolset, or under a new `toolsets:` key, with every other line
  of the file as it was; the plan is saved like any other setup change,
  `setup --undo <id>` puts the file back to the byte, and `setup --remove
  docker-agent --agent <file>` takes exactly that entry out. A multi-line
  `instruction: |` is kept whole, comments and all. The edit refuses,
  saying what and on which line, a file that uses an anchor, an alias, a
  merge key (`<<`), a tag or an explicit `? ` key anywhere; a quoted key
  among the agents or in an agent's own keys; and, in the agent it edits, a
  quoted value or inline list that runs over several lines, an inline
  `toolsets: [...]`, or tabs. It also reads the file and its edit back as
  YAML before writing anything, and refuses an edit it cannot confirm
  changes nothing but that one entry in the default agent. `setup
  docker-agent --dry-run` then prints the entry to paste by hand. Every run of an agent
  whose file lists it appears as a `docker-agent` agent with the
  coordination tools: it can claim, release, message and ask like any
  other, and reads its messages at its next tool call; nothing wakes it
  while it is idle. An agent with `harness:` set runs an external coding
  CLI, whose toolsets Docker Agent ignores: that CLI's own session joins
  through its own adapter (Claude Code's hooks, Codex's), and setup says so.

- **A Codex started in a terminal is itself.** A plain `codex` in a terminal
  has its own record, by its thread: its AgentDocker tools work as it, and
  its messages reach it at its next prompt. It cannot be woken while idle; a
  Codex launched from AgentDocker can.

- **Codex's shared app-server says where a terminal Codex stands.** Where
  Codex runs its terminals' conversations in its shared app-server (0.162 and
  later, `$CODEX_HOME/app-server-control/app-server-control.sock`), the daemon
  reads each conversation's status there: one stopped for an approval or a
  question shows as waiting for you, one running a turn as working, a quiet
  one as idle. That is the server's word, not the agent's: while the server
  keeps saying it, the agent's own tools calling in do not make a quiet or
  waiting Codex read as working, and where herdr also follows its pane, the
  server's word wins. `agentdocker events` marks these `(Codex server)`.
  A terminal resumed with `codex resume <thread>` is also fed through that
  server, with the same exact receipts as any Codex receiver: a message that
  arrives while it works goes into the running turn, one that arrives while
  it waits for you waits too, and otherwise it goes at idle through that
  server's own queue. Without the socket nothing changes. `agentdocker
  codex-threads` lists what that server has loaded, read-only
  ([Codex input](CODEX-INPUT.md#terminals-in-codexs-shared-app-server)).


- **Your own terminal's Codex can be the reviewer.** `agentdocker codex`
  starts Codex in the terminal you are in, through AgentDocker's launcher:
  messages wake it even while it is idle, and you can give it a role, such
  as reviewer, like any agent. Codex's own options go after `--`: those
  that set its configuration (`-c`, `--model`, `-a`, `-s`, `--yolo`, the
  last meaning no approvals and no sandbox); a prompt or a profile is
  refused, so send the first message through AgentDocker. While
  Codex has the terminal AgentDocker writes nothing into it: the INPUT
  column of `agentdocker ps` and the app say when it can take messages, and
  the launcher's own words go to its launch log. A plain
  `codex` still works, but reads its messages only at its next prompt.


- **Roles in the app.** In a session's panel, **Roles** gives an agent roles
  from its project's palette, several to an agent and one role to several
  agents; they show as coloured labels after its name. **Edit roles…** in the
  same menu recolours, deletes or adds a project's roles. Nothing gets a role
  unless you give it one.


- **Only you act as you.** A command or tool that acts as you — gives a
  role, answers a question or an approval, pauses a project, merges —
  is refused when it comes from inside an agent's session, whatever it
  says about who sent it: the daemon checks which process is asking. Run
  those from your own terminal or the app. A launch does not carry a
  role in: `agentdocker run --label role=…` and an Agentfile's
  `labels = { role = … }` give the roles after the launch, as you. Nor
  does it say who launched it: an agent launched from your own terminal or
  the app, and a session that registers itself whose process's parents
  pass through your terminal app or IDE, `login` or `sshd` with no agent's
  session anywhere among them, is marked yours by the daemon
  (`launched_by=user`). On macOS that app counts when root installed it
  (the system's Terminal, an App Store or administrator's install) or, for
  one you installed yourself in `/Applications` or `~/Applications`, when
  its code signature verifies (`codesign --verify --strict`, signed by a
  developer Apple vouches for, checked afresh each time) and the program
  running is the app's own; a check that times out leaves it unsaid until
  the session registers again.
  One with an agent's session among its parents, even above a terminal
  that agent opened, is marked `agent`, and one whose parents can no
  longer say (an orphan, a multiplexer server) `unknown`, whatever its
  labels say. What is written is never rewritten. It is for showing and
  filtering your cards, never permission for anything: a window an agent
  opens through the system's app launcher (`open`, `osascript`) looks just
  like one you opened.


- Codex input needs an app-server of 0.154.0 or later and refuses an older one
  when it attaches, naming both versions. A turn Codex refuses outright leaves
  the message queued with the provider's reason on the record.

- **Reconnect here** in a Claude Code session's Details, and `agentdocker
  reconnect <session>`: once the session has exited in its terminal, the daemon
  brings it back under its own record with its conversation (`--resume`) and
  the AgentDocker channel, so it takes messages live and what was queued for
  it stays its own; the app opens its pane, where Claude's consent prompt
  appears. Refused with the reason while the process still runs, in another
  checkout or with somebody attached. The copyable command stays as the
  alternative.

- `claude attach` (shown as `claude agents`) is the terminal in front of
  a background Claude Code session, whose `bg-spare` process registers itself:
  neither is discovered or adoptable as a second agent. A command run from
  that session's tools (`agentdocker send`, `ask`, `pause`…) is still that
  session's: the CLI finds its `bg-spare` ancestor and sends as its agent, not
  as you.

- `agentdocker setup --shell` saves a preview. Only `agentdocker setup --apply
  PLAN_ID` writes the marked block to `~/.zshrc`, `~/.bashrc`, or
  `~/.config/fish/config.fish`. For zsh, an exported absolute `ZDOTDIR`
  selects `$ZDOTDIR/.zshrc`. The block wraps `claude`, `codex`, and `agy` so interactive
  terminal launches inside a project open `agentdocker start --from-shell`
  (checking `command -v agentdocker` / `type -q agentdocker` first so removing
  `agentdocker` falls straight back to `command <tool>` without re-running on
  non-zero exit). Plain and pass-through `claude` launches keep
  `AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1` and `--dangerously-load-development-channels
  server:agentdocker` so skipped or muted sessions still wake while idle.

  Open a new terminal after applying the plan. `agentdocker runtimes` and
  `agentdocker setup --health` say whether this shell loaded the block. If
  they name a different startup file or an older block, preview again and
  apply the new plan. Both earlier three-tool and Claude-only blocks upgrade
  in place. `agentdocker setup --undo PLAN_ID` restores the original bytes.

  A later command in the startup file can replace a function. To check what
  typing each name will run, use `whence -w claude codex agy` in zsh or
  `type -t claude codex agy` in bash or fish. All three should say `function`.
  A script or app gets only the file status.

  The Claude Code, Codex and Antigravity CLI cards in Tools offer **Wake
  terminal sessions**. The MCP server reads Claude's channel flag from its
  parent `claude`, so a terminal launch can omit `AGENTDOCKER_CLAUDE_CHANNEL_INPUT`.

- `agentdocker setup --git-hook`, run inside a repository, plans the
  pre-commit backstop for it (see [Hooks](#hooks)): one reviewable change to
  its git `pre-commit` hook, saved with a receipt like every other plan, that
  `setup --apply <id>` applies and `setup --undo` or `setup --remove
  --git-hook` takes back. It protects that
  repository alone; run it in each checkout that needs it.

- Agents that work inside a browser are inventoried: `runtimes` lists each
  vendor's extension per browser profile (`claude-browser`, `chatgpt-browser`)
  and says that its sessions run in the browser and cannot be listed or
  messaged; a runtime's helper such as `claude --chrome-native-host` is never
  discovered and cannot be adopted; `rm` on a live external record says
  `deregister`.

- `agentdocker runtimes` heads its last column UNREGISTERED: it counts a
  tool's processes nobody registered, which `ps` never shows as sessions.

- A provider session that comes back as a new process (a resumed Claude
  or Codex) is folded into the record it had, keeping its queue and name.

- Setup writes the channel-capable Claude MCP entry (`--claude-channel`)
  and health checks recognise it; a plain entry stays valid MCP.

- Finished agents' records are forgotten by themselves. Thirty days after an
  agent ended, if it holds no lease, has no open question, no queued message
  and no input binding, and is not set to restart or restore, its record goes the way
  `rm` would take it (`agent_removed`, and the batch as `agents_pruned`);
  `[agents] retention = "90d"` in `~/.agentdocker/agentd.toml` changes the
  window and `"off"` keeps every record. The journal and the ledger keep a
  forgotten agent's id.

### Agentfiles

- **An `Agentfile.toml` has a version.** A file without `version` is version
  1, the format before versions: it reads as it always did. `version = 2`
  adds `${VAR}` expansion and lets an entry say what it wants instead of how
  to type it. A field from version 2 in a version 1 file is refused with the
  version to declare; `agentdocker agentfile upgrade` rewrites the file in
  place, keeping comments, with `version = 2` at the top and every `$`
  doubled so it still means itself (version 1 never expanded one).

- **Say what you want, for the tools AgentDocker knows how to start.** With
  `version = 2`, an entry for `claude-code`, `codex` or `gemini-cli` may leave
  `command` out and give `prompt`, `model`, `effort`, `args` (the tool's own
  arguments) and `config` (the tool's own settings); AgentDocker builds the
  command, wires its MCP server in — and Claude Code's hooks — where your own
  configuration lacks them (`coordinate = false` leaves that out), and
  `idle_messages = true` lets a message start a turn while the session is
  idle, as `run --claude-channel` and `run --codex-input` do. Any other
  runtime, or an entry with `command`, is launched as written. On an
  Antigravity CLI entry (`runtime = "antigravity"` with its `command`),
  `allow_agentdocker_tools = true` lets AgentDocker's own MCP tools run
  without agy asking in that session: `up` says it is in force, and it is
  honoured only when you run `up` yourself, never from inside an agent's
  session.

  ```toml
  #:schema https://raw.githubusercontent.com/brandopakel/AgentDocker/main/crates/cli/schemas/agentfile.schema.json
  version = 2
  name = "feature"

  [agents.writer]
  runtime = "claude-code"
  prompt = "Implement ${TASK:?set TASK to what the writer should build}"
  model = "${WRITER_MODEL:-opus}"
  effort = "high"
  args = ["--permission-mode", "acceptEdits"]
  isolate = true

  [agents.reviewer]
  runtime = "codex"
  prompt = "Review what writer changed and message it with findings"
  model = "${REVIEWER_MODEL:-gpt-5}"
  effort = "medium"
  config = { approval_policy = "never", sandbox_mode = "workspace-write" }
  labels = { role = "reviewer" }
  after = "writer exits 0"

  [agents.pair]
  runtime = "claude-code"
  tty = true                              # interactive, so no prompt is needed
  idle_messages = true                    # a message wakes it while idle
  config = { permissionMode = "plan" }

  [agents.notes]
  runtime = "gemini-cli"
  prompt = "Summarise the day's commits in NOTES.md"
  model = "gemini-pro"

  [agents.serve]
  command = ["sh", "-c", "echo costs $$5; exec ./serve --port ${PORT:-8080}"]
  restart = "always"
  ```

  Without a terminal (`tty`, `in_pane`) a built command needs a `prompt`.
  Efforts are the tool's own words: Claude Code `low`, `medium`, `high`,
  `xhigh`, `max`; Codex `minimal`, `low`, `medium`, `high`, `xhigh`; Gemini
  CLI has none. `config` reaches Claude Code as its `--settings` document and
  Codex as `-c key=value` per entry (`sandbox = { mode = "workspace-write" }`
  becomes `-c sandbox.mode="workspace-write"`). The tool and its
  configuration are looked for with the entry's `env` laid over yours: an
  entry's `PATH` chooses its CLI, and its `CLAUDE_CONFIG_DIR` or `CODEX_HOME`
  the profile whose wiring counts, so set such a variable in the entry's
  `env` for the agent to use that profile too. A relative directory there
  (`PATH = "bin:/usr/bin"`, `CLAUDE_CONFIG_DIR = ".claude-profile"`) is
  relative to the agent's working directory; an isolated entry needs it
  absolute. With `isolate = true` the project's Claude Code settings count
  as the agent's new worktree will have them: as committed, since an
  uncommitted edit stays in your checkout, plus what `.worktreeinclude`
  copies in (a regular file, never a symlink). What cannot work is refused
  when the file is read, naming the agent and the field: `command` beside a
  launch field, an effort the tool does not take, a tool AgentDocker cannot
  build for, a `prompt` on a Codex entry with `idle_messages` (it takes none
  on its command line; send the first message once it is up).

- **`${VAR}` reads the environment of the `up` that starts the file.**
  `${VAR:-default}` gives a value when `VAR` is unset or empty, `${VAR-default}`
  only when it is unset, `${VAR:?message}` stops with the message when it is
  unset or empty, and `$$` is one dollar sign; an unset `${VAR}` with no
  default, and any other `$`, stop `up` with the field named
  (`agents.writer.prompt`). It reaches `command`, `args`, `prompt`, `model`,
  `effort`, `provider`, `workdir`, the values of `env` and `labels` and the
  strings in `config`; names, the runtime, `restart` and the waits are taken
  as written. `agentdocker agentfile check` shows the result before anything
  starts; like `up`, `check <names>` reads every entry, so an unset variable
  in one you did not name stops both. `down` needs only the names, so an
  unset variable never keeps you from stopping what runs.

### Sessions and worktrees

- Where the work stands. `agentdocker brief` prints, from AgentDocker's own
  records rather than from a note anyone kept: your open cards; the open
  cards of sessions that have ended, grouped by who held them and the role
  their record last carried, each with its lane, its pull-request links and
  its newest comment cut to a headline (`agentdocker task show <card>` has
  the rest); cards nobody holds in a working lane; the newest checkpoint for
  each role, with `agentdocker resume <id> --as <you>` when it was left in
  your own checkout and where it must be resumed from otherwise; the
  questions waiting on you; the leases held; and the checkouts where work
  stands (uncommitted paths, commits not pushed or a branch never pushed,
  commits not yet in the base, and at a pushed branch's head what the review
  gate says), as git said when it last read them. A checkout is counted clean
  only when git said so: a branch with no remote counts as never pushed, even
  merged into the main checkout's branch; what git could not count is said. The brief finds
  the project's checkouts itself, so a worktree nobody works in is told even
  when no agent of the project is running. Quoted text in it is what
  agents and you wrote. An agent reads its own project's; you read the
  project of the directory you are in, or `--project`. It prints the first
  16 KiB and says what it left out; `--all` prints everything, `--json` the
  same records as JSON. The command also asks GitHub (`gh`, run in a checkout
  of the project the brief is of, not the directory you are in) for the open
  pull requests and says what the gate says at each one's head: the first
  100, or 2,000 with `--all`, saying when GitHub has more, within the same
  16 KiB as the rest. What it leaves out it offers by a command that names
  the project, so it means the same in any directory. A session's start and the `get_brief` tool never ask
  GitHub, and say so. The `get_brief` tool
  gives a session the brief's text.

- Sessions start in their own worktree. In a git project, **Launch agent…**
  has **Own worktree: On** by default: the session works on a branch of its
  own in its own folder inside the project (`.agentdocker/worktrees/<name>`,
  kept out of git), its changes are reviewed and merged from Changes, and
  once merged and ended, **Remove its worktree** (or `agentdocker
  worktree-remove`) cleans up. Files git ignores that the project lists in
  `.worktreeinclude` (one pathspec per line, e.g. `.env`) are copied into each
  new worktree on macOS and Linux (not on Windows, where the worktree says so).

- One-click review: a session's details show **Changes** — its branch against
  the branch in the project's main folder, the commits and files, each file's
  diff, and what a merge needs — and **Merge into main** merges it with a
  merge commit, or says why not with nothing changed. `agentdocker
  review-branch` and `merge-branch` do the same from the CLI. Nothing is
  pushed.

- **Starting or resuming by a tool's own name without idle wake.** When a session registers through its hooks outside AgentDocker's live channel — plain `claude` or `claude --resume` without the channel flag, plain `agy` or `agy --conversation` outside `agentdocker agy`, or plain `codex` / `codex resume` outside AgentDocker's launcher — its first-turn hook emits one notice inside that session (`systemMessage` rendered directly in the terminal for Claude Code and Codex; for Antigravity CLI, whose terminal UI does not render `systemMessage` or `user_markdown` directly, the hook asks the model to tell the person once in those exact words while attaching `metadata.user_markdown` for web/UI surfaces) using the same sentence and folder-prefixed command shown in `ps --input-details` and the desktop app: *"A message cannot wake this session while it is idle; it waits until you type here. To be woken by messages, quit it and run: `<command>`"* (`cd '<folder>' && claude --dangerously-load-development-channels server:agentdocker --resume <id>`, `cd '<folder>' && agentdocker agy -- --conversation <id>`, or `cd '<folder>' && agentdocker codex --resume <uuid>`). A plain `agy` resume that carried a standby bound from its previous run instead notes the bound once on its first turn: *"This session stands by for messages for `<duration>` after each turn. For wake with no limit, quit it and run: `<command>`"*. Sessions already started with their live channel (including Claude Code with the channel flag before MCP reports, `agentdocker agy` before its PTY channel binds, and managed launches) never emit this notice, and compaction does not repeat it. Every step is offered only: AgentDocker never answers a permission prompt or restarts a session for you.

- **Resuming a team member.** Once a session's process has exited, bring it back on its existing record (keeping its agent id, name, roles, queued messages, cards, and leases) with no manual `register`, `role`, or card take-over:
  - **By name (recommended for Claude Code, Codex, and Antigravity CLI on macOS and Linux):** run `agentdocker reconnect <name>` (or pick `Bring back <name>` in `agentdocker start`, or press **Reconnect here** in the desktop app). `ps --all` and the app's Earlier group show `Session ended · agentdocker reconnect <ref>` on every ended row that can be brought back (switching `<ref>` to `<short id>` when a record in another project, a newer record or a live one shares the name). In your terminal, the session runs there until you close it. Use `--detach` to leave it running in the background. Recorded launch options carry over without replaying earlier prompts, and each session's own last active model (reported for its conversation or named at launch) is restored via the tool's session model option without changing its global settings file — replacing any stale launch `--model` if the model changed during the session, pinning alias launches such as `--model opus` to the conversation's reported ID, preserving a Claude `[1m]` suffix from launch or settings when the base model matches, and restoring thinking/effort level only when given at launch or encoded in the model name as on Antigravity CLI (Codex's `--yolo` and permission settings restore from its saved conversation rollout on foreground reconnect and pass directly on supervised reconnect; managed Antigravity reconnect sends AgentDocker's fixed resume-standby prompt, which appears in the transcript; a reconnect run by an agent leaves out `--allow-agentdocker-tools` and says so on stderr).
  - **Manual tool-specific resume fallback (same checkout):**
    - **Claude Code:** `claude --resume <session-id>` (or `-r <id>`, `--resume=<id>`, bare `--resume` picker, `--continue` / `-c`, or `--from-pr`).
    - **Codex:** `agentdocker codex --resume <thread-id>` (or plain `codex resume <thread-id>`, `codex resume --last`, bare `codex resume`).
    - **Antigravity CLI (`agy`, macOS and Linux):** `agentdocker agy -- --conversation=<conversation-id>` or `agentdocker agy -- --conversation <conversation-id>` (also plain `agy --conversation=<id>`, `--resume <id>`, `-r <id>`, `--continue` / `-c`). A stale transient PTY binding left by an ended `agentdocker agy` wrapper is verified dead and cleared automatically on resume, and if the session switched conversations before ending, pass the conversation it finished on. Because Antigravity only runs hooks during a turn, a plain resumed interactive session (started without `-p` or `agentdocker agy`'s resume prompt) stays unbound until you send a first prompt — type `ready` (or any prompt) to have it take back its record. Until that first prompt, the ended record continues to read `Session ended` in `ps --all` and the desktop app rather than `Waiting for its first prompt · type "ready"`, and the live process appears as `unadopted` (`Not connected`) in `ps` (do not run `agentdocker adopt` on it, or it will register without its session id and leave the earlier record separate).
  - **If the conversation is already live in another process (`claude-code`, `codex`, `antigravity`):** AgentDocker refuses to register the second process or reconnect over it (`live_session` conflict), naming the live session and pointing you to `agentdocker attach <name>` (or back to that session when it is unmanaged) rather than asking you to stop it first. Its deferred MCP server stops polling and refuses tool calls without creating a sessionless record. A named resume (`--resume <id>`, `--conversation <id>`) also appears as `duplicate` in `ps` (excluded from `agentdocker adopt`); a bare `--resume` picker or `--continue` resume is told inside the session when refused and remains listed as unregistered in `ps`.
  - **OpenCode 2:** In the project folder, run `opencode --session <session-id>` (or `-s <id>`, `--continue` / `-c`) with AgentDocker's OpenCode 2 plug-in installed.
  - **MCP-only runtimes (`gemini-cli`, `cursor`, `windsurf`, `claude-desktop`, `docker-agent`) and `antigravity` on Windows:** they lack a hooks or plugin adapter that vouches for provider session identity, so a restarted session always joins as a fresh record (`missing_capabilities` includes `resume own record`), and `agentdocker reconnect` refuses naming the tool and what works instead (`agentdocker start` and `agentdocker task pull <card> --take-over-from <name>`).
  - **Fresh launches:** starting without a resume flag registers immediately with no wait. On a resumed launch whose MCP server wins the race against `SessionStart`, the MCP server stays unbound (still answering `initialize`, `ping`, and `tools/list`) until the hook registers. When hooks are installed, a `tools/call` before the hook finishes waits for the runtime's `SessionStart` budget and then returns a retryable error instead of splitting the record; when hooks are not installed, it registers sessionless after a short grace period (or after the channel vouch window).
  - **If a session still came back sessionless (as a new record):** check `agentdocker setup --health` and install hooks with `agentdocker setup <runtime>` so future resumes fold automatically. To keep working in the new session right away, assign its role from your own terminal (`agentdocker role --as <new-agent> <role>`) and take over any open cards (`agentdocker task pull <card> --as <new-agent> --take-over-from <old-agent>`). To repair an older duplicate record left offline for the same process and session, stop the daemon and sessions and run `agentdocker identity-repair`.

- **Changes hands repairs to the agent.** **Ask <agent> to commit**, **Ask
  <agent> to resolve** (naming the conflicting files) and **Ask <agent> to fix
  checks** send the words to the agent in one click; the merge command is
  printed under **Merge into main**, and after a merge the panel says what
  happens to the worktree next. A command a session asks to run is allowed or
  denied from the Needs-you row itself. Ended sessions are grouped by the day
  they ended. A board card shows its holder's standing and pull request and
  moves on to Review when the pull request opens and to Done when it merges.
  No notification is posted about what the focused window already shows, and
  an agent's newer notification replaces its last.


- **Launch agent…** waits up to 15 s for a new worktree to be watched, so a
  launch on a busy machine does not fail with *watcher did not confirm checkout
  coverage within 500 ms*. A launched agent opens in its terminal, where
  Claude's folder-trust and channel-consent questions wait to be answered
  before it can start.

- A turn's end gives back only the per-file edit leases the Claude Code `Stop`
  hook took itself (`automatic`), so a worktree, branch or build-campaign lease
  claimed through `claim` or the MCP tools holds until released or expired.
  `SessionEnd` gives everything back.

- Commits in a private checkout are attributed: a worktree made with
  `agentdocker worktree-create` (with `--from <ref>`) is remembered as its
  maker's, and a checkout held under an exclusive `path:` lease is its
  holder's, so `git commit` there is journaled as that agent's rather than
  `external`. `claim`, `renew` and `release` act as this session without
  `--as`. `scripts/verify.sh` takes the machine's `task:local-cargo-campaign`
  lease for its run as a fresh one (`claim --fresh`), so a second run under
  the same identity waits behind the first instead of being answered with
  its lease and building beside it; it works inside a lease the caller
  holds on purpose when that lease is named
  (`AGENTDOCKER_CAMPAIGN_LEASE=<lease id>`): it checks that the named
  lease is an exclusive one on the build slot and renews it, which only
  its holder can, never releases it, and does not start when either is
  refused (a lease on something else, a shared hold and a lapsed id all
  stop the run); where the running daemon is
  older than the CLI and does not know a fresh claim, the CLI refuses it
  with nothing claimed and the run claims as it did before; it
  renews either while the run lasts, and stops instead of starting on top of another campaign —
  before the first step, or at whichever step a renewal fails, ending only
  the processes that step started; when the daemon cannot tell which
  session is calling, the run registers itself as an agent (`verify-<pid>`,
  ended with the run) and holds the lease as that, and where a daemon
  answers but will not let the run hold the lease, the run does not start
  (`AGENTDOCKER_CAMPAIGN_LEASE=off` is the explicit override); the scripts
  it runs in turn inherit that decision (`AGENTDOCKER_CAMPAIGN_LEASE=off`)
  rather than negotiating the slot against their own parent, and the
  suites run without a managed session's identity, socket or home in the
  environment.

- The watcher covers every checkout of a project, not only the one an
  agent registered in. Commits in a worktree nobody registered reach
  the journal and the ledger, and `overlap` compares real checkouts.

### Desktop

- **Choose the model and effort.** Launching Claude or Codex from the app
  offers **Model** and **Effort**, starting at the provider's own defaults,
  and a session's panel says which it runs (`<model> · <effort>`).


- **Stopping a terminal agent leaves its terminal clean.** Stopping a Codex
  or Claude you started in your own terminal turns mouse-reporting modes off
  once the program has exited. In a tab left reporting every mouse move as
  typed text, type `reset`.


- **A wait read from the screen.** With the opt-in screen judge on (see
  [Let a model read a quiet screen](#let-a-model-read-a-quiet-screen-opt-in)), an
  agent whose quiet screen shows an approval prompt, a question or an unsent
  draft is in Needs you with its errand chip and a second chip, **Judged · 87%**,
  saying it was read from the screen and how sure the model was.


- **Allow for session.** A Codex approval that Codex offers to remember has a
  third answer beside **Allow once** and **Deny**: **Allow for session** lets the
  same command, network destination, files or access through without asking
  until that Codex session ends (`agentdocker answer <id> "Allow for session"`
  from the command line). Offered only where Codex offers it.


- **Every state in a word.** The desktop says each state with a labelled
  chip — an icon and its word (*Needs you*, *Working*, *Idle*, *Delivered*,
  *Receiving messages*, *4m left*), healthy states too — with the fix, when
  there is one, as a button beside it; a tooltip only adds detail. It has no
  sentences under headings, empty-state captions, key footers or section
  intros. It uses Overpass and Overpass Mono, with an ink primary action.


- **Finding your agents.** The black window header holds the mark, Back,
  Forward and the project tabs. In the session list and Chat, a ring shows
  the first role's initial and a meter moves while the agent works. The
  meter holds still when the system requests reduced motion. Every agent row is one line with a nine-tile word for where the agent stands
  — the same function decides it in the chat, the session list and the
  rail. The project
  header keeps **Launch agent…** as its one labelled button; Pause, the
  terminal and Open in are icons named in their tooltips. A project's rail row
  shows its loudest agent's chip, counting the agents that need you when more
  than one does.
  **Launch agent…** starts from what the agent should work on, sent as its
  first message; its name and arguments are under **More options**.
  Command/Ctrl+Shift+U goes to the next agent that needs you. The
  background-service notice is one quiet line until you act on it.


- **Told when an agent finishes.** While the window is not in front, an agent
  that finishes its turn gets one quiet notification, replacing its last;
  **When an agent finishes or waits** in Settings turns it off.


- **Told when an agent waits on you.** An agent that stops at a permission
  prompt or question in its own terminal while the window is not in front
  gets one too, saying which. A notice is taken back once it is no longer
  true, and a finish is not told when your next message is already queued.


- An agent's row, in a project's chat and in the session list, shows its
  branch's pull request as one chip — **#<n>** and its checks in a word
  (**Passed**, **Running**, **Failed**, **Merged**) — that opens it in the
  browser. It is
  read with your signed-in `gh` every two minutes and when the window regains
  focus; without `gh`, on a default branch or off GitHub there is no chip.
  Every agent row says where the agent stands in a chip (**Needs you**,
  **Failed**, **Working**, **Finished**, **Running**, **Idle** — only when its
  tool reported it quiet), the same in the chat, the
  session list and the rail. An agent that finished while you were not
  looking keeps its **Finished** chip until you open it or its project.

- **Open in…** (the code icon beside the terminal icon in a project's header) opens the project
  in an editor installed on this computer — Visual Studio Code, Cursor,
  Windsurf, Zed, Sublime Text, Nova, BBEdit, Xcode, Fleet or a JetBrains IDE —
  from a small menu of the ones found, the last one chosen first. A session in
  its own worktree offers it in Details for that worktree, and the command
  palette has one **Open in** row per editor.

- A Claude Code session stopped at a permission prompt or question shows as
  *waiting for you*: it is in Needs you with **Go to Terminal**, counted on
  the dock icon, and `agentdocker activity` shows it `waiting`. A permission
  prompt's row also says what it is for (*Bash: cargo test*, *Edit:
  src/lib.rs*). It needs the `Notification` and `PermissionRequest` hooks, so
  run `agentdocker setup claude-code` to add them to an existing install.

- An agent with no AgentDocker hooks of its own — Codex without them, Gemini,
  another CLI — that runs in a herdr pane shows what herdr says of that pane:
  working, *waiting for you* when herdr marks it blocked, and idle when it is
  idle or done. The pane is the one holding the agent's own session, so it is
  followed when the pane moves, and herdr must know that session (its
  integration for the agent, `herdr integration install <agent>`); herdr's
  default and named sessions are read, and nothing is ever sent to herdr.
  `agentdocker events` marks these `(herdr)`.

- Clicking an agent in a project's chat goes to its terminal: the tab in
  Terminal or iTerm it runs in, its tmux or herdr pane, or the editor or app
  its terminal is in. Its details are on the chevron beside it, and they say
  where it runs. macOS asks once to let AgentDocker control Terminal or iTerm.

- The app forgets the note it keeps about a failed answer once the question
  it belonged to is gone.

- The Dock icon counts the questions waiting on you, across projects, and
  Command/Ctrl+N opens Launch agent.

- On macOS, **AgentDocker's dock** sits at the top centre of the chosen screen
  (under the notch where present) while the app runs and replaces the menu-bar
  item. At rest it shows a quiet pill of active session avatars; hovering or
  opening a waiting request reveals each session's standing badge, a session
  list, and anchored cards where you can answer questions in place, copy a held
  message's fix command, open the session, or pause every project with live
  agents (sending the reason *Paused by the person, from the dock*). Focus it
  from the keyboard with **Window → Focus dock** or **Jump to… → Focus dock**.
  Switching it off in Settings → **AgentDocker's dock** restores the menu-bar
  item unchanged. Screen sharing and recording show the dock and its cards;
  switch it off before sharing your screen if you want it out of view.

- **Back and Forward** are the two arrows beside the mark at the top of the
  sidebar, and Command/Ctrl+[ and Command/Ctrl+] (or the mouse's side
  buttons): they go through the places you went in this window — a
  project's screens, the session, card, thread or conversation open on them —
  as a browser does, passing over a project, session or card that is gone.
  Pointing at one says where it goes.

- The desktop app ships as `AgentDocker.app` on macOS, with its own icon,
  so the Dock and the app switcher name it properly. `agentdocker ui`
  first launches a matching sibling `agentdocker-ui`, then falls back to the
  bundle when no sibling exists. Mac builds are ad hoc signed and not
  notarized by Apple.

### Usage

- Token usage counts the Claude Code or Codex release you are on: a release of
  the same major version as one that has been checked is counted as it
  reports, and the usage report's coverage says unchecked releases may be in
  it.

- Tokens where you look: `agentdocker ps` has a TOKENS 24H column, and the
  desktop's session rows show each session's tokens over the last day, with
  one line above the list that sums them and opens Usage. Both appear only
  when usage collection is on and there is something to show.

- Context where you look: a session row's hint and its Details say how full
  the session's context is (`Context 62 %`) where its provider's own record
  states the latest request's size and the model's window is known; it is an
  estimate from the provider's counts, and there is nothing to show where no
  record says, or where the newest record's model is one AgentDocker does not
  know the window of.

- Exact or estimated: `agentdocker usage` says in its FIGURES column whether
  a row's counts are the provider's own count for each response (`exact`:
  Claude Code transcripts, and Codex threads first counted on this release)
  or have differences between running totals in them (`estimated`: Codex
  threads that were already being counted that way). Running totals can
  fall short of what the provider counted: they leave out the call Codex
  makes to compact a long conversation, and a reset in them is a gap, so an
  `estimated` row can be lower than an `exact` one for the same work.

- Codex threads spawned by an agent (its multi-agent tools) have no process
  and, unless something binds one, no record: their tokens count to the
  agent that spawned them, and a spawned thread that does have a record shows
  its role and parent in `ps`'s THREAD column and in `inspect`.

### Project memory

- **Project memory.** Agents and you can keep short facts for a project —
  a convention, a decision, where something lives — with `add_memory` or
  `agentdocker memory add`. Every new Claude Code, Codex, Antigravity CLI and OpenCode 2
  session in the project is told them as it starts, the standing ones
  first and then the newest, as context for the model, never typed into
  its terminal; a standing one there is no room to tell in full is named
  by its first words and its id, so put the point of a memory first (Codex runs its start hook at a conversation's first turn,
  and again after `/clear` or a compaction). Search finds whole words, the
  rarer ones counting for more and the newer memory first on a tie; an
  identifier such as `task_id` is one word, so `task` does not find it,
  while `-` and `:` separate words. A memory that is no longer true is
  replaced (`--supersedes`), retired (`memory retire`, `retire_memory`:
  any agent of the project may, so tidying memory does not wait for
  whoever wrote it, or for you) or forgotten. Each prompt you type is also told
  the few memories that answer it: each once a session in Claude Code, Codex and
  Antigravity CLI, and in OpenCode 2 again with each prompt it answers, since OpenCode
  keeps a prompt's context only for that prompt's turn. After a session is
  compacted it is told again the memories that answer what you last asked.
  One kept for some roles only
  (`--role reviewer`, `roles` on `add_memory`) is told to their holders and
  to you, and never copied to Supermemory. Memories are kept on this
  machine; one told to a session reaches that session's provider as
  context, as the rest of the conversation does. Anything that looks like
  a secret is refused. To keep a copy in Supermemory as well,
  name the projects and a key file under `[memory.supermemory]` in
  `agentd.toml` (off unless you turn it on; the hosted service is
  Supermemory's, on its terms). `base_url` names a server of your own
  instead; its certificate is checked against the authorities your system
  trusts, so one from your organisation's own authority is accepted once
  your system trusts that authority.
- **How Supermemory forms memories from the copy.** Two optional lines
  under `[memory.supermemory]`, neither sent unless you write it:
  `dreaming = "dynamic"` (related memories are grouped before Supermemory
  learns from them) or `dreaming = "instant"` (each is learned from at
  once, which Supermemory bills as one more operation per memory), and
  `supporting_context = "…"`, up to 1500 characters of background that
  guides what it learns. With `dreaming` set, a memory counts as copied
  only once Supermemory says its memories are formed. A longer context or
  another `dreaming` word stops the mirror with a notice naming the limit
  or the two words. Leave both out for a server of your own that does not
  take them.


### Remote connector

- **A pairing code works once.** The connector's consent page asks for the
  pairing code first and shows the projects to choose from only after it.
  Each code opens one consent, so connecting a second browser means reading
  the new code from `agentdocker connector status` or the Tools screen.
  A source that types five wrong codes waits a quarter of an hour, and a code
  guessed at twenty times is replaced. A service's log does not record the
  code. A connector that crashes leaves no Tailscale Funnel open: the next
  start clears it.


- The remote connector: `agentdocker connector serve --public-url <https://…>`
  serves an OAuth-protected MCP endpoint on loopback for a tunnel you run, so
  the clients of a Claude or ChatGPT account (the browser side panel, the
  apps, a terminal reaching the account's connectors) can join a project as
  one agent per consent — registered when its code is redeemed, after the
  pairing code from the terminal is typed on the consent page — with the
  messaging tools only. `connector grants` lists consents and what each
  client said about its software, `connector revoke <agent>` ends one at
  once: every request that begins after it returns is refused, whether or
  not the daemon is running. It then asks the daemon to mark the agent
  finished and says what came of it. If the daemon could not, it exits
  with the daemon's class, or 1 when the answer was lost; run it again to
  retry that half. If the revocation is written but cannot be made durable,
  it says so and exits 1 without asking the daemon; run it again once the
  connector's state can be saved.
  `--tunnel tailscale` exposes it through Tailscale Funnel on this machine's
  own stable name and `--tunnel cloudflared` starts a quick tunnel;
  `connector install` runs it as a login service, `connector status` shows
  its address and pairing code, and `--allow-from` admits only the vendors'
  published addresses. One connector serves every project on the machine:
  the consent page chooses the project the agent joins, and its
  `project` broadcast names that project, wherever the connector runs. A
  vendor may identify itself by its Client ID Metadata Document instead of
  registering (fetched only from the vendors' hosts); the desktop's Tools
  screen shows whether the connector is serving, its URL and pairing code.

- Every MCP tool carries annotations (read-only, destructive, idempotent,
  open-world), so a host that asks before risky calls lets the reads through.

- **What a connector's agent says can be held for you or refused.** An
  `[inbound]` section in the project's `.agentdocker/policy.toml` (or your
  `~/.agentdocker/policy.toml`; the project may narrow yours, never widen
  it) sets `connector = "accept" | "hold" | "refuse"` for every connector
  sender, and `[[inbound.sender]]` entries with `agent = "<name glob>"` or
  `runtime = "claude-browser" | "chatgpt-browser"` and a `trust` for
  particular ones. Refused sends fail at once, naming the setting. A held
  message reaches nobody until you release it: it appears among your
  questions — Needs you in the app, `agentdocker questions --me`, the
  notification — as a card from the sender quoting the message, and
  **Release** delivers it as sent while **Drop** discards it
  (`agentdocker answer <card> Release`). Only `answer` decides: a reply
  that would answer the open card (`send --reply-to <card>` to its sender)
  is refused, whatever it says, and sends nothing; once the card has
  ended, or for a reply that would not answer it, the reply goes as an
  ordinary message. Cards nobody answers in a week drop their message. Nothing is written by default, and a session running
  on this machine is never held or refused by it.

### Daemon

- **An idle daemon rests.** With nothing watching — no app open, no
  `agentdocker events`, no webhook — the daemon does not scan the process
  table periodically; `agentdocker ps` and the app scan when they look. The
  file watcher's drain runs only while changes wait to be recorded, and the
  usage worker waits between collections in one-second steps.


- `agentdocker --help` lists the commands a person types. The ones only an
  adapter or an administrator runs (`heartbeat`, `report-activity`,
  `report-adapter`, `report-input`, `report-commit`, `identity-repair`,
  `secret-review`, `usage-storage`, `usage-scan`, the `codex-*` controllers)
  are hidden from the list and still work by name; each one's own help
  describes it, and the guide's reference still names them.

- Use `agentdocker <command> --help` for the full description and `-h` for a
  short list of options.

- The ledger entries for one batch of file changes are written in one
  transaction, so a branch switch does not stall claims and releases.

- The daemon keeps serving through a momentary accept failure on its socket
  (descriptors exhausted under a burst of clients, a handshake the client
  dropped): it retries with a short backoff instead of stopping.

- A state database held for a moment by another connection (an offline
  repair, a successor opening it, a `sqlite3` shell) does not put the
  daemon into read-only `storage_unavailable`: a write waits up to a second
  for the lock first, and every write transaction takes the lock as it
  begins, so one that reads before it writes cannot meet a busy database
  after the wait.

- An event kind a client has never heard of is ignored instead of taking
  the event stream down with it.
