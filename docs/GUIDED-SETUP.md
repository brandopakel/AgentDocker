# Guided setup and connection checks

Codex plans include MCP and a separate lifecycle `hooks.json`, respecting
`CODEX_HOME`. Both files use the same private receipt and preflight rules.
Existing hooks are preserved; review and trust new definitions in Codex `/hooks`.
Hooks deliver queued messages at prompt/tool/Stop boundaries with acknowledgement
after output. See [messaging](ARCHITECTURE.md#messaging).

In the native agentdocker window, open **Tools**, expand **Details**, choose **Review setup**, inspect the tool, configuration path and executable, then **Apply changes**. The window also offers **Undo this setup**, **Setup history**, and **Check connections**. Applying a plan does not reconfigure an already-running provider session; start a fresh session to use it.

The equivalent CLI flow is:

```sh
agentdocker setup codex claude-code --preview
agentdocker setup --show PLAN_ID
agentdocker setup --apply PLAN_ID
agentdocker setup --health
agentdocker setup --list
agentdocker setup --undo PLAN_ID
```

Preview prints the new plan ID on stdout and its redacted description on stderr. `--json` prints a machine-readable description instead. The public description includes paths, channels and the AgentDocker executable, never the contents of existing provider configuration. Ordinary `agentdocker setup [runtime...]` creates and applies a saved plan, prints its ID and an undo command, and supports `--json`. `--dry-run` is read-only; `--shell` saves a preview that needs an explicit apply. The native window uses the same saved-plan apply/undo safeguards.

Guided Claude Code setup installs the complete hooks adapter, every event in its list, in `.claude/settings.json`; the report-only events (`StopFailure`, `PermissionRequest`, `SubagentStart`, `SubagentStop`, `CwdChanged`) are installed asynchronous, so they never answer for the session or hold it up. Hooks an earlier version installed — our command on some events and not on the ones added since — are *outdated*: the plan notes it, naming the events it adds, and adds only those; a Claude Code plan also carries a note with the environment lines (`CLAUDE_CODE_ENABLE_TELEMETRY`, `OTEL_LOGS_EXPORTER`, `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_EXPORTER_OTLP_ENDPOINT`) that send Claude Code's estimated-cost and token events to the daemon's receiver when `agentd.toml` configures one (`[usage] otlp_listen`), and says to configure that first when it does not — a preview only, since setup writes neither the shell nor the Claude settings for them; `agentdocker runtimes`, `setup --dry-run` and `setup --health` (hooks check `outdated`) say the same, with the fix `agentdocker setup <runtime>`. When MCP registration is missing and the Claude CLI is available, setup delegates registration to that CLI; it does not restore or rewrite `.claude.json` as a file snapshot. The receipt tracks ownership for undo. Identity reuse is verified; existing duplicates are repaired offline with `identity-repair`. Codex receives both stdio MCP and activity hooks (including `SessionEnd`, `SubagentStart` and `SubagentStop`, which an existing install gains by running setup again and reviewing in `/hooks`); other supported JSON MCP hosts receive their stdio adapter. Other runtimes remain discoverable without claiming an unsupported integration. Existing verified registrations are preserved. A disabled or unrecognized entry under the reserved `agentdocker` key requires user review rather than replacement. Inventory labels it `unverified`, even when another alias is configured correctly; **Review setup** and **Check connections** remain available. Missing registration and malformed or unreadable configuration are also reported separately.

## Shared coordination skill

Setup also installs the bundled [AgentDocker skill](../crates/cli/skills/agentdocker/SKILL.md)
for Codex, Claude Code and Gemini CLI. OpenCode reads skills from `~/.claude/skills`
too, so it sees the Claude Code copy; for OpenCode, setup instead writes its MCP entry
(`mcp` in `~/.config/opencode/opencode.json`) and the AgentDocker plugin
(`~/.config/opencode/plugins/agentdocker.js`, stamped and undone like a skill, an
edited copy preserved), which gives OpenCode the lease refusals, messages and idle
wake-up Claude Code gets from its hooks. MCP onboarding uses the same instruction
source, with receipt guidance selected for the active delivery adapter. The
skill includes CLI equivalents, so its workflow is independent of a model vendor.
`agentdocker skill` prints the installable file without contacting the daemon.

The destination is `skills/agentdocker/SKILL.md` beneath the selected Codex or
Claude profile (`CODEX_HOME` / `CLAUDE_CONFIG_DIR`, defaulting to `~/.codex` /
`~/.claude`), or `~/.gemini` for Gemini CLI. Saved plans show the skill alongside
MCP/hooks and support the same apply, recovery and undo. An unchanged generated
copy can be upgraded using its complete-content SHA-256 stamp; a custom or edited
copy is preserved and reported for comparison. Undo refuses later edits.

The [Codex skill loader](https://learn.chatgpt.com/docs/build-skills),
[Claude skill loader](https://code.claude.com/docs/en/skills) and
[Gemini skill loader](https://geminicli.com/docs/cli/skills/) support the common
SKILL.md format. An installed skill is discovered, not automatically activated
for every prompt. Other tools can use the exported file through their own
documented loader; desktop inventory alone does not imply skill support.
Provider trust, skill policy and tool permissions still apply. No AGENTS.md,
CLAUDE.md or global approval settings are rewritten.

## Terminal wrappers

`agentdocker setup --shell` leaves the startup file unchanged. Its last line
gives the exact `agentdocker setup --apply PLAN_ID` command. The ID stays
alone on stdout for scripts. After applying, or if the current block is
already there, setup names the file that new terminals must read. The plan
and undo use the path selected at preview time, including an absolute
`ZDOTDIR` exported for zsh. A relative or unset value selects `~/.zshrc`.

`setup --health` and `runtimes` inspect the caller's startup file without
executing it. A pending preview is actionable only if the recorded target,
contents and executable still pass the apply checks. A stale preview needs
a fresh `setup --shell`. The CLI opens the candidate receipt read-only for
this comparison and keeps its contents private.

The block exports `AGENTDOCKER_SHELL_WRAPPERS` with its version, shell name
and process ID. Only a matching interactive parent counts as having loaded
it. A child that inherits the value cannot claim its parent's load. Apps and
scripts get the file result alone. This marker grants no permissions.
Older blocks can be upgraded through the same preview, apply and undo steps.

In JSON the CLI adds `shell_status` to the health report and to each
guided-start tool in the `runtimes` array. Its `installed` flag means the
selected file has all three wrappers. Its `message` describes the caller's
result. When this shell has yet to load the block, `check` gives the
in-shell command from the [guide](GUIDE.md). The daemon's `shell` field
continues to describe the file it inspected.

## The git pre-commit backstop

`agentdocker setup --git-hook`, run inside a repository, plans one change to
that repository's git `pre-commit` hook (where `git rev-parse --git-path hooks`
says it is, so `core.hooksPath` and a linked worktree's shared hooks directory
are honoured): a marked block, in POSIX `sh`, that pipes the staged paths to
`agentdocker hook pre-commit`. A shell hook you already have keeps every line
and gains the block first, right after its `#!` line, so a hook that ends in
`exec` or `exit` still runs it; it gains the execute bit too if it lacked one
(the plan says so: lines git was skipping will run from then on). A hook in
another language is left alone, with a note saying what to add to it; when
there is no hook, the plan creates a new executable `sh` script; a block an
earlier executable planned is replaced in place. When `core.hooksPath` puts the hooks outside the repository's git
directory — a directory shared by every repository, or one in the working tree
that is committed — the plan says that too. Like `--shell`, `--git-hook` saves
the plan and prints `agentdocker setup --apply PLAN_ID`; `setup --undo
PLAN_ID` restores the hook to the byte and to its earlier mode. `setup --remove
--git-hook` takes the block out without the receipt, leaving your lines or
deleting a file that was only ours, and its undo puts the hook back with the
mode it had; it touches no tool's configuration. The block in a hook git
cannot run — one without its execute bit — does not count as set up:
`--git-hook` plans the bit, with the same warning.
Ordinary `agentdocker setup`, run inside a repository whose hook lacks the
block, adds a note that `--git-hook` offers it; it never plans the hook
unasked.

The hook refuses a commit over a path another live agent holds exclusively,
naming the holder, its note and when the lease ends, and lets your own leases
pass. It never starts a daemon and waits at most three seconds for one: when
the daemon cannot be reached it says so on stderr and lets the commit through.
That is deliberate — a backstop must never block the person when the daemon is
down, and with no daemon there are no leases to protect. `git commit
--no-verify` skips it. The block is POSIX `sh`; Windows is not covered yet.

## Apply, recovery and undo

Saved plans live in `$AGENTDOCKER_HOME/setup` (default `~/.agentdocker/setup`), with directory mode 0700 and receipt mode 0600. Receipts contain before/after configuration snapshots, which may include secrets already in those files: keep that directory private and out of source control, exports and shared diagnostics. Existing configuration files also keep the private backups used by the legacy setup writer.

All planned files and delegated provider entries are checked before the first write. Apply refuses configuration changed since preview, a changed symlink target, or an unavailable previewed executable. Each file is replaced atomically, preserving existing content outside the integration and preserving symlink targets. A durable `applying` receipt precedes writes. After interruption, applying the same plan resumes only if every file still matches its recorded before or after state.

A multi-file plan is **not one filesystem transaction**. A failure can leave a partially applied plan; its ID is retained for inspection, resume or undo. Undo has the same recovery behavior, refuses later user edits, restores original bytes, and removes a newly created configuration file while keeping its directory. A completed/undone plan does not silently reapply after external changes. Saved plans can be reopened after the app restarts. The list shows at most the 100 most recently modified receipts; a known ID can still be opened directly. Unreadable or incompatible receipts are preserved and counted while healthy plans remain visible.

A receipt records where its plan stands as one of six phases: `prepared` (saved, nothing written), `applying`, `applied`, `undoing`, `undone` and `refused`. Apply takes a prepared plan through `applying` to `applied`, resumes one left in `applying`, and changes nothing on an applied one. Undo takes an applying or applied plan through `undoing` to `undone`, resumes one left in `undoing`, marks a prepared plan undone without writing a file, and leaves a `refused` receipt unchanged. An undone plan is finished: apply refuses it, and a fresh preview is the way to apply again. A plan an interrupted undo left in `undoing` is half undone, not undone: apply refuses it and names `agentdocker setup --undo PLAN_ID`, which finishes the undo. A `refused` receipt (format 2, with empty `changes` and `delegated`) is recorded whenever ordinary `agentdocker setup [runtime...]` stops before a plan can be saved — for example from an inactive managed binary (`inactive_executable`), an unverified Claude Code MCP entry (`claude_mcp_needs_review`), a missing `claude` CLI (`claude_cli_needed`), or a malformed or unreadable configuration file (`other`) — storing its redacted top-level `reason` (never parser excerpts or configuration bytes) and a `next_command` derived from `refusal_kind`. Apply refuses a `refused` receipt naming its reason and next command; `setup --list` and `setup --show` display it, and setup history for removals (`History`) ignores it just as it ignores `prepared`. Saving a `refused` receipt replaces any earlier `refused` receipt with the same normalized target list under `setup.lock`, and any non-auxiliary plan reaching `applied` removes earlier `refused` receipts covered by its targets (all of them when no targets were named). Invalid runtime names, a held `setup.lock`, or an uncreatable setup folder leave no receipt. When an apply or undo fails mid-flight or during preflight, the receipt retains its phase (`prepared`, `applying` or `undoing`) along with the redacted failure reason and recovery command until a subsequent apply or undo settles it. A receipt whose phase is none of the six (a hand edit, or a receipt another version wrote) is unreadable, not in progress: `--show`, `--apply` and `--undo` refuse it, naming the phase, and the list counts it with the other unreadable receipts and leaves the file as it is. In the window, a plan left in `applying` or `undoing` while no setup operation runs there reads *Apply interrupted* or *Undo interrupted*, and **Connect** or **Undo** finishes it; a `refused` receipt reads *Refused* with its reason and next command and offers neither **Connect** nor **Undo**.

For delegated Claude MCP registration, a new receipt records the complete planned
server entry and a unique ownership marker in its environment. Undo requires
that exact entry, including command, arguments, environment and flags. A
matching runtime name alone does not authorize removal. Existing registrations
are left alone; an interrupted add cannot claim a later registration with a
different marker. Receipts without this evidence refuse to remove a
present entry. Invalid provider JSON or an invalid `mcpServers` container fails
preflight before hook changes. A provider command succeeds only when the exact
planned entry appears after add, or the reserved entry is absent after remove.

The provider CLI remains the writer of its live application state, using its
[documented MCP registration interface](https://code.claude.com/docs/en/mcp).
AgentDocker writers lock the canonical configuration targets for the entire
operation. Guided apply/undo, legacy setup and hook installation coordinate even
when they use different AgentDocker homes; symlink aliases share a lock. A busy
target fails before configuration or receipt changes. Independent profiles can
still be configured concurrently. Locks live in a private per-user namespace
under `/tmp`, independent of endpoint and profile overrides; do not delete lock
files while setup operations are running.

These locks and ownership checks are not a compare-and-swap transaction with an
independent provider CLI or editor. Such writers can still race between validation
and the provider command, so edits to the same MCP entry need coordination.
Ordinary unrelated provider application-state updates do not invalidate a receipt.

## Removal

`agentdocker setup --remove [runtime...]` plans taking AgentDocker's wiring out of every tool it knows (or those named), installed or not, without the receipt that wired it, and applies it at once; `--remove --preview` saves it for review and `setup --apply`. Only what runs AgentDocker goes, recognised as setup and health recognise it: a Claude Code, Codex or JSON-host hook object or MCP entry whose command runs `agentdocker` with its own arguments (an entry under the reserved name that runs anything else stays, and is said); Codex's `[mcp_servers.agentdocker]` table and the tables under it, taken out by lines and kept only when the rest parses to exactly the document without it (a dotted-key entry is left to remove by hand); OpenCode's `mcp.agentdocker`; skills and the OpenCode plugin only while their stamp verifies (an edited one stays, and is said); the shell block between its markers. Hook groups and events left empty go with them; other tools' hooks, theirs beside ours in one group included, stay. Claude Code's MCP entry is removed through `claude mcp remove`, never by rewriting `.claude.json`, and only when it has exactly the shape `claude mcp add` writes (`type: "stdio"`, the command, string arguments and an `env` of strings, nothing else), so the undo puts it back exactly; otherwise the plan says to remove it by hand. An `--env` value it saved is masked wherever the plan or an error shows it. Codex's table is cut from its header to its last key, with the one blank line setup put before it; a comment or blank line that belongs to the next table, or ends the file, stays. The plan is an ordinary receipt (format 2: a change may delete a file; a format 1 receipt never does, and is refused if it says so): apply refuses a file changed since the preview, and `setup --undo` restores each file to the byte, recreates a deleted skill or plugin, and re-adds the exact Claude Code entry it removed. `desktop uninstall` does not touch provider configuration; run removal first.

## Taking everything back

Whatever AgentDocker writes into another tool's files can be taken out again, and what is left can be checked.

**Every write has a receipt.** `setup`, `setup --shell`, `setup --git-hook`, `setup docker-agent --agent <file>` and `hook install` each make their change through a saved plan, and the plan's receipt, in AgentDocker's own home, holds every file as the plan found it and the folders it made for one. Nothing of AgentDocker's is kept beside a tool's file: no backup copy and no marker file. `setup --list` shows the receipts.

**`setup --undo <id>` reverses one plan to the byte.** A file the plan changed gets back the bytes and, for a git hook, the mode it had; a file the plan made is deleted, and the folders made for it go while they are empty. It is all or nothing: it is refused while any file of the plan has changed since, and then removal is the way.

**`setup --remove` takes out everything, file by file, and needs no plan of its own.** It takes AgentDocker's entries out of every file the inventory knows and every file a receipt names: a project's own hooks file that `hook install` wrote, the `pre-commit` hook of every repository `setup --git-hook` was applied in, an agent file, the startup file of a shell that is no longer the login shell, a configuration profile that was named when setup ran. Then it settles each file by what the receipts say of it, going by the setups since the file was last without AgentDocker (a plan that was only previewed says nothing):

- A file that says what it said before AgentDocker was in it comes back in exactly the bytes it had then, its own formatting and key order included. A file with nothing in it comes back with nothing in it.
- A file setup made, holding nothing but what setup wrote, is deleted, and the folders made for it go while they are empty. A folder the tool or the person has put anything in stays, with everything in it.
- A file that has changed in other ways since (a setting the tool or the person added) keeps what it holds, less AgentDocker's entries and less a container setup itself introduced once that is empty. AgentDocker's entries are cut out of the file's own text and every other byte of it stays: a JSON file keeps its key order, its indentation and its line ends, and TOML, YAML, shell and hook files are edited by lines. Only JSON text that cannot be cut to the letter (it carries a comment or a trailing comma the tool tolerates) is written out again as standard JSON, keys in order and indented by two spaces.
- With no receipt for a file (wired by hand, or its receipt is gone) nothing says who made it: AgentDocker's entries go and the rest stays, an emptied container and an empty file included.
- An MCP entry that starts AgentDocker's server goes whether it is switched on or off and whatever name it was given; an entry under the name `agentdocker` that runs something else stays, and is said.
- Backup copies an earlier version left beside a file (`<name>.agentdocker-backup`, `.1`, `.2`, …) are taken away, into the removal's own receipt.

`setup --undo <id>` of a removal puts back what it took, the folders and the old backups included.

**`setup --leftovers` answers whether anything is left.** It is the removal's own plan, made and not saved: it lists what a removal would still take out of the tools' files, and what it would find and leave with the reason (a skill the person edited, an entry only the provider's own tool can remove), changes nothing, and exits 1 when there is anything. A removal ends by saying the same. `hook uninstall <host>` takes AgentDocker's hooks out of one hooks file, a project's own or the provider's with `--user`, and is how a project file that has no receipt is reached.

**AgentDocker's hook runs from one file.** Claude Code, Codex and the Antigravity CLI each run the hooks of their own file and of a project's together (Claude Code's `.claude/settings.json` and `.claude/settings.local.json`, Codex's `.codex/hooks.json`, the Antigravity CLI's `.agents/hooks.json` once the folder is trusted), so a copy in both runs the adapter twice for every event: two registrations, two reports, two turn ends asking to stand by. `hook install <host>` in a project reads the provider's own file first and, when it runs AgentDocker's hook for any event, writes nothing and says which file runs it (`agentdocker setup` brings that file's hooks up to date when they are outdated); `hook install --user` writes the provider's file and says when the current folder has a copy of its own. `setup --health`, run in a folder, reports a hooks check `duplicated` for each tool whose own file and a project file in that folder or its checkout's root both run the hook, naming both and how the project's copy is taken out (`hook uninstall <host>` in its folder, or by hand for Claude Code's local settings); the Tools card shows it as a problem.

**Uninstalling does not strand the tools or repositories.** `desktop uninstall` and `desktop uninstall --purge` are refused while any provider tool is still wired or any known repository still holds AgentDocker footprints, because the hooks, MCP entries and repository hooks would then name a program that is gone, with no AgentDocker left to take them out. They are refused the same way when the check cannot be made, as when a tool's file or a repository ledger does not read. Run `setup --remove` and `repo clean` first; `--keep-setup` leaves tool configuration and `--keep-repos` leaves repository footprints, listing each kept item. Under `--purge --keep-repos`, the preview also warns that removing the state home deletes `<home>/repos/` ledgers, so cleaning those repositories later requires running `agentdocker repo clean` inside each repository.

Three things are not AgentDocker's to take back, because it does not write them. Claude Code's MCP entry is made and removed by `claude mcp add` and `claude mcp remove`, since `~/.claude.json` is that tool's live state: the entry goes, and what Claude Code itself rewrites in that file, and the copies it keeps of it, are its own. What a tool records while a session runs stays with the tool: its conversations and transcripts, and the entries it keeps per project. And what the person approved inside a tool (hooks they trusted, tools they always allow) is theirs to withdraw there.

## What a connection check proves

Tools separates saved configuration, recent adapter contact and input delivery.
Applying setup says **Setup saved**; checking the configuration says
**Configuration checked**. Neither operation establishes a provider connection.
A fresh MCP request or verified hook callback records its adapter and process
birth, with contact expiring after five minutes. General activity and leases do
not establish contact. Details lists the evidence for each live session, so a
different session's callback cannot establish that session's readiness.

The managed Codex receiver and Claude channel refresh input readiness every
30 seconds while their input loop is working. Periodic refresh attempts are bounded to 250 ms; a refusal or timeout does not end the input transport. Receipts still must persist before ACK. Reports expire after 90 seconds;
an older process's report or receipt cannot make a replacement ready. Before
the first exact receipt the session says **Ready for messages**. **Receiving
messages** requires that receipt and current receiver evidence. Paused delivery, missing recent evidence and unavailable daemon state
have distinct labels. Ordinary MCP/hooks contact says **Connected · messages
wait for its next prompt**. For idle delivery, create a session with **Receive
messages while idle** enabled; setup cannot retrofit an existing provider
process. Start a fresh session after applying setup and follow only integration
prompts actually required by that provider.

**Check connections** separates configuration detection from daemon connectivity. It makes a bounded ping to the selected socket without starting a daemon. Per-adapter diagnostics distinguish missing or malformed configuration, disabled registrations, incomplete hook coverage, unrecognized wrappers and unavailable executables. Both `setup --health` (reading `$AGENTDOCKER_HOME/setup` directly, even when the daemon is down) and `agentdocker runtimes` (served by the daemon via a bounded read-only metadata reader that never materializes private snapshots or creates the setup directory) report when a setup attempt was tried for a tool and did not complete rather than showing `missing` alone: `setup --health` adds a `setup` check with status `incomplete` plus `unfinished_setup` on the runtime entry, and `agentdocker runtimes` prints a deduplicated summary beneath the table (and populates `unfinished_setup` in `--json`). Summaries distinguish `partly written` (`applying`, naming both `agentdocker setup --apply <id>` and `agentdocker setup --undo <id>`), `partly undone` (`undoing`, naming `agentdocker setup --undo <id>`) and `never written` (`refused`, or `prepared` stopped in preflight, naming the reason and next command). Read-only `prepared` previews and auxiliary receipts (`agentfile`, `git` hook, `shell`-only) do not shadow or fabricate tool setup attempts, and a newer `applied` or `undone` receipt covering the tool supersedes earlier failures. Configuration reads are limited to regular UTF-8 files up to 8 MiB; a FIFO does not wait for a writer. JSON output contains paths and fixed diagnostics, never configuration snapshots, arguments, environment values or parser excerpts.

MCP diagnostics recognize a direct `agentdocker mcp` launch and the `mcp --runtime <runtime>` arguments generated by setup, with the runtime value matching the tool being inspected. Unknown or different runtime names remain unverified. Other arguments and shell wrappers remain unverified, including commands that would only print help or fail argument parsing. This conservative check does not alter custom registrations.

An available executable is not a successful adapter call. Checks never execute configured commands or contact a model, and do not prove provider message consumption. Bare commands are checked against the inspecting process's PATH; relative paths need an explicit working directory. Claude user settings that disable hooks are reported, while project/managed settings may override them. Claude Code can use its complete hooks adapter without an optional MCP registration. These checks do not resolve every provider setting layer or certify that an available executable will run correctly. MCP approval remains controlled by the provider; setup does not preapprove tools.

The [local trial](LOCAL-TRIAL.md) requires a fresh real-provider round trip.

Provider configuration follows the installed CLI capabilities and the official [Codex MCP documentation](https://learn.chatgpt.com/docs/extend/mcp?surface=cli) and [Claude Code hooks reference](https://code.claude.com/docs/en/hooks). Packaging and signing are documented in [DISTRIBUTION-SETUP.md](DISTRIBUTION-SETUP.md).


CLI inventory also checks standard installation directories when a native app inherits a minimal PATH. Connection checks continue to use the inspecting process's actual PATH; finding a CLI in an inventory fallback does not validate a bare MCP command. Selecting a runtime explicitly inspects only that target, so an unrelated malformed desktop launcher does not block its setup preview. Codex desktop and ChatGPT have independent inventory rows without a supported setup adapter; the Codex CLI configuration is not treated as their connection health.

Codex hooks must belong to a configuration layer the running provider actually
loads. The delivery smoke keeps the hook configuration layer active and does not use
`--ignore-user-config`. Inline
`hooks.<event>` invocation overrides with invocation-only trust can run vetted
fixture hooks; this does not grant trust to installed user hooks. Keep configuration health unverified until
an actual callback is observed; this is separate from a passing MCP round trip.
For isolated trials, explicitly configure the MCP child's `AGENTDOCKER_HOME`,
`AGENTDOCKER_SOCKET` and `AGENTDOCKER_NO_AUTOSTART`: Codex filters the inherited
MCP environment. A provider's shell environment alone does not pin its MCP endpoint.
The activity adapter resolves physical checkout aliases, so macOS `/tmp` and
`/private/tmp` do not reject a report from the same directory. A different
checkout remains a mismatch. Codex interrupt hooks use its documented maximum
three-second timeout; other activity hooks retain a fifteen-second outer limit.

Claude Code inventory, connection checks, user hooks and guided setup respect
[`CLAUDE_CONFIG_DIR`](https://code.claude.com/docs/en/env-vars). A selected profile
uses `settings.json` and `.claude.json` inside that directory; without an
override the default is `~/.claude/settings.json` and `~/.claude.json`.
Saved delegated steps pin the selected profile directory at preview. Apply,
resume and undo set that profile only in the provider child process; a plan for
the default profile explicitly removes an inherited override from that child.
Changing the invoking shell's profile after preview does not redirect the saved
plan. Setup does not switch the profiles of existing provider sessions.

## Ordinary setup

Ordinary `setup <runtime>` persists a new plan before applying through the same
guarded flow as the app. A failed apply retains its receipt for review, resume or
undo. Repeated setup owns only its own changes; undo refuses later user edits.
Ordinary Claude setup refuses unverified MCP configuration or a missing CLI
needed for registration before writing hooks or skills; an explicit preview can
still offer hooks-only changes for review. Preview/apply remains available when
review before writing is preferred.
