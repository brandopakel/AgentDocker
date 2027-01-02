//! Whether an agent can receive input now, and the one thing that would
//! change that. [`decide`] is the only place the provider block, the
//! receiver evidence and the kind of session are put together: the daemon's
//! send result, `ps`, the MCP tools and the desktop all render its
//! [`Decision`], so a label, a short hint and the long guidance never name
//! different fixes for the same session.
mod repairs;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{AgentId, AgentRecord, HUMAN_RUNTIME, InputReadiness, ProviderIssueKind};

/// Where an agent stands for input. The first that applies, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The session has ended; what was queued for it is kept.
    Ended,
    /// Its provider is limited or signed out. Takes precedence over any
    /// receiver evidence: a ready receiver cannot erase a limit.
    ProviderBlocked(ProviderIssueKind),
    /// Its receiver paused delivery for this process.
    Paused,
    /// Its receiver reported for this process and has gone quiet.
    Silent,
    /// Live, and nothing of this process has ever reached AgentDocker
    /// ([`crate::input::unreachable`]).
    Unreachable,
    /// It reads only when it checks in: a browser agent from the remote
    /// connector, or a session known by its key alone that nothing has been
    /// heard from for [`crate::agent::SESSION_PRESENCE`].
    AwaitsCheckIn,
    /// An Antigravity CLI session whose process has had no turn yet: its
    /// hooks run only during a turn, so until a first prompt runs in its
    /// terminal its hooks have not registered and any armed standby is not
    /// listening.
    AwaitsFirstPrompt,
    /// A managed Claude Code session launched on an owned PTY with the
    /// AgentDocker channel flag that has not yet reported input delivery for
    /// its current process generation (it is sitting at Claude's startup
    /// channel-consent prompt until the person attaches and accepts).
    AwaitsChannelConsent,
    /// In touch, but nothing wakes it while it is idle: it takes messages
    /// at its next prompt or turn, or its own read.
    WaitsForPrompt,
    /// A current receiver; `receiving` once a receipt from this process
    /// says one was taken.
    Ready { receiving: bool },
    /// A current receiver holding its next input while the person types in
    /// its terminal ([`crate::typing`]); it takes it once they stop.
    HeldForTyping,
    /// A current PTY channel holding wake injection because an unsent user
    /// draft stands in its terminal composer past typing quiet.
    HeldForDraft,
    /// Its turn-end hook waits for a message, which wakes it
    /// ([`crate::agent::Standby`]).
    StandingBy,
    /// Armed to stand by, and its standby ran out or was cut with none
    /// begun since ([`crate::agent::standby_clock`]): it no longer
    /// listens, whatever its last words on its own screen say.
    StandbyEnded,
    /// A committed `pause` notice missed at least one mid-turn tool boundary.
    PauseUnreached,
    /// A committed `resume` notice missed at least one mid-turn tool boundary.
    ResumeUnreached,
    /// An ordinary message has waited at least 30 seconds and missed at least
    /// three consecutive mid-turn tool boundaries.
    WaitingTurnEnd,
}

impl State {
    /// The words for it, the same on every surface.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ended => "Session ended",
            Self::ProviderBlocked(kind) => kind.label(),
            Self::Paused => "Not receiving messages",
            Self::Silent => "Not heard from recently",
            Self::Unreachable => "Can't receive messages",
            Self::AwaitsCheckIn => "Waits until it checks in",
            Self::AwaitsFirstPrompt => "Waiting for its first prompt · type \"ready\"",
            Self::AwaitsChannelConsent => "Waiting for you to accept Claude's prompt",
            Self::WaitsForPrompt => "Messages may wait for its next prompt",
            Self::Ready { receiving: false } => "Ready for messages",
            Self::Ready { receiving: true } => "Receiving messages",
            Self::HeldForTyping => "Waiting for the person to stop typing",
            Self::HeldForDraft => "Waiting for an unsent draft in its composer",
            Self::StandingBy => "Standing by for messages",
            Self::StandbyEnded => "Standby ended: not listening",
            Self::PauseUnreached => "Pause did not reach this session",
            Self::ResumeUnreached => "Resume did not reach this session",
            Self::WaitingTurnEnd => "Messages waiting until its turn ends",
        }
    }

    /// The words for it on `agent`'s row, with its standby's clock where
    /// it has one: how long it still listens, or how long ago it stopped.
    /// The clock is read at `now`, so a surface that redraws shows it move.
    pub fn words(self, agent: &AgentRecord, now: DateTime<Utc>) -> String {
        if agent.controller_release_missing && agent.status.is_live() {
            return format!(
                "{} · Receiver version removed. Reopen this session with the current installation.",
                self.label()
            );
        }
        use crate::agent::{StandbyClock, standby_clock};
        if self == Self::Paused
            && let Some(pause) = agent
                .pty_channel
                .as_ref()
                .and_then(|pty| pty.paused_for(agent.process_started_at))
        {
            return format!("{} · {}", self.label(), pause.kind.words());
        }
        match (self, standby_clock(agent, now)) {
            (Self::StandingBy, Some(clock @ StandbyClock::Listening { .. })) => {
                format!("{} · {}", self.label(), clock.words(now))
            }
            (Self::StandbyEnded, Some(clock @ StandbyClock::Ended { .. })) => {
                format!("Standby {}: not listening", clock.words(now))
            }
            (Self::WaitsForPrompt, None)
                if let Some(standby) = agent.standby.as_ref().filter(|s| s.bound_secs > 0) =>
            {
                let span = crate::agent::clock_span(chrono::Duration::seconds(
                    i64::try_from(standby.bound_secs).unwrap_or(i64::MAX),
                ));
                format!("{} · stands by {span} after turn", self.label())
            }
            _ => self.label().to_owned(),
        }
    }

    /// Whether a message sent now needs the sender's attention: anything
    /// but a ready receiver, or one that takes it once the person stops
    /// typing.
    pub fn needs_attention(self) -> bool {
        !matches!(self, Self::Ready { .. } | Self::HeldForTyping)
    }
}

/// The one thing that would get a session taking messages. Exactly one
/// per state and runtime ([`decide`]); a command or a session id rides
/// with it so every surface can name the same one.
///
/// On the wire it is `{"kind": "<snake_case>", ...}`; a kind this build
/// does not know, or a payload it cannot use, reads as [`Fix::Other`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fix {
    /// Reopen a live Claude Code conversation with its channel, or bring
    /// back an eligible ended session through the daemon.
    Reconnect {
        command: String,
        /// The daemon owns the relaunch and supplies its own channel.
        /// Older send results carried only the command.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        via_daemon: bool,
    },
    /// Write the runtime's AgentDocker setup (`agentdocker setup
    /// <runtime>`), then restart the session so it loads it.
    SetupThenReconnect,
    /// Resume the Codex conversation from its project folder.
    CodexResume { session: String },
    /// Start a Codex from Launch agent, which takes messages live.
    LaunchLive,
    /// Resume delivery once the provider is back.
    WaitForProvider,
    /// Review the paused delivery before reconnecting it.
    ReviewDelivery,
    /// A held message needs the person's review before delivery can resume.
    ReviewRetained,
    /// Nothing can wake it: the agent's own read of its inbox takes them.
    ReadInbox,
    /// It takes them when it checks in; nothing to do.
    WaitForCheckIn,
    /// Type a first line in the Antigravity CLI's terminal so its first
    /// turn runs, its hooks register and its standby can listen.
    TypeFirstPrompt,
    /// Claude is waiting for consent in the terminal used to reconnect.
    AcceptInTerminal,
    /// Attach to the session's managed terminal (puts the person in front of
    /// Claude's prompt without typing or accepting anything for them).
    Attach { command: String },
    /// Quit the unwrapped session and reopen the same conversation through
    /// AgentDocker's live channel (`agentdocker agy -- --conversation <id>` or
    /// `agentdocker codex --resume <uuid>`). When `standby_bound_secs` is
    /// `Some`, the session already stands by for that bound after each turn,
    /// so every surface offers the command as an upgrade to unbounded wake
    /// rather than saying it cannot be woken.
    StartLiveChannel {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standby_bound_secs: Option<u64>,
    },
    /// A person can arm the current session's turn-end hook without a restart.
    ArmStandby { command: String },
    /// Interrupt the session's active turn in its terminal so queued messages
    /// or a pause/resume notice arrive right away.
    InterruptTurn {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach_command: Option<String>,
    },
    /// Nothing to do, or nothing here can do it.
    None,
    /// A fix from a newer daemon.
    Other,
}

impl<'de> Deserialize<'de> for Fix {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Tolerant: a newer kind, or a payload this build cannot show
        // safely, never turns a committed send into a decode failure.
        let value = serde_json::Value::deserialize(deserializer)?;
        let field = |name: &str| {
            value
                .get(name)
                .and_then(serde_json::Value::as_str)
                .filter(|text| {
                    !text.is_empty() && text.chars().all(crate::send_readiness::plain_character)
                })
                .map(str::to_owned)
        };
        Ok(
            match value.get("kind").and_then(serde_json::Value::as_str) {
                Some("reconnect") => {
                    field("command").map_or(Self::Other, |command| Self::Reconnect {
                        command,
                        via_daemon: value
                            .get("via_daemon")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    })
                }
                Some("setup_then_reconnect") => Self::SetupThenReconnect,
                Some("codex_resume") => {
                    field("session").map_or(Self::Other, |session| Self::CodexResume { session })
                }
                Some("launch_live") => Self::LaunchLive,
                Some("wait_for_provider") => Self::WaitForProvider,
                Some("review_delivery") => Self::ReviewDelivery,
                Some("review_retained") => Self::ReviewRetained,
                Some("read_inbox") => Self::ReadInbox,
                Some("wait_for_check_in") => Self::WaitForCheckIn,
                Some("type_first_prompt") => Self::TypeFirstPrompt,
                Some("accept_in_terminal") => Self::AcceptInTerminal,
                Some("attach") => {
                    field("command").map_or(Self::Other, |command| Self::Attach { command })
                }
                Some("start_live_channel") => {
                    let standby_bound_secs = match value.get("standby_bound_secs") {
                        None | Some(serde_json::Value::Null) => Some(None),
                        Some(v) => v.as_u64().filter(|&secs| secs > 0).map(Some),
                    };
                    match (field("command"), standby_bound_secs) {
                        (Some(command), Some(standby_bound_secs)) => Self::StartLiveChannel {
                            command,
                            standby_bound_secs,
                        },
                        _ => Self::Other,
                    }
                }
                Some("arm_standby") => field("command")
                    .filter(|command| repairs::valid_standby_command(command))
                    .map_or(Self::Other, |command| Self::ArmStandby { command }),
                Some("interrupt_turn") => {
                    let attach_command = match value.get("attach_command") {
                        None | Some(serde_json::Value::Null) => Some(None),
                        Some(_) => field("attach_command").map(Some),
                    };
                    match (field("key"), attach_command) {
                        (Some(key), Some(attach_command)) => Self::InterruptTurn {
                            key,
                            attach_command,
                        },
                        _ => Self::Other,
                    }
                }
                Some("none") => Self::None,
                _ => Self::Other,
            },
        )
    }
}

/// The decision about one agent: where it stands and the one fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub state: State,
    pub fix: Fix,
}

/// Decide whether `agent` can receive input now and what one thing would
/// change that. `provider_block` is the kind of the provider block that
/// affects it, if any ([`provider_issue`]).
pub fn decide(
    agent: &AgentRecord,
    now: DateTime<Utc>,
    provider_block: Option<ProviderIssueKind>,
) -> Decision {
    decide_with(agent, now, provider_block, &[], &|_| false)
}

/// Decide for a snapshot, including off-screen records that can block a
/// provider or shadow a name.
pub fn decide_among<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord>,
    now: DateTime<Utc>,
) -> Decision {
    let all: Vec<_> = agents.into_iter().collect();
    decide_in(agent, all.iter().copied(), now, |_| false)
}

/// The complete list reply, including retired identities. Only an exact
/// alias shadows a reference. Aliases do not take part in prefix matching.
pub fn decide_in<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    now: DateTime<Utc>,
    alias_shadows: impl Fn(&str) -> bool,
) -> Decision {
    let blocked = provider_issue(agent, agents.clone());
    decide_with(agent, now, blocked, agents.clone(), &|word| {
        alias_shadows(word) || repairs::shadowed(agent, word, agents.clone().into_iter())
    })
}

