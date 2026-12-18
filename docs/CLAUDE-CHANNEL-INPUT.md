# Claude channel input

AgentDocker has a Claude Code input adapter over MCP stdio. It offers
addressed messages from the durable inbox through Claude's channel interface,
including messages sent while no MCP request is running. The ordinary MCP
integration remains available for other providers.

This implementation uses Claude's research-preview channel contract. A fresh
Claude session must enable the MCP entry as a channel and satisfy its provider
consent and organization policy. Merely configuring MCP does not enable input.
See the [official channel contract](https://code.claude.com/docs/en/channels-reference).

After initialization and any session verification, the adapter waits one second
before its first queue offer. An offer written just before Claude registers its
channel handler can be lost. The settling interval narrows that race and the first
offer's repeat closes it: while no receipt has yet been seen on the channel,
an offer that has none after thirty seconds is written a second time, once,
under the same message id with `repeat: "true"` (a string: Claude Code drops a
notification whose meta values are not all strings) in its metadata, and the
delivery rule tells the model a repeat is the same message, acknowledged
once. From the first receipt on, the channel offers nothing twice: a missing
receipt pauses its queue visibly, and the session's lifecycle hooks then take
that queue over. At the next prompt or tool use, once receipt recovery has
looked for the message in the transcript and not found it, they deliver it as
hook context and acknowledge it when written, and every message behind it the
same way. The case this covers is a channel Claude never loaded, such as a session
restarted in place, which re-executes `claude` without the flag: every
offer is dropped without a word. A duplicate is possible only where the
transcript hides a message the model did see, and is preferred to silence.
Control and receipt requests remain responsive throughout. Neither the wait nor
the repeat is a readiness guarantee or a receipt.

## Launch from AgentDocker

For a new Claude session, open **New session** and choose Claude Code.
**Idle messages: On** is selected by default. You can turn it off for a terminal
session without the channel. Opening the form or choosing a supported provider
restores the On default. Complete Claude's channel consent in the terminal;
organization policy and tool permissions still apply. The CLI equivalent is:

```sh
agentdocker run --runtime claude-code --tty --claude-channel -- claude
```

This launch passes an inline MCP entry and the channel flag to the new process,
using AgentDocker's matching absolute CLI path. It sets the input-mode variable
on the managed parent so hooks cannot race channel delivery. The root `SessionStart` hook binds Claude's new session ID through atomic registration after verifying the process birth,
PID and checkout. An inherited agent ID alone cannot authorize the binding.
Subagent hooks cannot bind the root or recover its channel receipts; an existing
different session ID is retained. Windows hook ancestry uses the native process
table, including executable-suffixed shell wrappers. It does not write
provider configuration files or take over existing sessions. Claude may still
update its own usage counters. Other configured MCP entries remain available;
an explicit competing MCP/channel configuration or print-mode command is rejected
before launch. Provider consent and organization policy still apply.

## One entry for every session

Fresh setup generates `--claude-channel` in the Claude MCP entry, and the
inventory/setup checks recognize that exact form. The flag makes the adapter
available; it does not add a channel flag to an already running parent or accept
provider consent. The adapter also recognizes the opted-in parent launch flag;
`agentdocker setup --shell` previews a shell block for future terminal launches. Existing plain MCP entries remain valid and are preserved. Before
relaunching an existing session for idle input, ensure its actual entry includes
`--claude-channel`; the provider launch flag alone cannot enable a plain adapter.

With `--claude-channel` in a user-level MCP configuration, under
a session launched without the input-mode variable and the channel opt-in it
serves the ordinary MCP server (no channel capability, no offers, no owner
lock; the hooks adapter and the tools deliver the inbox as usual) and says so
on stderr, so the same entry fits a session started plainly and one started
for channel input. Only the launch decides.

**Reconnect here** in a Claude session's **Details** resumes an ended session.
Exit that session normally with `/exit`, select it under **Earlier sessions**,
and press the button. The app resumes the same conversation under its existing
agent record, retaining its queue, aliases, questions and cards. Its terminal
opens in the app for Claude's own channel consent. The matching inline MCP entry
and launch flags are supplied by the app; no handwritten environment command is
needed. Reconnect preserves the recorded executable, supported launch options
(including permission mode, tool allow/deny lists, strict MCP settings, model and
system prompt) and explicit launch environment. It replaces the session selector
with the recorded conversation and never resubmits the initial positional prompt.
The stored conversation ID must pass the same plain-ID validation as the daemon
before either client constructs its command. The owned AgentDocker channel entry
is rebuilt using the current CLI. Ambiguous or unsupported options and altered MCP
entries refuse before a launch; resume such a session explicitly with its
original configuration. External sessions registered without a command have no
launch options to recover and use provider configuration. The CLI's
`--claude <path>` explicitly replaces the executable.

The CLI alternative is `agentdocker reconnect <agent>`. A still-live process,
conflicting subscriber or uncertain persistence refuses the relaunch. A session
that was not launched with the channel needs reconnect and provider consent before
it receives idle input.

For an external relaunch outside the app, the registration path below applies.
A session that comes back as a new process takes up the record it ended
with: the hooks adapter names the session, and the daemon joins the new
process to the ended records of that session in the same checkout, once
their processes are gone. The record that ended last stays, with its id, its
direct conversation and its journal cursor; whatever was still queued for it,
for any earlier ended life of the session and for the new process's own
registration is one queue in durable sequence order with each message once, a
question an earlier life asked becomes its own, and every other id becomes an
alias. This applies only when the register/session-resumption eligibility rule
in [ARCHITECTURE.md](ARCHITECTURE.md#wire-protocol) is satisfied. A record whose
process still runs, or one that holds leases or has pending stale notices, is
left as it is. Eligible open channel memberships, opener and reviewer references
move in the same transaction; duplicate memberships collapse to one. A rewrite
that would create a self-review refuses the entire fold. File observations join by path, keeping the latest capture; conflicting
captures at the same time refuse the fold. The joined working set is bounded to
1,000 paths and 4 MiB of stored input. Its rewrite commits with the queue, aliases
and event, so a failed write leaves them all unchanged. Unreadable observations
still disable coordination. An initialized fresh input receiver
also stays separate: it may already have offered its queue head, so folding old
backlog in front would change delivery order. Its old queue remains retained.

So that the hooks get there first, the MCP server defers registration whenever
the parent session asked to resume (read via `procinfo::resume_request` from
the runtime's `ResumeSyntax` in `crates/core/src/runtime.rs` — for Claude Code,
`--resume <id>`, `-r <id>`, `-r=<id>`, `--resume=<id>`, a bare `--resume`
picker, `--continue` / `-c`, or `--from-pr`, skipping known valued flags and
stopping at `--`). At startup it polls once for a live record of its host
process (same pid and process birth, both known) naming one session. If found,
it registers naming that session and acquires channel ownership immediately.
Otherwise it stays unbound without calling `register` or acquiring the channel
owner lock, answers `initialize`, `ping` and `tools/list` immediately, and
polls for the hook record beside the transport (every 100 ms in pull mode, or
every 250 ms in the channel, for the first 10 s, then every 3 s while it
remains unbound). Once hooks register, it joins
that record, acquires channel ownership lazily (still held through any final
paused-status write), and reports `Ready` once `notifications/initialized` has
arrived. The wait policy is derived from setup state (user- and project-scope
hooks, or the OpenCode plugin): when hooks are installed, there is no
ten-second cutoff while waiting for the hook, and a `tools/call` that arrives
before the hook registers waits up to `HookBudgets::for_runtime(runtime).session_start`
and then returns JSON-RPC `-32000` rather than creating a sessionless record
that would split the session (`agentdocker setup --health` diagnoses a missing
hook). When hooks are not installed, a `tools/call` falls back to a sessionless
registration after a 2 s grace period, and the channel binds unverified after
its ten-second `ResumeVouch` deadline — logging the fallback on stderr so the
daemon's own guard keeps the earlier record separate. Each look at the daemon
is bounded by the transport timeout (without cancelling an in-flight
registration once a session is seen), and the hook's word is always followed
even when it differs from the command-line id; a command-line id is a claim and
is never registered as identity. Control calls and `ping` are served
throughout; no message is offered before readiness. A session started fresh
registers and binds at the handshake as it always did.

This is how a session started plainly is relaunched with channel input
without becoming a second agent: with the user-level entry carrying
`--claude-channel` (see above), start the same session again as

```sh
AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1 claude --resume <session-id> \
  --dangerously-load-development-channels server:agentdocker
```

from the same checkout, after the old process has exited. A managed launch
(`agentdocker run ...`) is a new supervised agent, not a resumption: a
supervised process is its supervisor's to bring back, and the daemon does
not fold a managed record into an unmanaged one or the reverse. A running
session cannot be given a channel; the relaunch is the whole of it.

## Manual local setup

Use a CLI that has the `--claude-channel` option. In a
disposable project, write a private MCP configuration using that CLI's absolute
path:

```json
{
  "mcpServers": {
    "agentdocker": {
      "command": "/absolute/path/to/agentdocker",
      "args": ["mcp", "--runtime", "claude-code", "--claude-channel"]
    }
  }
}
```

Start a fresh Claude session with the input-mode variable on the **parent
process**, and enable only this local development entry:

```sh
AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1 claude \
  --strict-mcp-config --mcp-config ./channel-mcp.json \
  --dangerously-load-development-channels server:agentdocker
```

Complete Claude's displayed consent for this trusted local server. The
development flag bypasses its channel allowlist for this entry; it does not
bypass organization policy or general tool permissions. The `--strict-mcp-config`
option limits which MCP entries load; it does not isolate the provider profile.
Existing sessions must be relaunched normally to load another configuration.
Plain reconfiguration alone does not transfer an old AgentDocker record's
queue. The **Reconnect here** flow described above resumes an eligible ended
record with its conversation and queue; it refuses live or unsafe cases.
Do not restart a working session merely to make the indicator green.

A trial against the provider uses an owned `CLAUDE_CONFIG_DIR` and a private daemon
home and socket, and reuses existing authentication only in the child environment.
It does not edit the user's existing provider profile or restart their working
sessions.

From a separate client targeting the same daemon, send to the registered agent:

```sh
agentdocker send --from user --to <agent-name-or-id> "Your message"
```

Peer `send_message` calls and these user sends enter the same durable inbox and
channel path. Direct typing into Claude's terminal belongs to Claude's own input
handling.

## Delivery and recovery

The adapter waits for MCP initialization, then offers one queued envelope with
its complete JSON payload and stable `message_id`, `from_agent`, `kind`,
`sent_at`, `destination` and optional `reply_to` metadata. The model can acknowledge
received IDs using `acknowledge_messages`. Lifecycle hooks also recover a forgotten
ACK when the current session's provider transcript records the exact complete
channel body and metadata followed by a real assistant response: in its parent
chain, or, with Claude Code 2.1.299 or later (whose responses name the turn's
prompt snapshot, written before a channel input that arrived for that turn, as
their parent), any later main-chain response in the same session, which was made
with the input in its context. This accepts both idle channel input and a busy
`queued_command` attachment; an input without a later response is insufficient. The receipt commits
before removing the queue head. It confirms input receipt, not task completion.
Replies use `send_message` to the envelope's `reply_destination` with
`reply_to=message_id`, so project/channel responses appear in their original chat.
A terminal-only response is not an app reply.
The legacy lifecycle-hook path carries the same complete envelope and reply
destination, with IDs and routing intact. Hooks alone still require a provider prompt/tool boundary and cannot
wake a plain idle session.

Automatic recovery first reads a 2 MiB suffix, then at most one additional
2 MiB history window if the head's evidence is older. A private per-agent cursor
keeps only the file identity, process/session generation, head ID and offset;
successive hook boundaries advance with a 1 MiB overlap. Changes of head,
generation or source, and truncation, reset the scan. No historical proof is
trusted without rereading it. Each proof is limited to 4,096 records after its
candidate ID, within a 250 ms recovery budget inside the
hook budget. It requires the
current process generation and session, and rejects provider errors, synthetic
responses, responses written before the input, sidechains, changed bodies and malformed metadata.
No transcript content is retained. Missing hooks, unknown provider formats,
ambiguous UUIDs and proof chains too large for a window keep the explicit-ACK
fallback and queued input. Recovery clears at most one verified head per hook
boundary; a deep backlog is not consumed in a burst.

A final text-only response may not be visible when `Stop` runs. The hook schedules
one bounded receipt helper after returning control: a per-agent lock, three-second
lifetime and three delayed proof attempts. Each attempt rechecks the actual PID
birth time, registered generation, session and channel ownership. It uses the
same exact-body proof and receipt-before-ACK ordering; it neither submits a prompt
nor fabricates a hook/contact/activity event. Unknown or absent proof stays queued.

A stdout write never removes an inbox message. Until a verified receipt,
delivery is unconfirmed. Claude may silently ignore a channel that was not
enabled; after 30 seconds without a receipt (a session's first offer excepted,
below) the adapter reports a durable delivery pause naming the outstanding
message. That state appears in session
details and send-readiness warnings. It stays paused through periodic refreshes
until that message leaves the queue; fresh transport contact alone does not
clear it. A failed or stalled diagnostic write is bounded and retried, without
blocking the receipt/control path or offering the message again. The one
exception is a session's first offer, which may have been written before
Claude registered its channel handler: while no receipt has been accepted on
the channel, an offer 30 seconds without one is written a second time, once,
under the same `message_id` and with `repeat: "true"` in its metadata, and the
pause is reported only after the next 30 seconds pass without a receipt. A
receipt the daemon accepts, whichever message it names and whether or not it
was offered on this channel, ends the exception: later offers and diagnostic
retries never repeat a message.
The message remains recoverable through a non-draining CLI inbox read.
The channel MCP hides and refuses `read_inbox` and `wait_for_messages` so the
model receives input through the channel queue. Reconnects offer the same
unacknowledged ID again, so consumers must deduplicate IDs.

In channel mode, `ask_human` posts the question and immediately returns
`posted: true` with its `question_id`. It does not return the answer a second
time through its tool response. Finish the current turn while waiting; the
human answer arrives through the normal channel queue with `reply_to` naming
that question. Acknowledge its message ID after receiving its complete content.
Other providers and ordinary MCP mode retain their blocking question tool.

Who reads the queue is decided under the delivery gates, a bounded set of
lock files in the channel ownership folder. An adapter takes them before its
owner locks and lets them go once it owns the session. A hook takes them before
it looks at the owner locks and keeps them until its output is written and
acknowledged. So no adapter can begin to serve, or read the queue, while a
hook that found none is delivering, and a hook's look can never make a starting
adapter fail. The hooks read the queue only on proof:

- every owner lock is free while they hold the gates: they deliver everything,
  whatever pause the record keeps;
- the adapter instance that holds the lock wrote a receipt-missing pause (each
  adapter writes a random token into its lock files, and its pause names it):
  they deliver that one stalled message, and only while it heads the queue. A
  receipt that removes it meanwhile can repeat it, never a message behind it,
  and while an adapter keeps stalling the hooks take at most one
  already-stalled message per eligible hook.

An owner that has not said it stalled, a pause from an earlier adapter of the
same provider process, and ownership that cannot be read all keep the queue for
the channel. In the last case each hook says on stderr, and the session's
context says at its start and on each prompt, that delivery cannot be decided;
its messages stay queued until it can be. The parent's opt-in does not hold the
hooks back by itself. Activity and lease operations continue through hooks.

A start that finds its provider process's lock held under the gates is a
duplicate MCP entry: it reports nothing and exits with an explicit error. Only
a start that holds its provider generation's process lock may report a failure,
`The Claude channel adapter could not start: <cause>. The session's hooks
deliver its messages.`, and it holds that lock and the gates until the report
is made. A start that cannot establish ownership (no provider process or
generation, an unusable gate or lock file) reports nothing, since an owner may
be serving behind the fault. These guarantees hold among adapters and hooks of
this version. One from before it, still running across an upgrade, takes no
gate and writes no token, so it is served on a best-effort basis, and a
downgrade is not supported. On Windows a held lock cannot be read, so a held
owner's state there counts as unknown.

The channel transport permits eight concurrent ordinary RPC calls. Extra
requests receive a visible retryable capacity error. A separate control path
keeps initialization, ping and explicit receipts available while other tools
wait. Input frames are limited to 1 MiB; daemon polls/control requests have a
two-second deadline and output has a five-second write deadline. Bounded
dedicated stdio workers keep blocked pipes out of Tokio's runtime shutdown.
Addressed inboxes retain the daemon's 1,000-message/4 MiB admission limits.

## Transport checks

`scripts/claude_channel_smoke.py` exercises actual daemon and MCP processes:
initialization gating, single-owner detection, retained offers, request pressure,
receipts during waiting calls, daemon/MCP restart, idle transport offers, and
broken or unread stdout. It speaks MCP itself; passing it does not prove that a
Claude model received or acted on a message.

## Durable delivery status

Explicit channel acknowledgements persist a receipt before removing input from
the queue. Iced shows the actual queue count and last receipt; a failed channel
retains a bounded pause reason. **Review delivery** shows that reason and recent
saved logs without changing the queue or current draft. Paused sessions remain
in **Needs input** after exit. An unavailable count is not shown as zero; a
disconnected window labels cached status. A receipt is not permission to act.

## Channel ownership

Channel ownership uses both the agent ID and the provider process generation.
If SessionStart folds an uninitialized registration before its channel starts
input, a second MCP entry still cannot acquire another channel under the new
canonical ID. Hooks check the process lock too, under the same gates. A channel that has already
initialized is not folded behind its offered head.
`claude_channel_smoke.py --resume` checks this boundary and the
initialized-receiver refusal using real daemon/MCP processes with fixture
provider processes. It does not prove model idle wake or actual Claude startup
ordering.

## Board cards on resumption

When an eligible identity folds, a card's typed assignee and creator migrate with
it. Card text, column, timestamps and archive state stay unchanged; resumption
never grants or renews a task lease. A still-held lease continues to refuse the
fold, and a lapsed hold requires explicit recovery.