/// A send already has the provider block and the authoritative registry.
/// Only look up a live target if this decision actually names one.
pub fn decide_with<'a>(
    agent: &AgentRecord,
    now: DateTime<Utc>,
    provider_block: Option<ProviderIssueKind>,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    shadowed: &dyn Fn(&str) -> bool,
) -> Decision {
    let state = state(agent, now, provider_block);
    Decision {
        fix: fix_among(agent, state, agents, shadowed),
        state,
    }
}

/// The kind of the provider block among `agents` that affects `agent`.
pub fn provider_issue<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord>,
) -> Option<ProviderIssueKind> {
    crate::provider_block(agent, agents)
        .and_then(|(_, state)| state.issue.as_ref())
        .map(|issue| issue.kind)
}

/// Environment variable that opts a managed Claude Code launch into
/// AgentDocker's channel input adapter.
pub const CLAUDE_CHANNEL_INPUT_ENV: &str = "AGENTDOCKER_CLAUDE_CHANNEL_INPUT";

/// Environment variable that opts a managed Codex launch into AgentDocker's
/// `codex-input` bridge.
pub const CODEX_INPUT_ENV: &str = "AGENTDOCKER_CODEX_INPUT";

/// `--dangerously-load-development-channels server:agentdocker`, as one
/// argument or two, before any `--` that ends the flags. A prompt that
/// mentions the words is after `--` or is not a flag position.
pub fn claude_channel_flag_names_us(argv: &[String]) -> bool {
    const FLAG: &str = "--dangerously-load-development-channels";
    let mut arguments = argv.iter().skip(1).take_while(|a| a.as_str() != "--");
    while let Some(argument) = arguments.next() {
        let value = if argument.as_str() == FLAG {
            arguments.next().map(String::as_str)
        } else {
            argument
                .strip_prefix(FLAG)
                .and_then(|rest| rest.strip_prefix('='))
        };
        if value.is_some_and(|value| value.split(',').any(|entry| entry == "server:agentdocker")) {
            return true;
        }
    }
    false
}

/// Whether the person can open `agent`'s daemon-owned terminal with
/// `agentdocker attach` (or the app's **Attach** button).
pub fn can_attach(agent: &AgentRecord) -> bool {
    agent.status.is_live() && agent.managed && agent.spec.tty && !agent.spec.in_pane
}

/// The `agentdocker attach` command targeting `agent` (by name when plain,
/// otherwise by its id).
pub fn attach_command(agent: &AgentRecord) -> String {
    let target = if crate::identity::plain_session_id(&agent.spec.name) {
        agent.spec.name.as_str()
    } else {
        agent.id.as_str()
    };
    format!("agentdocker attach {target}")
}

/// The one-line `agentdocker reconnect` command for an ended session, using
/// its name when unambiguous within `agents`, otherwise its short id. Returns
/// `None` if either the record's id or resolved reference contains non-plain
/// shell characters.
pub fn reconnect_command<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
) -> Option<String> {
    if !crate::identity::plain_session_id(agent.id.as_str()) {
        return None;
    }
    let target = crate::identity::reconnect_reference(agent, agents, cfg!(windows));
    crate::identity::plain_session_id(&target).then(|| format!("agentdocker reconnect {target}"))
}

/// The one-line stderr notice printed when a detached non-Claude session is
/// brought back through `agentdocker reconnect --detach` or a non-TTY call.
pub fn reconnected_attach_notice(agent: &AgentRecord) -> String {
    format!(
        "Reconnected {}; {} takes you to it; Ctrl-] leaves it running.",
        agent.spec.name,
        attach_command(agent),
    )
}

/// The single sentence explaining a Claude Code session waiting at Claude's
/// startup prompt, shared by `reconnect`'s stderr line, a repeat
/// `resume_session` refusal, `ps --input-details`, and the desktop app's tip.
pub fn claude_prompt_notice(attach_command: &str) -> String {
    format!(
        "The session is waiting for you to accept Claude's prompt; {attach_command} takes you to it; Ctrl-] leaves it running."
    )
}

const TERMINAL_PROMPT: &str = "Its prompt is in the terminal where you brought it back.";

pub fn claude_prompt_for(agent: &AgentRecord) -> String {
    if agent.terminal_reconnect {
        format!("{}. {TERMINAL_PROMPT}", State::AwaitsChannelConsent.label())
    } else {
        claude_prompt_notice(&attach_command(agent))
    }
}

/// The `Fix::InterruptTurn` for `agent`, naming `Esc` and carrying
/// `agentdocker attach <name>` when the session runs on an attachable
/// daemon-owned PTY.
pub fn interrupt_turn_fix(agent: &AgentRecord) -> Fix {
    Fix::InterruptTurn {
        key: "Esc".to_owned(),
        attach_command: can_attach(agent).then(|| attach_command(agent)),
    }
}

/// The single instruction for ending a running turn so queued messages or a
/// lifecycle notice arrive at once, shared across `ps`, the desktop app and
/// `agentdocker pause`.
pub fn interrupt_turn_notice(key: &str, attach_command: Option<&str>, name: &str) -> String {
    match attach_command {
        Some(command) => format!("{command}, then press {key}"),
        None => format!("Press {key} in {name}'s terminal: its turn ends and the message arrives"),
    }
}

/// The one-line message shown when another live process attempts to resume a
/// conversation already live under `live`. Names the live session and points
/// the person to it rather than asking them to stop it first.
pub fn live_session_duplicate_message(live: &AgentRecord) -> String {
    let name = live.spec.name.as_str();
    if can_attach(live) {
        format!(
            "this conversation is already live as {name}; {} takes you to it.",
            attach_command(live)
        )
    } else {
        format!("this conversation is already live as {name}; return to that session to use it.")
    }
}

/// The single sentence for a session started or resumed without a receiver
/// that can wake it while idle, shared verbatim across the session's own
/// terminal (first-turn hook), `ps --input-details`, and the desktop app.
pub fn no_idle_wake_notice(command: &str) -> String {
    format!(
        "A message cannot wake this session while it is idle; it waits until you type here. To be woken by messages, quit it and run: `{command}`"
    )
}

/// The single first-turn line for an Antigravity session running outside
/// `agentdocker agy` that kept an armed standby across resume: names the
/// standby bound and the command for unbounded live wake.
pub fn standby_limit_notice(bound_secs: u64, command: &str) -> String {
    let span = crate::agent::clock_span(chrono::Duration::seconds(
        i64::try_from(bound_secs).unwrap_or(i64::MAX),
    ));
    format!(
        "This session stands by for messages for {span} after each turn. For wake with no limit, quit it and run: `{command}`"
    )
}

/// What a session's first-turn hook prints in its own terminal, derived from
/// [`decide`] on the registered record so the hook and `ps` share one rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirstTurnNotice {
    /// Neither a live receiver nor an armed standby: messages wait until the
    /// person types in the terminal.
    NoIdleWake { command: String },
    /// Running outside `agentdocker agy` with a carried standby bound: wakes
    /// via standby for `bound_secs`, offered the command for wake with no limit.
    StandbyLimit { bound_secs: u64, command: String },
}

impl FirstTurnNotice {
    pub fn message(&self) -> String {
        match self {
            Self::NoIdleWake { command } => no_idle_wake_notice(command),
            Self::StandbyLimit {
                bound_secs,
                command,
            } => standby_limit_notice(*bound_secs, command),
        }
    }
}

/// Whether `agent` (with its already-computed `decision`) is a live, unmanaged
/// guided-start session that cannot be woken while idle because it was started
/// outside AgentDocker's live channel (used by both `first_turn_notice` and
/// the `agentdocker ps` shell-wrapper footer).
pub fn is_deaf_typed_launch(agent: &AgentRecord, decision: &Decision) -> bool {
    if !agent.status.is_live() || agent.managed || decision.state != State::WaitsForPrompt {
        return false;
    }
    if agent
        .standby
        .as_ref()
        .is_some_and(|standby| standby.bound_secs > 0)
    {
        return false;
    }
    decision.typed_launch()
}

/// The decision itself distinguishes a plain launch from an ended
/// session's reconnect. Never use the spelling of a shell command as state.
impl Decision {
    fn typed_launch(&self) -> bool {
        self.state == State::WaitsForPrompt
            && matches!(
                self.fix,
                Fix::Reconnect {
                    via_daemon: false,
                    ..
                } | Fix::StartLiveChannel {
                    standby_bound_secs: None,
                    ..
                } | Fix::LaunchLive
                    | Fix::ArmStandby { .. }
            )
    }
}

/// The first-turn terminal notice for `agent`, derived from [`decide`] on
/// `agent` with this turn's hook contact applied (so an Antigravity session on
/// its first turn evaluates to the same `WaitsForPrompt` decision `ps` sees
/// right after the hook returns).
///
/// `has_unreported_channel` is `true` when the current process is already
/// launched with its live receiver (e.g. Claude's channel flag before MCP
/// connects, `agy` under `agentdocker agy` before PTY bind, or Codex with a
/// bound external receiver before its first report).
pub fn first_turn_notice(
    agent: &AgentRecord,
    now: DateTime<Utc>,
    has_unreported_channel: bool,
) -> Option<FirstTurnNotice> {
    if !agent.status.is_live() || agent.managed || has_unreported_channel {
        return None;
    }
    let mut observed = agent.clone();
    if let Some(born) = observed.process_started_at {
        observed.adapter_contacts.insert(
            crate::AdapterKind::Hooks,
            crate::AdapterContact {
                process_started_at: born,
                observed_at: now,
            },
        );
    }
    let decision = decide(&observed, now, None);
    if decision.state != State::WaitsForPrompt {
        return None;
    }
    match &decision.fix {
        Fix::StartLiveChannel {
            command,
            standby_bound_secs: Some(bound_secs),
        } => Some(FirstTurnNotice::StandbyLimit {
            bound_secs: *bound_secs,
            command: command.clone(),
        }),
        Fix::StartLiveChannel {
            command,
            standby_bound_secs: None,
        }
        | Fix::Reconnect { command, .. }
            if is_deaf_typed_launch(&observed, &decision) =>
        {
            Some(FirstTurnNotice::NoIdleWake {
                command: command.clone(),
            })
        }
        _ => None,
    }
}

/// Full one-line fix notice for the desktop app's row tooltip and inspector,
/// from the same core sentences used by the CLI and session terminal hooks.
pub fn fix_notice(decision: &Decision) -> Option<String> {
    match (&decision.state, &decision.fix) {
        (_, Fix::AcceptInTerminal) => Some(TERMINAL_PROMPT.to_owned()),
        (State::AwaitsChannelConsent, Fix::Attach { command }) => {
            Some(claude_prompt_notice(command))
        }
        (
            State::WaitsForPrompt,
            Fix::StartLiveChannel {
                command,
                standby_bound_secs: Some(bound_secs),
            },
        ) => Some(standby_limit_notice(*bound_secs, command)),
        (
            State::WaitsForPrompt,
            Fix::StartLiveChannel {
                command,
                standby_bound_secs: None,
            },
        ) => Some(no_idle_wake_notice(command)),
        (State::WaitsForPrompt, Fix::Reconnect { command, .. }) if decision.typed_launch() => {
            Some(no_idle_wake_notice(command))
        }
        _ => None,
    }
}

/// Whether `agent` is a live Claude Code session on a supervised PTY or in the person's terminal
/// launched with the AgentDocker channel flag that has not yet reported
/// `input_delivery` for its current `process_started_at`.
///
/// Covers `Unverified`, `Unreachable`, and prior-run `Stale` (since
/// `begin_run` does not clear `input_delivery`), while never masking a
/// current-run `Stale`, `Paused`, `Ready`, `ProviderBlocked`, or `Ended`
/// decision.
pub fn claude_awaits_channel_consent(agent: &AgentRecord) -> bool {
    agent.status.is_live()
        && agent.spec.runtime == "claude-code"
        && ((agent.managed && agent.spec.tty) || (agent.terminal_reconnect && !agent.managed))
        && !agent.spec.in_pane
        && agent
            .spec
            .env
            .get(CLAUDE_CHANNEL_INPUT_ENV)
            .map(String::as_str)
            == Some("1")
        && claude_channel_flag_names_us(&agent.spec.command)
        && !agent
            .input_delivery
            .as_ref()
            .is_some_and(|delivery| Some(delivery.process_started_at) == agent.process_started_at)
}

/// Whether `agent` is a live Antigravity CLI process that has had no turn
/// yet: none of its turn-only observations (hook contact, reported model or
/// a standby wait/end) has happened for its current `process_started_at`.
fn antigravity_awaits_first_prompt(agent: &AgentRecord) -> bool {
    let Some(born) = agent.process_started_at else {
        return false;
    };
    agent.spec.runtime == "antigravity"
        && agent.status.is_live()
        && !agent
            .adapter_contacts
            .get(&crate::AdapterKind::Hooks)
            .is_some_and(|contact| contact.process_started_at == born)
        && !agent
            .reported_model
            .as_ref()
            .is_some_and(|model| model.observed_at >= born)
        && !agent.standby.as_ref().is_some_and(|standby| {
            standby
                .standing_by
                .as_ref()
                .is_some_and(|standing| standing.born == born)
                || standby.ended.as_ref().is_some_and(|ended| ended.at >= born)
        })
}

fn missed_delivery_state(agent: &AgentRecord, now: DateTime<Utc>) -> Option<State> {
    let missed = agent.missed_delivery.as_ref()?;
    if !missed.current_for(agent) {
        return None;
    }
    match missed.kind.as_str() {
        "pause" if missed.consecutive >= 1 => Some(State::PauseUnreached),
        "resume" if missed.consecutive >= 1 => Some(State::ResumeUnreached),
        _ if missed.consecutive >= crate::agent::MISSED_BOUNDARY_THRESHOLD
            && (now - missed.oldest_waiting_at).num_seconds()
                >= crate::agent::MISSED_BOUNDARY_MIN_AGE_SECS =>
        {
            Some(State::WaitingTurnEnd)
        }
        _ => None,
    }
}

fn state(
    agent: &AgentRecord,
    now: DateTime<Utc>,
    provider_block: Option<ProviderIssueKind>,
) -> State {
    if !agent.status.is_live() {
        return State::Ended;
    }
    // The person reads in the app; nothing about a provider applies.
    if agent.spec.runtime == HUMAN_RUNTIME {
        return State::Ready { receiving: false };
    }
    if let Some(kind) = provider_block {
        return State::ProviderBlocked(kind);
    }
    match InputReadiness::for_agent(agent, now) {
        InputReadiness::SessionEnded => State::Ended,
        InputReadiness::Paused => State::Paused,
        InputReadiness::Stale if claude_awaits_channel_consent(agent) => {
            State::AwaitsChannelConsent
        }
        InputReadiness::Stale => State::Silent,
        InputReadiness::Unreachable if claude_awaits_channel_consent(agent) => {
            State::AwaitsChannelConsent
        }
        InputReadiness::Unreachable => State::Unreachable,
        // No process here whose receiver could be waited for: it reads
        // when it is next used, not at a prompt of ours.
        InputReadiness::Unverified
            if agent.via_connector()
                || agent.session_absent(now)
                || agent.spec.runtime == "opencode" =>
        {
            State::AwaitsCheckIn
        }
        // Armed, and no longer listening: said as that, not as a session
        // that was never going to be woken.
        InputReadiness::Unverified
            if matches!(
                crate::agent::standby_clock(agent, now),
                Some(crate::agent::StandbyClock::Ended { .. })
            ) =>
        {
            State::StandbyEnded
        }
        InputReadiness::Unverified if antigravity_awaits_first_prompt(agent) => {
            State::AwaitsFirstPrompt
        }
        InputReadiness::Unverified if claude_awaits_channel_consent(agent) => {
            State::AwaitsChannelConsent
        }
        InputReadiness::Unverified => {
            missed_delivery_state(agent, now).unwrap_or(State::WaitsForPrompt)
        }
        // A ready receiver that is holding its input for the person's
        // typing says so: what was sent waits on them, not on it.
        InputReadiness::AwaitingFirstReceipt | InputReadiness::Verified
            if agent.input_delivery.as_ref().is_some_and(|delivery| {
                delivery
                    .held_for_typing(agent.process_started_at, now)
                    .is_some()
            }) || agent.pty_channel.as_ref().is_some_and(|pty| {
                pty.held_for_typing(agent.process_started_at, now).is_some()
            }) =>
        {
            State::HeldForTyping
        }
        InputReadiness::AwaitingFirstReceipt | InputReadiness::Verified
            if agent.pty_channel.as_ref().is_some_and(|pty| {
                pty.current_for(agent.process_started_at, now)
                    && pty.screen == crate::pty_channel::PtyScreenObservation::DraftPresent
                    && pty.wake_in_flight.is_none()
            }) =>
        {
            State::HeldForDraft
        }
        InputReadiness::AwaitingFirstReceipt | InputReadiness::Verified
            if missed_delivery_state(agent, now).is_some() =>
        {
            missed_delivery_state(agent, now).expect("checked")
        }
        InputReadiness::AwaitingFirstReceipt => State::Ready { receiving: false },
        InputReadiness::Verified => State::Ready { receiving: true },
        // A message wakes it where it waits.
        InputReadiness::StandingBy => State::StandingBy,
    }
}

fn fix_among<'a>(
    agent: &AgentRecord,
    state: State,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    shadowed: &dyn Fn(&str) -> bool,
) -> Fix {
    let target = || repairs::live_target(agent, shadowed);
    use crate::identity::{can_bring_back_on, relaunches_here, resumes_from_a_terminal};
    // A resume command for a LIVE record whose terminal was started without
    // its live channel: plain resume with channel for an unmanaged Claude,
    // `agentdocker reconnect <id>` for a supervised Claude.
    let live_claude_reconnect = || {
        if resumes_from_a_terminal(agent) {
            crate::send_readiness::claude_resume_command(agent, cfg!(windows)).map(|command| {
                Fix::Reconnect {
                    command,
                    via_daemon: false,
                }
            })
        } else if relaunches_here(agent) {
            // Reconnect scopes names to the caller's project. Even an ended
            // namesake there could win over this live session elsewhere.
            repairs::live_target(agent, &|word| {
                shadowed(word)
                    || (word == agent.spec.name
                        && !crate::identity::reconnect_name_resolves(
                            agent,
                            agents.clone(),
                            cfg!(windows),
                        ))
            })
            .map(|word| Fix::Reconnect {
                via_daemon: true,
                command: format!("agentdocker reconnect {word}"),
            })
        } else {
            None
        }
    };
    // For an ENDED record that can be brought back (Claude Code, Codex, or
    // Antigravity CLI on Unix, with a known conversation and no live duplicate),
    // the one command on every surface is `agentdocker reconnect <ref>`.
    let ended_reconnect = || {
        if can_bring_back_on(agent, agents.clone(), cfg!(windows)) {
            reconnect_command(agent, agents.clone()).map(|command| Fix::Reconnect {
                command,
                via_daemon: true,
            })
        } else {
            None
        }
    };
    let codex_resume = || {
        resumes_from_a_terminal(agent)
            .then(|| crate::send_readiness::session_word(agent))
            .flatten()
            .map(|session| Fix::CodexResume {
                session: session.to_owned(),
            })
    };
    let runtime = agent.spec.runtime.as_str();
    match state {
        State::Ready { .. } | State::HeldForTyping | State::HeldForDraft | State::StandingBy => {
            Fix::None
        }
        State::PauseUnreached | State::ResumeUnreached | State::WaitingTurnEnd => {
            interrupt_turn_fix(agent)
        }
        State::StandbyEnded => repairs::live_channel(agent).unwrap_or(Fix::None),
        // A simultaneous provider limit keeps its label. Waiting for
        // the limit to lift cannot settle a retained message.
        State::Paused | State::ProviderBlocked(_)
            if agent
                .input_delivery
                .as_ref()
                .and_then(|d| d.retained_for(agent.process_started_at))
                .is_some() =>
        {
            Fix::ReviewRetained
        }
        State::ProviderBlocked(_) => Fix::WaitForProvider,
        State::Paused => Fix::ReviewDelivery,
        State::AwaitsCheckIn if runtime == "opencode" => Fix::ReadInbox,
        State::AwaitsCheckIn => Fix::WaitForCheckIn,
        State::AwaitsFirstPrompt => Fix::TypeFirstPrompt,
        State::AwaitsChannelConsent if agent.terminal_reconnect => Fix::AcceptInTerminal,
        State::AwaitsChannelConsent => target().map_or(Fix::None, |word| Fix::Attach {
            command: format!("agentdocker attach {word}"),
        }),
        // Back under its own record with its queue, or nothing here can.
        State::Ended => ended_reconnect().unwrap_or(Fix::None),
        // Nothing of it reached AgentDocker. For Claude the resume command
        // alone fails: without setup there is no MCP entry to load.
        State::Unreachable => match runtime {
            "claude-code" | "opencode" | "antigravity" => Fix::SetupThenReconnect,
            "codex" => codex_resume().unwrap_or(Fix::LaunchLive),
            _ => Fix::ReadInbox,
        },
        // In touch, nothing wakes it. A Claude session without a command
        // to write never reported its conversation: its hooks are missing.
        State::WaitsForPrompt | State::Silent => {
            if let Some(channel) = repairs::live_channel(agent) {
                return channel;
            }
            if repairs::can_offer_standby(agent, state, !cfg!(windows))
                && let Some(word) = target()
            {
                return Fix::ArmStandby {
                    command: format!("agentdocker standby {word} 8h"),
                };
            }
            match runtime {
                "claude-code" => live_claude_reconnect().unwrap_or(Fix::SetupThenReconnect),
                "codex" => resumes_from_a_terminal(agent)
                    .then(|| crate::send_readiness::codex_live_resume_command(agent, cfg!(windows)))
                    .flatten()
                    .map(|command| Fix::StartLiveChannel {
                        command,
                        standby_bound_secs: None,
                    })
                    .unwrap_or(Fix::LaunchLive),
                "antigravity" => Fix::None,
                _ => Fix::ReadInbox,
            }
        }
    }
}

/// How a runtime is named in a sentence about its session.
fn runtime_name(runtime: &str) -> &str {
    match runtime {
        "claude-code" => "Claude",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "antigravity" => "Antigravity",
        other => other,
    }
}

impl Decision {
    /// The fix in a few words, beside the command or the button that does
    /// it. The long form, for somebody reading a send result, is
    /// [`Self::guidance`].
    pub fn hint(&self) -> &'static str {
        let live = self.state != State::Ended;
        match (&self.fix, self.state) {
            (Fix::Reconnect { .. }, _) if live => "Quit it, then run this in a terminal.",
            (Fix::Reconnect { .. }, _) => "Run this in a terminal to bring it back.",
            (Fix::ArmStandby { .. }, _) => "Listen for up to 8 hours after each turn.",
            (Fix::SetupThenReconnect, _) => "Run this, then restart it.",
            (Fix::CodexResume { .. }, _) => "Run this in its project folder.",
            (Fix::LaunchLive, State::Unreachable) => {
                "Nothing of it reached AgentDocker; start a live one."
            }
            (Fix::LaunchLive, _) => "It takes messages at its next prompt.",
            (Fix::WaitForProvider, _) => "Resume delivery once the provider is back.",
            (Fix::ReviewRetained, _) => "The person must review delivery. Do not resend.",
            (Fix::ReviewDelivery, _) => "Review its delivery before reconnecting it.",
            (Fix::ReadInbox, _) => "It takes messages when it reads its inbox.",
            (Fix::WaitForCheckIn, _) => "It takes messages when it checks in.",
            (Fix::TypeFirstPrompt, _) => "Type \"ready\" in its terminal to start its first turn.",
            (Fix::Attach { .. }, _) => {
                "Attach to accept Claude's prompt; Ctrl-] leaves it running."
            }
            (
                Fix::InterruptTurn {
                    attach_command: Some(_),
                    ..
                },
                _,
            ) => "Attach, then press Esc to end its turn.",
            (
                Fix::InterruptTurn {
                    attach_command: None,
                    ..
                },
                _,
            ) => "Press Esc in its terminal to end its turn.",
            (
                Fix::StartLiveChannel {
                    standby_bound_secs: Some(_),
                    ..
                },
                State::WaitsForPrompt,
            ) => "Stands by after turn; quit and run this for unlimited wake.",
            (Fix::StartLiveChannel { .. }, _) => "Quit it, then run this in a terminal.",
            (Fix::AcceptInTerminal, _) => TERMINAL_PROMPT,
            (Fix::None, State::Ended) => "Its messages wait until it is resumed.",
            (Fix::None, State::Ready { .. }) => "It takes messages now.",
            (Fix::None, State::HeldForTyping) => "It takes them once the person stops typing.",
            (Fix::None, State::HeldForDraft) => "Send or clear the draft in its terminal.",
            (Fix::None, State::StandbyEnded) => {
                "Type a line in its terminal to start it listening again."
            }
            (Fix::None, State::WaitsForPrompt) => "It takes messages at its next prompt.",
            (Fix::None, _) => "Its plugin wakes it; without it, at its next turn.",
            (Fix::Other, _) => "Check it in AgentDocker before sending again.",
        }
    }

    /// The command that does the fix, exactly as it is pasted, when the
    /// fix is one: the Claude resume, the setup, the Codex resume.
    pub fn command(&self, runtime: &str) -> Option<String> {
        match &self.fix {
            Fix::Reconnect { command, .. }
            | Fix::StartLiveChannel { command, .. }
            | Fix::ArmStandby { command } => Some(command.clone()),
            Fix::SetupThenReconnect => Some(format!("agentdocker setup {runtime}")),
            Fix::CodexResume { session } => Some(format!("codex resume {session}")),
            _ => None,
        }
    }

    /// One instruction the person can act on, shared by the row tip,
    /// human ps and the sender. Passive waits remain states on the row.
    pub fn person_action(&self, runtime: &str, name: &str) -> Option<String> {
        if self.state == State::Ended {
            return None;
        }
        if let Some(notice) = fix_notice(self) {
            return Some(notice);
        }
        Some(match &self.fix {
            Fix::ArmStandby { command } => format!(
                "To listen for up to 8 hours after each turn, run {command} in your terminal. Listening starts when its next turn finishes and background work is idle."
            ),
            Fix::Reconnect { command, via_daemon: false } => format!(
                "After saving work and exiting it, run this in a terminal: {command}. Complete Claude's channel consent; AgentDocker's MCP entry must include --claude-channel."
            ),
            Fix::Reconnect { command, via_daemon: true } => format!(
                "After saving work and exiting it, run this in a terminal: {command}. Complete Claude's channel consent when it asks."
            ),
            Fix::SetupThenReconnect if runtime == "claude-code" => "Run agentdocker setup claude-code, then exit it and resume it from its project folder with the AgentDocker channel, completing Claude's channel consent.".into(),
            Fix::SetupThenReconnect if runtime == "opencode" => "Run agentdocker setup opencode, then restart OpenCode so it loads AgentDocker's plugin.".into(),
            Fix::SetupThenReconnect if runtime == "antigravity" => "Run agentdocker setup antigravity, then start the Antigravity CLI session again so it loads AgentDocker's hooks.".into(),
            Fix::SetupThenReconnect => format!("Run agentdocker setup {runtime}, then restart it."),
            Fix::CodexResume { session } => {
                format!("Resume it from its project folder with: codex resume {session}.")
            }
            Fix::LaunchLive if self.state == State::Unreachable => "A Codex started as plain `codex` names no conversation AgentDocker can find: start one from Launch agent, which takes them live.".into(),
            Fix::LaunchLive => "A Codex started from AgentDocker's Launch agent takes them live.".into(),
            Fix::WaitForProvider => "Check the provider limit or sign-in, then explicitly resume input after recovery.".into(),
            Fix::ReviewRetained => "Your message is waiting behind one whose delivery is unconfirmed. The person must review delivery in AgentDocker. Do not send it again.".into(),
            Fix::ReviewDelivery => "Review its delivery in AgentDocker before reconnecting it.".into(),
            Fix::TypeFirstPrompt => "Type \"ready\" in its terminal to run its first turn so its hooks register and its standby can listen.".into(),
            Fix::AcceptInTerminal => TERMINAL_PROMPT.to_owned(),
            Fix::Attach { command } => claude_prompt_notice(command),
            Fix::InterruptTurn {
                key,
                attach_command,
            } => interrupt_turn_notice(key, attach_command.as_deref(), name),
            Fix::StartLiveChannel { command, .. } => format!(
                "After saving work and exiting it, run this in a terminal: {command}."
            ),
            Fix::None if self.state == State::StandbyEnded => format!(
                "Type a line in {name}'s terminal: it is not listening, and stands by again at the end of that turn."
            ),
            Fix::WaitForCheckIn | Fix::ReadInbox | Fix::None | Fix::Other => return None,
        })
    }

    /// Why it cannot take messages now and the one fix, in full.
    pub fn guidance(&self, runtime: &str, agent: &AgentId) -> String {
        self.guidance_for(runtime, agent, agent.short())
    }

    pub(crate) fn guidance_for(&self, runtime: &str, agent: &AgentId, name: &str) -> String {
        let id = agent.short();
        if let Some(action) = self.person_action(runtime, name) {
            return match (&self.fix, self.state) {
                (Fix::Attach { .. } | Fix::AcceptInTerminal, State::AwaitsChannelConsent) => {
                    format!("{action} Its messages are kept.")
                }
                (
                    Fix::StartLiveChannel { .. }
                    | Fix::Reconnect {
                        via_daemon: false, ..
                    }
                    | Fix::ArmStandby { .. },
                    State::WaitsForPrompt,
                )
                | (Fix::None, State::StandbyEnded) => action,
                (Fix::StartLiveChannel { .. }, State::StandbyEnded) => {
                    format!("Standby ended: not listening. {action}")
                }
                (
                    Fix::InterruptTurn {
                        attach_command: Some(command),
                        key,
                    },
                    _,
                ) => format!(
                    "{} To end its turn now, run {command}, then press {key}.",
                    why(self.state, runtime)
                ),
                (
                    Fix::InterruptTurn {
                        attach_command: None,
                        key,
                    },
                    _,
                ) => format!(
                    "{} To end its turn now, press {key} in {name}'s terminal.",
                    why(self.state, runtime)
                ),
                _ => format!("{} {action}", why(self.state, runtime)),
            };
        }
        let why = why(self.state, runtime);
        let detail = match &self.fix {
            Fix::Reconnect { command, .. } if runtime == "claude-code" => format!(
                "Bring it back with the AgentDocker channel by running this in a terminal: {command}. Complete Claude's channel consent when it asks."
            ),
            Fix::Reconnect { command, .. } => format!(
                "Bring it back on its live channel by running this in a terminal: {command}."
            ),
            Fix::ReadInbox if runtime == "opencode" => format!(
                "Ask it to read its messages (`agentdocker inbox`). To look without taking them, run `agentdocker inbox --peek --as {id}`."
            ),
            Fix::ReadInbox => format!(
                "It takes them when the agent reads its inbox: agentdocker inbox --as {id}, watch --as {id} or the MCP read_inbox tool."
            ),
            Fix::WaitForCheckIn => "It takes them the next time it is used.".into(),
            Fix::Other => "This client does not know the fix the daemon named; agentdocker ps --input-details shows it.".into(),
            _ => return why,
        };
        format!("{why} {detail}")
    }
}

/// The first sentence of the guidance: where it stands, and that its
/// messages are kept. Never "may wait" for a session nothing will read.
pub(crate) fn why(state: State, runtime: &str) -> String {
    let name = runtime_name(runtime);
    match state {
        State::Ended => "This session has ended; its messages are kept until it takes them.".into(),
        State::ProviderBlocked(kind) => format!("{}: its messages are kept.", kind.label()),
        State::Paused => "Delivery to this session is paused; its messages are kept.".into(),
        State::Silent => "This session's receiver has gone quiet; its messages are kept.".into(),
        State::Unreachable => format!(
            "Nothing of this {name} session has reached AgentDocker, so it can't take messages; they are kept."
        ),
        State::AwaitsCheckIn if runtime == "opencode" => "OpenCode messages stay queued.".into(),
        State::AwaitsCheckIn => {
            "It reads messages only when it checks in; they are kept until then.".into()
        }
        State::AwaitsFirstPrompt => format!(
            "This {name} session has had no turn yet, so its hooks have not registered and it is not listening; its messages are kept."
        ),
        State::AwaitsChannelConsent => {
            "The session is waiting for you to accept Claude's prompt; its messages are kept."
                .into()
        }
        State::WaitsForPrompt => match runtime {
            "claude-code" | "codex" => format!(
                "This {name} session takes messages at its next prompt; nothing wakes it while it is idle."
            ),
            "antigravity" => format!(
                "This {name} session takes messages at its next prompt or while it stands by."
            ),
            other => format!("A {other} session cannot be woken by a message."),
        },
        State::Ready { .. } => "It takes messages now.".into(),
        State::StandingBy => {
            "It stands by at the end of its turn: a message wakes it now.".into()
        }
        State::StandbyEnded => format!(
            "This {name} session's standby has ended (not listening), so nothing wakes it now: it takes messages when a line is typed in its terminal, and stands by again at the end of that turn."
        ),
        State::HeldForTyping => "The person is typing in its terminal; what was sent waits until they stop, then goes in.".into(),
        State::HeldForDraft => "An unsent draft stands in its terminal composer, so AgentDocker holds wake injection rather than typing over it; its messages are kept until the draft is sent or cleared.".into(),
        State::PauseUnreached => "This session is working and has passed a tool step without taking the pause; the notice is kept and arrives when its turn ends.".into(),
        State::ResumeUnreached => "This session is working and has passed a tool step without taking the resume; the notice is kept and arrives when its turn ends.".into(),
        State::WaitingTurnEnd => "This session is working and has passed its last tool steps without taking its messages; they are kept and arrive when its turn ends.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AdapterContact, AdapterKind, AgentSpec, AgentStatus, InputDelivery, RecipientReadiness,
        SendIssue,
    };

    const RUNTIMES: [&str; 6] = [
        "claude-code",
        "codex",
        "opencode",
        "antigravity",
        "custom",
        "gemini-cli",
    ];
    const STATES: [&str; 10] = [
        "ended",
        "provider_blocked",
        "paused",
        "silent",
        "unreachable",
        "awaits_check_in",
        "waits_for_prompt",
        "ready",
        "held_for_typing",
        "held_for_draft",
    ];

    /// An absolute checkout on every platform.
    const CHECKOUT: &str = if cfg!(windows) {
        r"C:\work\orchard"
    } else {
        "/work/orchard"
    };

    fn born() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    /// A live session of `runtime` in `state`, with a conversation id and a
    /// folder when `known`. Returns it, the time to decide at, and the
    /// provider block to decide with.
    pub(crate) fn session(
        runtime: &str,
        state: &str,
        known: bool,
    ) -> (AgentRecord, DateTime<Utc>, Option<ProviderIssueKind>) {
        let birth = born();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: format!("{runtime}-1"),
                runtime: runtime.into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.started_at = Some(birth);
        agent.process_started_at = Some(birth);
        if known {
            agent.spec.workdir = Some(CHECKOUT.into());
            agent.project = Some(crate::ProjectRef::directory(CHECKOUT));
            agent.spec.labels.insert(
                "session_id".into(),
                "1a2b3c4d-5e6f-4a5b-8c9d-0123456789ab".into(),
            );
        }
        let contact = |agent: &mut AgentRecord| {
            agent.adapter_contacts.insert(
                AdapterKind::Hooks,
                AdapterContact {
                    process_started_at: birth,
                    observed_at: birth,
                },
            );
        };
        let delivery = |paused: bool, reported_at| InputDelivery {
            retained: None,
            process_started_at: birth,
            paused,
            pause_reason: None,
            reported_at,
            received: None,
            received_at: None,
            typing_until: None,
        };
        let now = birth + chrono::Duration::minutes(5);
        let mut block = None;
        match state {
            "ended" => agent.status = AgentStatus::Exited { code: Some(0) },
            "provider_blocked" => {
                agent.input_delivery = Some(delivery(false, now));
                block = Some(ProviderIssueKind::Usage);
            }
            "paused" => agent.input_delivery = Some(delivery(true, now)),
            "silent" => agent.input_delivery = Some(delivery(false, birth)),
            "unreachable" => {}
            "awaits_check_in" => {
                // A session known by its key alone, gone quiet for hours.
                contact(&mut agent);
                agent.process_started_at = None;
                agent.spec.labels.insert("session_id".into(), "1a2b".into());
                agent.session_contact = Some(crate::agent::SessionContact {
                    adapter: AdapterKind::Hooks,
                    observed_at: birth,
                });
                return (
                    agent,
                    birth + crate::agent::SESSION_PRESENCE + chrono::Duration::minutes(1),
                    None,
                );
            }
            "waits_for_prompt" => contact(&mut agent),
            "ready" => agent.input_delivery = Some(delivery(false, now)),
            "held_for_typing" => {
                let mut held = delivery(false, now);
                held.typing_until = Some(now + crate::typing::QUIET);
                agent.input_delivery = Some(held);
            }
            "held_for_draft" => {
                let mut pty = crate::pty_channel::PtyChannelRecord::new(
                    birth,
                    crate::pty_channel::PtyChannelSurface::TerminalWrapper,
                    now,
                );
                pty.has_matched_idle = true;
                pty.screen = crate::pty_channel::PtyScreenObservation::DraftPresent;
                agent.pty_channel = Some(pty);
            }
            other => panic!("no such state {other}"),
        }
        (agent, now, block)
    }

    /// The table: for every state and runtime, the one fix — with and
    /// without a conversation id and folder to name. Unreachable Claude
    /// is set up first, because the resume command fails without the MCP
    /// entry setup writes.
    #[test]
    fn every_state_and_runtime_has_exactly_one_fix() {
        let command = |agent: &AgentRecord| Fix::Reconnect {
            via_daemon: false,
            command: crate::send_readiness::claude_resume_command(agent, cfg!(windows)).unwrap(),
        };
        let resume = || Fix::CodexResume {
            session: "1a2b3c4d-5e6f-4a5b-8c9d-0123456789ab".into(),
        };
        // `decide` has no record list to verify name uniqueness, so it falls
        // back safely to the short id (while `decide_among` with the record
        // list emits the bare name when unique in its project).
        let reconnect_by_id = |agent: &AgentRecord| Fix::Reconnect {
            via_daemon: true,
            command: format!("agentdocker reconnect {}", agent.id.short()),
        };
        for known in [true, false] {
            for runtime in RUNTIMES {
                for name in STATES {
                    let (agent, now, block) = session(runtime, name, known);
                    let decision = decide(&agent, now, block);
                    let expected_state = match name {
                        "ended" => State::Ended,
                        "provider_blocked" => State::ProviderBlocked(ProviderIssueKind::Usage),
                        "paused" => State::Paused,
                        "silent" => State::Silent,
                        "unreachable" => State::Unreachable,
                        "awaits_check_in" => State::AwaitsCheckIn,
                        "waits_for_prompt" if runtime == "opencode" => State::AwaitsCheckIn,
                        "waits_for_prompt" => State::WaitsForPrompt,
                        "held_for_typing" => State::HeldForTyping,
                        "held_for_draft" => State::HeldForDraft,
                        _ => State::Ready { receiving: false },
                    };
                    assert_eq!(decision.state, expected_state, "{runtime} {name} {known}");
                    let expected = match (expected_state, runtime, known) {
                        (State::Ready { .. } | State::HeldForTyping | State::HeldForDraft, ..) => {
                            Fix::None
                        }
                        (State::ProviderBlocked(_), ..) => Fix::WaitForProvider,
                        (State::Paused, ..) => Fix::ReviewDelivery,
                        (State::AwaitsCheckIn, "opencode", _) => Fix::ReadInbox,
                        (State::AwaitsCheckIn, ..) => Fix::WaitForCheckIn,
                        (State::Ended, "claude-code" | "codex", true) => reconnect_by_id(&agent),
                        (State::Ended, "antigravity", true) if !cfg!(windows) => {
                            reconnect_by_id(&agent)
                        }
                        (State::Ended, ..) => Fix::None,
                        (State::Unreachable, "claude-code" | "opencode" | "antigravity", _) => {
                            Fix::SetupThenReconnect
                        }
                        (State::Unreachable, "codex", true) => resume(),
                        (State::Unreachable, "codex", false) => Fix::LaunchLive,
                        (State::Unreachable, ..) => Fix::ReadInbox,
                        (_, "claude-code", true) => command(&agent),
                        (_, "claude-code", false) => Fix::SetupThenReconnect,
                        (_, "codex", true) => Fix::StartLiveChannel {
                            command: crate::send_readiness::codex_live_resume_command(
                                &agent,
                                cfg!(windows),
                            )
                            .unwrap(),
                            standby_bound_secs: None,
                        },
                        (_, "codex", false) => Fix::LaunchLive,
                        (_, "antigravity", true) if !cfg!(windows) => Fix::StartLiveChannel {
                            command: crate::send_readiness::antigravity_resume_command(
                                &agent,
                                cfg!(windows),
                            )
                            .unwrap(),
                            standby_bound_secs: None,
                        },
                        (State::WaitsForPrompt, "antigravity", false) if !cfg!(windows) => {
                            Fix::ArmStandby {
                                command: format!("agentdocker standby {} 8h", agent.spec.name),
                            }
                        }
                        (_, "antigravity", _) => Fix::None,
                        _ => Fix::ReadInbox,
                    };
                    assert_eq!(decision.fix, expected, "{runtime} {name} known={known}");
                    // One fix, said one way: the hint is one short line,
                    // and the guidance names the same command.
                    let hint = decision.hint();
                    assert!(hint.len() <= 60 && !hint.contains('\n'), "{hint}");
                    let guidance = decision.guidance(runtime, &agent.id);
                    if let Some(command) = decision.command(runtime) {
                        assert!(guidance.contains(&command), "{runtime} {name}: {guidance}");
                    }
                    // Never "may wait" for a session nothing will read, and
                    // never two ways out.
                    assert!(!guidance.contains(", or "), "{runtime} {name}: {guidance}");
                    if decision.state == State::Unreachable {
                        assert!(!guidance.contains("may wait"), "{guidance}");
                    }
                }
            }
        }
        // A browser agent from the connector waits for its check-in too.
        let (mut browser, now, _) = session("claude-browser", "waits_for_prompt", false);
        browser.process_started_at = None;
        browser
            .spec
            .labels
            .insert(crate::agent::CONNECTOR_LABEL.into(), "true".into());
        assert_eq!(
            decide(&browser, now, None),
            Decision {
                state: State::AwaitsCheckIn,
                fix: Fix::WaitForCheckIn
            }
        );
        // The person reads in the app: nothing to fix, whatever the block.
        let (mut person, now, _) = session(HUMAN_RUNTIME, "unreachable", false);
        assert_eq!(
            decide(&person, now, Some(ProviderIssueKind::Rate)).fix,
            Fix::None
        );
        person.status = AgentStatus::Exited { code: None };
        assert_eq!(decide(&person, now, None).state, State::Ended);
    }

    /// A send result carries the decision as its issue and its fix; read
    /// back from the wire it says the same label, hint and guidance as the
    /// decision it came from, so the CLI, the MCP tools and the app, which
    /// read the wire, say what `ps --input-details` and the app's panels,
    /// which decide locally, say.
    #[test]
    fn the_wire_says_what_the_decision_says() {
        for known in [true, false] {
            for runtime in RUNTIMES {
                for name in STATES {
                    let (agent, now, block) = session(runtime, name, known);
                    let decision = decide(&agent, now, block);
                    let Some(readiness) = RecipientReadiness::for_agent(&agent, now, block) else {
                        assert!(!decision.state.needs_attention(), "{runtime} {name}");
                        continue;
                    };
                    let wire: RecipientReadiness =
                        serde_json::from_value(serde_json::to_value(&readiness).unwrap()).unwrap();
                    assert_eq!(wire.decision(), Some(decision.clone()), "{runtime} {name}");
                    assert_eq!(wire.label(), decision.state.label());
                    let step = decision.person_action(runtime, &agent.spec.name);
                    let passive = matches!(
                        decision.fix,
                        Fix::ReadInbox | Fix::WaitForCheckIn | Fix::None | Fix::Other
                    );
                    assert_eq!(
                        step.is_some(),
                        agent.status.is_live() && !passive,
                        "{runtime} {name}"
                    );
                    if let Some(step) = step {
                        assert!(wire.guidance().contains(&step), "{runtime} {name}: {step}");
                    }
                    assert_eq!(wire.hint(), decision.hint());
                    assert_eq!(wire.guidance(), decision.guidance(runtime, &agent.id));
                }
            }
        }
    }

    /// A resume command is offered only for a record a resumed terminal
    /// comes back under. A session AgentDocker supervised, or one an input
    /// binding holds, keeps its queue from a plain resume: a Claude one is
    /// brought back through the daemon, a Codex one has no command.
    #[test]
    fn an_ended_session_a_terminal_cannot_take_back_is_not_offered_its_resume() {
        let binding = |agent: &AgentRecord| crate::InputBinding {
            provider: crate::ProviderGeneration {
                process: crate::ProcessIdentity {
                    pid: 8,
                    started_at: born(),
                },
                session: "1a2b3c4d-5e6f-4a5b-8c9d-0123456789ab".into(),
                profile: "default".into(),
            },
            controller: crate::ProcessIdentity {
                pid: 9,
                started_at: born(),
            },
            controller_since: agent.created_at,
            token_sha256: "digest".into(),
            bound_at: agent.created_at,
            controller_generations: 1,
            uncertain: vec!["queued".to_owned().into()],
            launch: None,
            restart: Default::default(),
        };
        let (mut no_channel, now, _) = session("antigravity", "waits_for_prompt", false);
        no_channel.input_binding = Some(binding(&no_channel));
        assert_eq!(decide(&no_channel, now, None).fix, Fix::None);
        for state in ["ended", "unreachable"] {
            let (plain, now, _) = session("codex", state, true);
            let mut managed = plain.clone();
            managed.managed = true;
            let mut bound = plain.clone();
            bound.input_binding = Some(binding(&plain));
            if state == "ended" {
                assert_eq!(
                    decide(&plain, now, None).fix,
                    Fix::Reconnect {
                        via_daemon: true,
                        command: format!("agentdocker reconnect {}", plain.id.short())
                    },
                    "ended unmanaged codex without record list falls back safely to short id"
                );
                assert_eq!(
                    decide_among(&plain, std::slice::from_ref(&plain), now).fix,
                    Fix::Reconnect {
                        via_daemon: true,
                        command: "agentdocker reconnect codex-1".into()
                    },
                    "ended unmanaged codex reconnects by name when unique in record list"
                );
                assert_eq!(
                    decide(&managed, now, None).fix,
                    Fix::Reconnect {
                        via_daemon: true,
                        command: format!("agentdocker reconnect {}", managed.id.short())
                    },
                    "ended managed codex without record list falls back safely to short id"
                );
                assert_eq!(
                    decide_among(&managed, std::slice::from_ref(&managed), now).fix,
                    Fix::Reconnect {
                        via_daemon: true,
                        command: "agentdocker reconnect codex-1".into()
                    },
                    "ended managed codex reconnects by name when unique in record list"
                );
                // Unconfirmed delivery keeps an ended bound Codex from offering reconnect.
                assert_eq!(
                    decide(&bound, now, None).fix,
                    Fix::None,
                    "ended bound uncertain"
                );
            } else {
                let resume = Fix::CodexResume {
                    session: "1a2b3c4d-5e6f-4a5b-8c9d-0123456789ab".into(),
                };
                assert_eq!(decide(&plain, now, None).fix, resume, "{state}");
                assert_eq!(
                    decide(&managed, now, None).fix,
                    Fix::LaunchLive,
                    "{state} managed"
                );
                assert_eq!(
                    decide(&bound, now, None).fix,
                    Fix::LaunchLive,
                    "{state} bound"
                );
            }
        }
        let (plain, now, _) = session("claude-code", "ended", true);
        let mut managed = plain.clone();
        managed.managed = true;
        managed.spec.tty = true;
        managed.id = "0123456789abcdef0123456789abcdef".into();
        assert_eq!(
            decide(&managed, now, None).fix,
            Fix::Reconnect {
                via_daemon: true,
                command: format!("agentdocker reconnect {}", managed.id.short())
            },
            "back under its own record through the daemon (short id without record list)"
        );
        assert_eq!(
            decide_among(&managed, std::slice::from_ref(&managed), now).fix,
            Fix::Reconnect {
                via_daemon: true,
                command: "agentdocker reconnect claude-code-1".into()
            },
            "back under its own record by name when unique in record list"
        );
        let mut bound = plain.clone();
        bound.input_binding = Some(binding(&plain));
        assert_eq!(decide(&bound, now, None).fix, Fix::None);
        let mut odd = managed.clone();
        odd.id = "id; rm".into();
        assert_eq!(decide(&odd, now, None).fix, Fix::None, "never shell syntax");
        // Live, the same command waits for it to be quit.
        let (mut waiting, now, _) = session("claude-code", "waits_for_prompt", true);
        waiting.managed = true;
        waiting.id = managed.id.clone();
        let decision = decide(&waiting, now, None);
        assert_eq!(decision.fix, decide(&managed, now, None).fix);
        assert_eq!(decision.hint(), "Quit it, then run this in a terminal.");
        assert!(
            !decision
                .guidance("claude-code", &waiting.id)
                .contains("--claude-channel"),
            "the daemon's relaunch brings its own MCP entry"
        );
    }

    /// A hold for the person's typing shows only while it lasts, only on
    /// a receiver that is otherwise ready, and asks nothing of the sender.
    #[test]
    fn a_hold_for_typing_shows_while_it_lasts_and_yields_to_what_stands_in_the_way() {
        let (held, now, _) = session("codex", "held_for_typing", true);
        let until = now + crate::typing::QUIET;
        assert_eq!(decide(&held, now, None).state, State::HeldForTyping);
        assert_eq!(
            decide(&held, until, None).state,
            State::Ready { receiving: false },
            "it lapses by itself"
        );
        assert_eq!(
            decide(&held, now, Some(ProviderIssueKind::Usage)).state,
            State::ProviderBlocked(ProviderIssueKind::Usage)
        );
        let mut paused = held.clone();
        paused.input_delivery.as_mut().unwrap().paused = true;
        assert_eq!(decide(&paused, now, None).state, State::Paused);
        assert!(RecipientReadiness::for_agent(&held, now, None).is_none());
        assert_eq!(
            State::HeldForTyping.label(),
            "Waiting for the person to stop typing"
        );
    }

    /// An absent keyed session is not "unreachable" and not "next prompt":
    /// it is away, and reads when it is back; present, it waits for its
    /// next prompt like any session in touch.
    #[test]
    fn a_keyed_session_waits_for_its_check_in_only_while_absent() {
        let (agent, later, _) = session("codex", "awaits_check_in", true);
        assert!(agent.session_absent(later));
        assert_eq!(decide(&agent, later, None).state, State::AwaitsCheckIn);
        let soon = born() + chrono::Duration::minutes(5);
        assert!(!agent.session_absent(soon));
        assert_eq!(decide(&agent, soon, None).state, State::WaitsForPrompt);
        let readiness = RecipientReadiness::for_agent(&agent, later, None).unwrap();
        assert_eq!(
            readiness.issue,
            SendIssue::NoReceiver,
            "the wire kind stays"
        );
        assert_eq!(readiness.label(), "Waits until it checks in");
    }

    #[test]
    fn a_fix_from_a_newer_daemon_or_one_unsafe_to_show_reads_as_other() {
        for (wire, fix) in [
            (serde_json::json!({"kind": "launch_live"}), Fix::LaunchLive),
            (
                serde_json::json!({"kind": "reconnect", "command": "cd '/w' && claude"}),
                Fix::Reconnect {
                    via_daemon: false,
                    command: "cd '/w' && claude".into(),
                },
            ),
            (
                serde_json::json!({"kind": "future_fix", "detail": [1]}),
                Fix::Other,
            ),
            (serde_json::json!({"kind": "reconnect"}), Fix::Other),
            (
                serde_json::json!({"kind": "reconnect", "command": "claude\u{1b}[2J"}),
                Fix::Other,
            ),
            (
                serde_json::json!({"kind": "codex_resume", "session": 7}),
                Fix::Other,
            ),
            (serde_json::json!("reconnect"), Fix::Other),
        ] {
            assert_eq!(serde_json::from_value::<Fix>(wire).unwrap(), fix);
        }
        assert_eq!(
            serde_json::to_value(Fix::CodexResume {
                session: "abc".into()
            })
            .unwrap(),
            serde_json::json!({"kind": "codex_resume", "session": "abc"})
        );
        assert_eq!(
            serde_json::to_value(Fix::WaitForCheckIn).unwrap(),
            serde_json::json!({"kind": "wait_for_check_in"})
        );
    }

    #[test]
    fn reconnect_uses_state_and_ownership_even_when_the_command_is_identical() {
        let (mut agent, now, _) = session("claude-code", "waits_for_prompt", true);
        let plain = decide(&agent, now, None);
        assert!(is_deaf_typed_launch(&agent, &plain));
        assert!(fix_notice(&plain).is_some());
        agent.managed = true;
        let live = decide_among(&agent, std::slice::from_ref(&agent), now);
        let step = live.person_action("claude-code", &agent.spec.name).unwrap();
        assert!(step.contains("agentdocker reconnect claude-code-1"));
        assert!(step.contains("consent"));
        assert!(!is_deaf_typed_launch(&agent, &live));
        assert!(fix_notice(&live).is_none());
        agent.status = AgentStatus::Exited { code: None };
        let ended = decide_among(&agent, std::slice::from_ref(&agent), now);
        assert_eq!(ended.fix, live.fix);
        assert!(
            ended
                .person_action("claude-code", &agent.spec.name)
                .is_none()
        );
        assert!(fix_notice(&ended).is_none());
        assert!(!is_deaf_typed_launch(&agent, &ended));
    }

    #[test]
    fn standby_wire_preserves_the_issue_across_old_and_new_clients() {
        use serde_json::json;
        let decode = |value| serde_json::from_value::<Fix>(value).unwrap();
        let command = "agentdocker standby worker 8h";
        let wire = json!({"kind":"arm_standby","command":command});
        let fix = Fix::ArmStandby {
            command: command.into(),
        };
        assert_eq!(serde_json::to_value(&fix).unwrap(), wire);
        assert_eq!(decode(wire.clone()), fix);
        for bad in [
            json!(null),
            json!(1),
            json!(""),
            json!("standby"),
            json!("agentdocker standby a;exit 8h"),
            json!("agentdocker standby -a 8h"),
            json!("agentdocker standby a\n 8h"),
            json!("agentdocker standby worker 24h"),
        ] {
            assert_eq!(
                decode(json!({"kind":"arm_standby", "command":bad})),
                Fix::Other
            );
        }
        assert_eq!(decode(json!({"kind":"arm_standby"})), Fix::Other);
        let mut sent = json!({"agent":"abc", "runtime":"antigravity","name":"worker","issue":{"kind":"no_receiver"}});
        let old: RecipientReadiness = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(old.issue, SendIssue::NoReceiver);
        assert_eq!(old.fix, None);
        sent["fix"] = wire;
        // A client predating this kind accepts the send and retains the issue.
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum EarlierFix {
            None,
            #[serde(other)]
            Other,
        }
        #[derive(Deserialize)]
        struct EarlierReadiness {
            issue: SendIssue,
            fix: EarlierFix,
        }
        let earlier: EarlierReadiness = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(earlier.issue, SendIssue::NoReceiver);
        assert!(matches!(earlier.fix, EarlierFix::Other));
        let current: RecipientReadiness = serde_json::from_value(sent).unwrap();
        assert_eq!(current.issue, SendIssue::NoReceiver);
        assert_eq!(current.fix, Some(fix));
        assert!(current.guidance().contains(command));
    }

    #[test]
    fn live_commands_prefer_the_name_then_the_shortest_resolving_prefix() {
        let (mut a, now, _) = session("claude-code", "waits_for_prompt", true);
        a.managed = true;
        a.id = "0123456789abcdef0123456789abcdef".into();
        a.spec.name = "writer".into();
        let mut b = a.clone();
        b.id = "0123456789abffff0123456789abcdef".into();
        let check = |a: &AgentRecord, others: &[AgentRecord], alias: &str, expected: &str| {
            let decision = decide_in(a, std::iter::once(a).chain(others), now, |word| {
                word == alias
            });
            assert_eq!(
                decision.command("claude-code").unwrap(),
                format!("agentdocker reconnect {expected}")
            );
        };
        check(&a, &[], "", "writer");
        check(&a, std::slice::from_ref(&b), "", "0123456789abc");
        check(
            &a,
            std::slice::from_ref(&b),
            "0123456789abc",
            "0123456789abcd",
        );
        b.status = AgentStatus::Exited { code: None };
        check(&a, std::slice::from_ref(&b), "", "writer");
        b.project = Some(crate::ProjectRef::directory("/work/other"));
        check(&a, std::slice::from_ref(&b), "", "0123456789abc");
        // The fallback would be identical to the ambiguous name. The
        // next character must disambiguate even with no other id collision.
        let mut namesake = b.clone();
        namesake.id = "ffffffffffff0123456789abcdef0123".into();
        a.spec.name = a.id.short().to_owned();
        namesake.spec.name.clone_from(&a.spec.name);
        check(&a, &[namesake], "", "0123456789abc");
        a.spec.name = b.id.to_string();
        check(&a, std::slice::from_ref(&b), "", "0123456789abc");
        a.spec.name = "bad; name".into();
        check(&a, &[], "", "0123456789ab");
        b.spec.name = "0123456789abc".into();
        check(&a, std::slice::from_ref(&b), "", "0123456789abcd");
        b.id = "0123456789abcdef0123456789abcdee".into();
        check(&a, &[b], "", a.id.as_str());
    }

    #[cfg(unix)]
    #[test]
    fn standby_requires_current_hooks_capability_and_an_unowned_wait_without_a_safe_resume() {
        let (a, now, _) = session("antigravity", "waits_for_prompt", false);
        let waits = State::WaitsForPrompt;
        assert!(!repairs::can_offer_standby(&a, waits, false));
        assert!(repairs::can_offer_standby(&a, waits, true));
        for state in [
            State::Paused,
            State::Silent,
            State::ProviderBlocked(ProviderIssueKind::Usage),
            State::HeldForDraft,
            State::HeldForTyping,
            State::StandingBy,
            State::StandbyEnded,
            State::Ready { receiving: true },
            State::Ended,
            State::AwaitsCheckIn,
            State::AwaitsFirstPrompt,
            State::Unreachable,
        ] {
            assert!(!repairs::can_offer_standby(&a, state, true), "{state:?}");
            assert!(!matches!(
                fix_among(&a, state, &[], &|_| false),
                Fix::ArmStandby { .. }
            ));
        }
        let changes: [fn(&mut AgentRecord); 6] = [
            |a| a.managed = true,
            |a| a.spec.in_pane = true,
            |a| a.host = "remote".into(),
            |a| a.spec.runtime = "codex".into(),
            |a| a.adapter_contacts.clear(),
            |a| {
                a.adapter_contacts
                    .get_mut(&AdapterKind::Hooks)
                    .unwrap()
                    .process_started_at -= chrono::Duration::seconds(1)
            },
        ];
        for change in changes {
            let mut changed = a.clone();
            change(&mut changed);
            assert!(!repairs::can_offer_standby(&changed, waits, true));
        }
        let (mut known, _, _) = session("antigravity", "waits_for_prompt", true);
        known
            .spec
            .labels
            .insert("session_id".into(), "bad id".into());
        assert!(matches!(
            decide(&known, now, None).fix,
            Fix::ArmStandby { .. }
        ));
        known.conversation = Some("current-after-clear".into());
        let mut unsafe_path = known.clone();
        unsafe_path.spec.workdir = Some("/work/\u{202e}hidden".into());
        assert!(matches!(
            decide(&unsafe_path, now, None).fix,
            Fix::ArmStandby { .. }
        ));
        for bound in [0, 600] {
            let mut unknown = a.clone();
            let standby = crate::agent::Standby {
                bound_secs: bound,
                set_by: crate::HUMAN.into(),
                launched: false,
                standing_by: None,
                listening_until: None,
                ended: None,
            };
            unknown.standby = Some(standby.clone());
            let no_offer = decide(&unknown, now, None);
            assert_eq!(no_offer.fix, Fix::None);
            assert!(
                !no_offer
                    .guidance("antigravity", &unknown.id)
                    .contains("agentdocker standby")
            );
            known.standby = Some(standby);
            let live = decide(&known, now, None);
            assert!(
                matches!(live.fix, Fix::StartLiveChannel { standby_bound_secs, .. }
                if standby_bound_secs == (bound > 0).then_some(bound))
            );
            assert!(
                live.command("antigravity")
                    .unwrap()
                    .ends_with("--conversation current-after-clear")
            );
        }
        known.standby.as_mut().unwrap().ended = Some(crate::agent::StandbyEnded {
            at: now,
            reason: crate::agent::StandbyEnd::Closed,
        });
        let ended = decide(&known, now, None);
        assert_eq!(ended.state, State::StandbyEnded);
        assert!(matches!(ended.fix, Fix::StartLiveChannel { .. }));
        assert_eq!(ended.hint(), "Quit it, then run this in a terminal.");
        assert!(
            !ended
                .guidance("antigravity", &known.id)
                .contains("stands by for messages")
        );
        known.project = None;
        let expired = decide(&known, now, None);
        assert_eq!(expired.fix, Fix::None);
        let action = expired
            .person_action("antigravity", &known.spec.name)
            .unwrap();
        assert_eq!(
            action,
            "Type a line in antigravity-1's terminal: it is not listening, and stands by again at the end of that turn."
        );
        assert_eq!(
            RecipientReadiness::from_decision(&known, &expired)
                .unwrap()
                .guidance(),
            action
        );
    }

    /// An unwrapped session gets a live channel when it can come back
    /// on the same record, otherwise an offer to arm its turn-end hook.
    #[test]
    fn antigravity_waits_for_prompt_names_the_standby_bound() {
        // No usable conversation for a live restart.
        let (unknown, now, _) = session("antigravity", "waits_for_prompt", false);
        let decision = decide(&unknown, now, None);
        assert_eq!(decision.state, State::WaitsForPrompt);
        let guidance = decision.guidance("antigravity", &unknown.id);
        if !cfg!(windows) {
            assert!(
                guidance.contains("agentdocker standby antigravity-1 8h"),
                "{guidance}"
            );
            assert!(guidance.contains("next turn"), "{guidance}");
        }
        let readiness = RecipientReadiness::for_agent(&unknown, now, None).unwrap();
        assert_eq!(readiness.guidance(), guidance);

        // With a known conversation id and folder (Unix), guidance gives the shared live-wake notice.
        if !cfg!(windows) {
            let (known, now, _) = session("antigravity", "waits_for_prompt", true);
            let decision = decide(&known, now, None);
            assert_eq!(decision.state, State::WaitsForPrompt);
            assert!(matches!(decision.fix, Fix::StartLiveChannel { .. }));
            let cmd = decision.command("antigravity").unwrap();
            assert_eq!(
                decision.guidance("antigravity", &known.id),
                no_idle_wake_notice(&cmd)
            );
        }
    }

    /// An Antigravity session whose process has had no turn yet (MCP
    /// registered, no hook contact, with or without an armed launch standby)
    /// reads as waiting for its first prompt and says what to type, until
    /// its first turn's hooks run.
    #[test]
    fn antigravity_with_no_turn_yet_waits_for_first_prompt_and_says_what_to_type() {
        let birth = born();
        let now = birth + chrono::Duration::minutes(10);
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "agy-fresh".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.started_at = Some(birth);
        agent.process_started_at = Some(birth);
        agent.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        for armed in [false, true] {
            agent.standby = armed.then(|| crate::agent::Standby {
                bound_secs: 28_800,
                set_by: "user".into(),
                launched: true,
                standing_by: None,
                listening_until: None,
                ended: None,
            });
            let decision = decide(&agent, now, None);
            assert_eq!(
                decision,
                Decision {
                    state: State::AwaitsFirstPrompt,
                    fix: Fix::TypeFirstPrompt,
                },
                "armed={armed}"
            );
            assert_eq!(
                decision.state.words(&agent, now),
                "Waiting for its first prompt · type \"ready\""
            );
            let wire: RecipientReadiness = serde_json::from_value(
                serde_json::to_value(RecipientReadiness::for_agent(&agent, now, None).unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(wire.issue, SendIssue::NoReceiver);
            assert_eq!(wire.decision(), Some(decision.clone()));
            assert_eq!(wire.label(), decision.state.label());
            assert_eq!(wire.hint(), decision.hint());
            assert_eq!(wire.guidance(), decision.guidance("antigravity", &agent.id));
            assert!(
                wire.guidance().contains("type \"ready\"")
                    || wire.guidance().contains("Type \"ready\""),
                "{}",
                wire.guidance()
            );
        }

        // Once a turn's hook runs for this process, it is no longer waiting
        // for its first prompt.
        agent.standby = None;
        agent.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        assert_eq!(decide(&agent, now, None).state, State::WaitsForPrompt);
    }

    #[test]
    fn claude_awaits_channel_consent_without_masking_current_run_states() {
        let birth = born();
        let now = birth + chrono::Duration::minutes(5);
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "claude-lead".into(),
                runtime: "claude-code".into(),
                command: vec![
                    "claude".into(),
                    "--dangerously-load-development-channels".into(),
                    "server:agentdocker".into(),
                    "--resume".into(),
                    "conv-1".into(),
                ],
                env: std::collections::BTreeMap::from([(
                    CLAUDE_CHANNEL_INPUT_ENV.into(),
                    "1".into(),
                )]),
                tty: true,
                ..Default::default()
            },
            true,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.started_at = Some(birth);
        agent.process_started_at = Some(birth);

        let expected_cmd = "agentdocker attach claude-lead".to_owned();
        let expected_notice = "The session is waiting for you to accept Claude's prompt; agentdocker attach claude-lead takes you to it; Ctrl-] leaves it running.";
        assert_eq!(attach_command(&agent), expected_cmd);
        assert_eq!(claude_prompt_notice(&expected_cmd), expected_notice);
        assert_eq!(
            live_session_duplicate_message(&agent),
            "this conversation is already live as claude-lead; agentdocker attach claude-lead takes you to it."
        );

        // Unreachable (past grace, no input_delivery) -> AwaitsChannelConsent.
        let decision = decide(&agent, now, None);
        assert_eq!(
            decision,
            Decision {
                state: State::AwaitsChannelConsent,
                fix: Fix::Attach {
                    command: expected_cmd.clone(),
                },
            }
        );
        assert_eq!(
            decision.state.label(),
            "Waiting for you to accept Claude's prompt"
        );
        assert_eq!(decision.command("claude-code"), None);
        assert!(
            decision
                .guidance("claude-code", &agent.id)
                .starts_with(expected_notice)
        );
        assert_eq!(
            crate::delivery::State::of(
                Some(&agent),
                &crate::delivery::Recipient {
                    agent: agent.id.clone(),
                    name: None,
                    runtime: None,
                    queued_at: birth,
                    offered_at: None,
                    received_at: None,
                    taken_at: None,
                    reply: None,
                    state: crate::delivery::State::Unknown,
                },
                None,
                now,
            ),
            crate::delivery::State::WaitingForConsent
        );

        // Wire round-trip uses `no_receiver` + `attach`; control chars decode as Other.
        let wire: RecipientReadiness = serde_json::from_value(
            serde_json::to_value(RecipientReadiness::for_agent(&agent, now, None).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wire.issue, SendIssue::NoReceiver);
        assert_eq!(wire.decision(), Some(decision));
        let bad: Fix =
            serde_json::from_value(serde_json::json!({"kind": "attach", "command": "a\nb"}))
                .unwrap();
        assert_eq!(bad, Fix::Other);

        // Unverified (within grace) -> AwaitsChannelConsent.
        assert_eq!(
            decide(&agent, birth + chrono::Duration::seconds(10), None).state,
            State::AwaitsChannelConsent
        );

        // Leftover prior-run input_delivery (Stale from previous process_started_at) -> AwaitsChannelConsent.
        agent.input_delivery = Some(InputDelivery {
            retained: None,
            process_started_at: birth - chrono::Duration::minutes(10),
            paused: false,
            pause_reason: None,
            reported_at: birth - chrono::Duration::minutes(9),
            received: None,
            received_at: None,
            typing_until: None,
        });
        assert_eq!(decide(&agent, now, None).state, State::AwaitsChannelConsent);

        // Created (process_started_at = None) with leftover prior-run input_delivery -> AwaitsChannelConsent.
        let mut created = agent.clone();
        created.status = AgentStatus::Created;
        created.process_started_at = None;
        assert!(claude_awaits_channel_consent(&created));

        // Current-run Stale, Paused, Ready, ProviderBlocked, and Ended are never masked.
        agent.input_delivery = Some(InputDelivery {
            retained: None,
            process_started_at: birth,
            paused: false,
            pause_reason: None,
            reported_at: birth,
            received: None,
            received_at: None,
            typing_until: None,
        });
        assert_eq!(decide(&agent, now, None).state, State::Silent);
        agent.input_delivery.as_mut().unwrap().paused = true;
        assert_eq!(decide(&agent, now, None).state, State::Paused);
        agent.input_delivery.as_mut().unwrap().paused = false;
        agent.input_delivery.as_mut().unwrap().reported_at = now;
        assert_eq!(
            decide(&agent, now, None).state,
            State::Ready { receiving: false }
        );
        assert_eq!(
            decide(&agent, now, Some(ProviderIssueKind::Usage)).state,
            State::ProviderBlocked(ProviderIssueKind::Usage)
        );
        agent.status = AgentStatus::Exited { code: Some(0) };
        agent.input_delivery = None;
        assert_eq!(decide(&agent, now, None).state, State::Ended);

        // Non-plain name falls back to id; unmanaged duplicate does not claim attach.
        let mut weird = created;
        weird.status = AgentStatus::Running;
        weird.spec.name = "not plain!".into();
        assert_eq!(
            attach_command(&weird),
            format!("agentdocker attach {}", weird.id)
        );
        weird.managed = false;
        assert!(!claude_awaits_channel_consent(&weird));
        assert!(
            live_session_duplicate_message(&weird).contains("return to that session to use it.")
        );
    }

    #[test]
    fn start_live_channel_serde_and_validation() {
        let bare = Fix::StartLiveChannel {
            command: "cd '/work/app' && agentdocker agy -- --conversation conv-1".into(),
            standby_bound_secs: None,
        };
        let encoded = serde_json::to_value(&bare).unwrap();
        assert_eq!(encoded["kind"], "start_live_channel");
        assert!(encoded.get("standby_bound_secs").is_none());
        assert_eq!(serde_json::from_value::<Fix>(encoded).unwrap(), bare);

        let with_standby = Fix::StartLiveChannel {
            command: "cd '/work/app' && agentdocker agy -- --conversation conv-1".into(),
            standby_bound_secs: Some(28_800),
        };
        let encoded = serde_json::to_value(&with_standby).unwrap();
        assert_eq!(encoded["standby_bound_secs"], 28_800);
        assert_eq!(
            serde_json::from_value::<Fix>(encoded).unwrap(),
            with_standby
        );

        for invalid in [
            serde_json::json!({"kind": "start_live_channel"}),
            serde_json::json!({"kind": "start_live_channel", "command": ""}),
            serde_json::json!({"kind": "start_live_channel", "command": "cd /x\nrm -rf"}),
            serde_json::json!({"kind": "start_live_channel", "command": "ok", "standby_bound_secs": 0}),
            serde_json::json!({"kind": "start_live_channel", "command": "ok", "standby_bound_secs": "8h"}),
        ] {
            assert_eq!(
                serde_json::from_value::<Fix>(invalid.clone()).unwrap(),
                Fix::Other,
                "{invalid}"
            );
        }
    }

    #[test]
    fn antigravity_and_codex_resume_commands_use_folder_prefix_and_validate_ids() {
        let mut agy = AgentRecord::new(
            AgentSpec {
                name: "agy-1".into(),
                runtime: "antigravity".into(),
                workdir: Some("/work/app".into()),
                labels: [("session_id".into(), "conv-initial".into())].into(),
                ..Default::default()
            },
            false,
            born(),
        );
        assert_eq!(
            crate::send_readiness::antigravity_resume_command(&agy, false).as_deref(),
            Some("cd '/work/app' && agentdocker agy -- --conversation conv-initial")
        );
        assert_eq!(
            crate::send_readiness::antigravity_resume_command(&agy, true),
            None
        );
        agy.conversation = Some("conv-switched".into());
        assert_eq!(
            crate::send_readiness::antigravity_resume_command(&agy, false).as_deref(),
            Some("cd '/work/app' && agentdocker agy -- --conversation conv-switched")
        );
        agy.conversation = Some("bad;id".into());
        assert_eq!(
            crate::send_readiness::antigravity_resume_command(&agy, false),
            None
        );

        let uuid = "11111111-2222-4333-8444-555555555555";
        let mut codex = AgentRecord::new(
            AgentSpec {
                name: "codex-1".into(),
                runtime: "codex".into(),
                workdir: Some("/work/app".into()),
                labels: [("session_id".into(), uuid.into())].into(),
                ..Default::default()
            },
            false,
            born(),
        );
        assert_eq!(
            crate::send_readiness::codex_live_resume_command(&codex, false).as_deref(),
            Some(
                "cd '/work/app' && agentdocker codex --resume 11111111-2222-4333-8444-555555555555"
            )
        );
        codex
            .spec
            .labels
            .insert("session_id".into(), "not-a-uuid".into());
        assert_eq!(
            crate::send_readiness::codex_live_resume_command(&codex, false),
            None
        );
    }

    #[test]
    fn first_turn_notice_and_deaf_typed_launch_share_one_readiness_decision() {
        let birth = born();
        let now = birth + chrono::Duration::minutes(5);
        let checkout = if cfg!(windows) {
            r"C:\work\app"
        } else {
            "/work/app"
        };
        let make = |runtime: &str, session_id: &str, managed: bool| {
            let mut agent = AgentRecord::new(
                AgentSpec {
                    name: format!("{runtime}-1"),
                    runtime: runtime.into(),
                    workdir: Some(checkout.into()),
                    labels: [("session_id".into(), session_id.into())].into(),
                    ..Default::default()
                },
                managed,
                birth,
            );
            agent.status = AgentStatus::Running;
            agent.started_at = Some(birth);
            agent.process_started_at = Some(birth);
            agent.project = Some(crate::ProjectRef::directory(checkout));
            agent.adapter_contacts.insert(
                AdapterKind::Hooks,
                AdapterContact {
                    process_started_at: birth,
                    observed_at: now,
                },
            );
            agent
        };

        // Plain Claude without channel flag -> NoIdleWake; with channel flag or managed -> None.
        let plain_claude = make("claude-code", "conv-claude", false);
        let claude_cmd =
            crate::send_readiness::claude_resume_command(&plain_claude, cfg!(windows)).unwrap();
        let claude_decision = decide(&plain_claude, now, None);
        assert!(is_deaf_typed_launch(&plain_claude, &claude_decision));
        assert_eq!(
            first_turn_notice(&plain_claude, now, false),
            Some(FirstTurnNotice::NoIdleWake {
                command: claude_cmd.clone()
            })
        );
        assert_eq!(
            claude_decision.guidance("claude-code", &plain_claude.id),
            no_idle_wake_notice(&claude_cmd)
        );
        assert_eq!(
            fix_notice(&claude_decision),
            Some(no_idle_wake_notice(&claude_cmd))
        );
        assert_eq!(first_turn_notice(&plain_claude, now, true), None);
        let managed_claude = make("claude-code", "conv-claude", true);
        assert_eq!(first_turn_notice(&managed_claude, now, false), None);
        assert!(!is_deaf_typed_launch(
            &managed_claude,
            &decide(&managed_claude, now, None)
        ));

        // Plain Codex with UUID -> NoIdleWake; with unreported channel or ready delivery -> None.
        let uuid = "11111111-2222-4333-8444-555555555555";
        let plain_codex = make("codex", uuid, false);
        let codex_cmd =
            crate::send_readiness::codex_live_resume_command(&plain_codex, cfg!(windows)).unwrap();
        let codex_decision = decide(&plain_codex, now, None);
        assert!(is_deaf_typed_launch(&plain_codex, &codex_decision));
        assert_eq!(
            first_turn_notice(&plain_codex, now, false),
            Some(FirstTurnNotice::NoIdleWake {
                command: codex_cmd.clone()
            })
        );
        assert_eq!(
            codex_decision.guidance("codex", &plain_codex.id),
            no_idle_wake_notice(&codex_cmd)
        );
        assert_eq!(first_turn_notice(&plain_codex, now, true), None);

        // Plain Antigravity (Unix): unwrapped without standby -> NoIdleWake; wrapped -> None;
        // plainly resumed with carried standby -> StandbyLimit (never NoIdleWake) and words show bound immediately.
        if !cfg!(windows) {
            let mut plain_agy = make("antigravity", "conv-agy", false);
            // Even before Hooks contact is recorded on the daemon, first_turn_notice simulates it.
            plain_agy.adapter_contacts.clear();
            let agy_cmd =
                crate::send_readiness::antigravity_resume_command(&plain_agy, false).unwrap();
            assert_eq!(
                first_turn_notice(&plain_agy, now, false),
                Some(FirstTurnNotice::NoIdleWake {
                    command: agy_cmd.clone()
                })
            );
            assert_eq!(first_turn_notice(&plain_agy, now, true), None);

            plain_agy.adapter_contacts.insert(
                AdapterKind::Hooks,
                AdapterContact {
                    process_started_at: birth,
                    observed_at: now,
                },
            );
            assert!(is_deaf_typed_launch(
                &plain_agy,
                &decide(&plain_agy, now, None)
            ));

            let mut resumed_agy = plain_agy.clone();
            resumed_agy.standby = Some(crate::agent::Standby {
                bound_secs: 28_800,
                set_by: "user".into(),
                launched: false,
                standing_by: None,
                listening_until: None,
                ended: None,
            });
            let carried_decision = decide(&resumed_agy, now, None);
            assert_eq!(carried_decision.state, State::WaitsForPrompt);
            assert_eq!(crate::agent::standby_clock(&resumed_agy, now), None);
            assert_eq!(
                carried_decision.state.words(&resumed_agy, now),
                "Messages may wait for its next prompt · stands by 8h after turn"
            );
            assert!(!is_deaf_typed_launch(&resumed_agy, &carried_decision));
            assert_eq!(
                first_turn_notice(&resumed_agy, now, false),
                Some(FirstTurnNotice::StandbyLimit {
                    bound_secs: 28_800,
                    command: agy_cmd.clone()
                })
            );
            assert_eq!(
                carried_decision.guidance("antigravity", &resumed_agy.id),
                standby_limit_notice(28_800, &agy_cmd)
            );
            assert_eq!(
                fix_notice(&carried_decision),
                Some(standby_limit_notice(28_800, &agy_cmd))
            );
            assert_eq!(first_turn_notice(&resumed_agy, now, true), None);
        }

        // OpenCode and ended sessions never trigger first_turn_notice or deaf_typed_launch.
        let oc = make("opencode", "conv-oc", false);
        assert_eq!(first_turn_notice(&oc, now, false), None);
        assert!(!is_deaf_typed_launch(&oc, &decide(&oc, now, None)));
        let mut ended = plain_claude;
        ended.status = AgentStatus::Exited { code: Some(0) };
        assert_eq!(first_turn_notice(&ended, now, false), None);
        assert!(!is_deaf_typed_launch(&ended, &decide(&ended, now, None)));
    }

    #[test]
    fn interrupt_turn_fix_renders_approved_managed_and_terminal_words_and_roundtrips() {
        let now = born();
        let mut managed = AgentRecord::new(
            AgentSpec {
                name: "codex-1".into(),
                runtime: "codex".into(),
                tty: true,
                ..Default::default()
            },
            true,
            now,
        );
        managed.status = AgentStatus::Running;
        let managed_fix = interrupt_turn_fix(&managed);
        assert_eq!(
            managed_fix,
            Fix::InterruptTurn {
                key: "Esc".into(),
                attach_command: Some("agentdocker attach codex-1".into()),
            }
        );
        let managed_decision = Decision {
            state: State::WaitsForPrompt,
            fix: managed_fix.clone(),
        };
        assert_eq!(
            managed_decision
                .person_action("codex", "codex-1")
                .as_deref(),
            Some("agentdocker attach codex-1, then press Esc")
        );
        let encoded = serde_json::to_value(&managed_fix).unwrap();
        assert_eq!(encoded["kind"], "interrupt_turn");
        assert_eq!(serde_json::from_value::<Fix>(encoded).unwrap(), managed_fix);

        let mut terminal = managed.clone();
        terminal.managed = false;
        let terminal_fix = interrupt_turn_fix(&terminal);
        let terminal_decision = Decision {
            state: State::WaitsForPrompt,
            fix: terminal_fix.clone(),
        };
        assert_eq!(
            terminal_decision
                .person_action("codex", "codex-1")
                .as_deref(),
            Some("Press Esc in codex-1's terminal: its turn ends and the message arrives")
        );
        assert_eq!(
            serde_json::from_value::<Fix>(serde_json::to_value(&terminal_fix).unwrap()).unwrap(),
            terminal_fix
        );
        // Malformed or unknown payloads fall back to Fix::Other without failing decode.
        assert_eq!(
            serde_json::from_value::<Fix>(serde_json::json!({"kind": "interrupt_turn", "key": ""}))
                .unwrap(),
            Fix::Other
        );
    }

    #[test]
    fn missed_delivery_holds_past_five_minutes_without_reports_and_formats_approved_guidance() {
        let birth = born();
        let missed_at = birth + chrono::Duration::seconds(10);
        // Simulate a long silent tool call (20 minutes with no hook reports).
        let later = missed_at + chrono::Duration::minutes(20);

        let mut verified = AgentRecord::new(
            AgentSpec {
                name: "codex-1".into(),
                runtime: "codex".into(),
                tty: true,
                ..Default::default()
            },
            true,
            birth,
        );
        verified.status = AgentStatus::Running;
        verified.process_started_at = Some(birth);
        // Receiver heartbeat stays current during the long tool call.
        verified.input_delivery = Some(InputDelivery {
            retained: None,
            process_started_at: birth,
            paused: false,
            pause_reason: None,
            reported_at: later - chrono::Duration::seconds(10),
            received: Some(crate::ReceivedInput {
                messages: vec![crate::MessageId::from(String::from("prev"))],
                receipt: crate::InputReceipt::Codex {
                    thread: "t".into(),
                    turn: "turn-0".into(),
                    item: "item-0".into(),
                },
            }),
            received_at: Some(birth + chrono::Duration::seconds(1)),
            typing_until: None,
        });

        let mut unverified = AgentRecord::new(
            AgentSpec {
                name: "claude-1".into(),
                runtime: "claude-code".into(),
                tty: true,
                ..Default::default()
            },
            false,
            birth,
        );
        unverified.status = AgentStatus::Running;
        unverified.process_started_at = Some(birth);
        unverified.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: birth,
                observed_at: missed_at,
            },
        );

        let cases = [
            (
                "pause",
                1,
                State::PauseUnreached,
                "This session is working and has passed a tool step without taking the pause; the notice is kept and arrives when its turn ends.",
            ),
            (
                "resume",
                1,
                State::ResumeUnreached,
                "This session is working and has passed a tool step without taking the resume; the notice is kept and arrives when its turn ends.",
            ),
            (
                "chat",
                3,
                State::WaitingTurnEnd,
                "This session is working and has passed its last tool steps without taking its messages; they are kept and arrive when its turn ends.",
            ),
        ];

        for (kind, consecutive, expected_state, expected_why) in cases {
            let missed = crate::agent::MissedDelivery {
                process_started_at: Some(birth),
                message: crate::MessageId::from(format!("msg-{kind}")),
                kind: kind.into(),
                oldest_waiting_at: birth,
                consecutive,
                last_missed_at: missed_at,
            };
            verified.missed_delivery = Some(missed.clone());
            unverified.missed_delivery = Some(missed);

            let v_dec = decide(&verified, later, None);
            assert_eq!(v_dec.state, expected_state, "{kind} verified past 5m");
            assert_eq!(
                v_dec.person_action("codex", "codex-1").as_deref(),
                Some("agentdocker attach codex-1, then press Esc")
            );
            assert_eq!(
                v_dec.guidance_for("codex", &verified.id, "codex-1"),
                format!(
                    "{expected_why} To end its turn now, run agentdocker attach codex-1, then press Esc."
                )
            );

            let u_dec = decide(&unverified, later, None);
            assert_eq!(u_dec.state, expected_state, "{kind} unverified past 5m");
            assert_eq!(
                u_dec.person_action("claude-code", "claude-1").as_deref(),
                Some("Press Esc in claude-1's terminal: its turn ends and the message arrives")
            );
            assert_eq!(
                u_dec.guidance_for("claude-code", &unverified.id, "claude-1"),
                format!("{expected_why} To end its turn now, press Esc in claude-1's terminal.")
            );
        }

        // A new process generation drops the previous run's missed delivery.
        verified.process_started_at = Some(later);
        let deliv = verified.input_delivery.as_mut().unwrap();
        deliv.process_started_at = later;
        deliv.reported_at = later;
        assert_eq!(
            decide(&verified, later, None).state,
            State::Ready { receiving: false }
        );
    }
}
