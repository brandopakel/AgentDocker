//! Owned-PTY live input channel: positive idle-composer recognition, the
//! three safety gates, and the wake-in-flight / fallback state machine.
//!
//! Unlike an out-of-band MCP channel or JSON-RPC server, an owned PTY shares
//! one input stream with the person's terminal composer. An injected carriage
//! return at the wrong moment could confirm a tool permission prompt, accept
//! an untrusted workspace dialog, or interleave with the person's keystrokes.
//!
//! Nothing here ever injects raw peer message text onto the terminal (which
//! could start with a slash command such as `/quit` or `/clear`), and nothing
//! ever injects the fixed wake line unless **all three** gates hold at the
//! instant of the write:
//!
//! 1. **Lifecycle gate (`PtyLifecycle`)** — derived from the session's hook
//!    activity observations: neither pre-`SessionStart` (`Starting`), nor
//!    inside a turn (`InTurn`), nor inside or awaiting confirmation of a tool
//!    call (`InToolCall`), nor waiting on a prompt (`Waiting`).
//! 2. **Turn-end gate (`PtyTurnEnd`)** — derived from how the session last
//!    became idle: `SessionStart` before any prompt (`SessionReady`), a turn
//!    the model finished cleanly with `fully_idle: true` (`Completed`), or a
//!    user-cancelled turn (`UserCanceled`) after [`CANCEL_QUIET`] has passed,
//!    with no provider block holding the queue.
//! 3. **Positive composer gate (`ComposerTracker` + `typing::decide`)** — pure
//!    allow-list recognition of an empty, settled idle composer on the
//!    rendered `vt100::Screen` (never a deny-list of dialog words), with zero
//!    incomplete escape/synchronized-output framing, settled for at least
//!    [`COMPOSER_SETTLE`], and `typing::decide == Hold::Deliver`.
//!
//! Pure: no clock, no I/O, no async.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::typing::{self, Hold};
use crate::wait::{ReportedActivity, TurnEndKind};
use crate::{AgentRecord, MessageId};

/// Environment variable set on the `agy` child spawned by `agentdocker agy`'s
/// owned-PTY wrapper, carrying the wrapper's own PID. Hooks treat the session
/// as wrapped only when `agy`'s direct parent PID equals this value (never for
/// a nested child or a reparented process after the wrapper exits).
pub const PTY_CHANNEL_WRAPPER_ENV: &str = "AGENTDOCKER_PTY_CHANNEL_WRAPPER";

/// The fixed, slash-free prompt line the PTY channel writes to wake an idle
/// session so its `PreInvocation(0)` hook delivers queued messages.
pub const PTY_WAKE_LINE: &str = "[AgentDocker wake] Read queued messages.";

/// [`PTY_WAKE_LINE`] terminated with carriage return for PTY submission.
pub const PTY_WAKE_BYTES: &[u8] = b"[AgentDocker wake] Read queued messages.\r";

/// Single `Ctrl-U` byte sent at most once when a timed-out wake line is still
/// sitting unsubmitted in the idle composer with zero user keystrokes since.
pub const PTY_CTRL_U: &[u8] = b"\x15";

/// Minimum quiet after the last PTY output chunk before a composer screen can
/// count as settled.
pub const COMPOSER_SETTLE: Duration = Duration::milliseconds(150);

/// Quiet required after `Stop(USER_CANCELED)` before an idle wake may fire,
/// giving the person room to type a correction after pressing `Esc`.
pub const CANCEL_QUIET: Duration = Duration::seconds(10);

/// How long an idle unrecognised screen may stand after Gates (a) and (b)
/// open before the PTY channel marks itself `Paused(ComposerUnrecognised)`.
pub const UNRECOGNISED_PAUSE_AFTER: Duration = Duration::seconds(3);

/// How often an owner says again that it does not recognise the screen while
/// the record is not yet paused. The record pauses on the first such report
/// that comes [`UNRECOGNISED_PAUSE_AFTER`] after the first, so one a second is
/// enough: said at every tick, the reports queue behind a slow daemon and the
/// one that crosses the mark arrives late, with every other report behind it.
pub const UNRECOGNISED_REPORT_EVERY: Duration = Duration::seconds(1);

/// Whether an owner whose screen is still unrecognised owes the record
/// another report: none sent yet, or the last one
/// [`UNRECOGNISED_REPORT_EVERY`] ago.
#[must_use]
pub fn unrecognised_report_due(last_report_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last_report_at.is_none_or(|at| now - at >= UNRECOGNISED_REPORT_EVERY)
}

/// How long a wake line in flight waits for `PreInvocation` before timing out.
pub const WAKE_IN_FLIGHT_TIMEOUT: Duration = Duration::seconds(15);

/// Bounded window after a timed-out wake during which a late submission of
/// [`PTY_WAKE_LINE`] is still recognised as the channel's turn (`F4`).
pub const LATE_WAKE_WINDOW: Duration = Duration::minutes(5);

/// How fresh a controller's report must be to count as current.
pub const CHANNEL_CURRENT_FOR: Duration = Duration::seconds(90);

/// Smallest terminal width at which `"? for shortcuts"` and the `'─'` box
/// render intact.
pub const MIN_COMPOSER_COLS: u16 = 20;

/// Smallest terminal height at which the composer box and footer fit cleanly.
pub const MIN_COMPOSER_ROWS: u16 = 6;

const COMPOSER_FOOTER_PREFIX: &str = "? for shortcuts";

/// Whether `prompt` is the channel's fixed wake line.
pub fn is_wake_prompt(prompt: &str) -> bool {
    prompt.trim() == PTY_WAKE_LINE
}

/// Which PTY ownership surface drives the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyChannelSurface {
    /// Daemon-owned PTY (`owner.rs` / `supervisor.rs`: card start, crews,
    /// `Agentfile`, `run --tty`).
    Supervised,
    /// Interactive terminal wrapper (`agentdocker agy`, guided start), fenced
    /// by an `InputBinding` token.
    TerminalWrapper,
    #[serde(other)]
    Unknown,
}

/// Why a PTY channel paused wake injection and fell back to `Stop`-hook
/// standby.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyPauseKind {
    /// Gates (a) and (b) are idle, but the settled screen does not match the
    /// known composer allow-list (e.g. an unrecognised CLI version or layout).
    ComposerUnrecognised,
    /// An injected wake line produced no `PreInvocation` within
    /// [`WAKE_IN_FLIGHT_TIMEOUT`].
    WakeNotTaken,
    /// The bound terminal wrapper process exited while the session lived on.
    ControllerEnded,
    #[serde(other)]
    Unknown,
}

impl PtyPauseKind {
    pub fn words(self) -> &'static str {
        match self {
            Self::ComposerUnrecognised => "composer screen not recognised",
            Self::WakeNotTaken => "wake line was not taken",
            Self::ControllerEnded => "the bound controller ended",
            Self::Unknown => "delivery paused",
        }
    }
}

/// A standing pause on a PTY channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyChannelPause {
    pub kind: PtyPauseKind,
    pub at: DateTime<Utc>,
}

/// What the composer allow-list saw on the PTY screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyScreenObservation {
    /// No settled observation yet.
    Unseen,
    /// Empty, focused idle composer positively recognised.
    EmptyIdle,
    /// Recognised composer box holding unsent user text past typing quiet.
    DraftPresent,
    /// Screen does not match the composer allow-list.
    Unrecognised,
    /// The receiver is live, but has no settled frame to classify.
    Unsettled,
    #[serde(other)]
    Unknown,
}

/// One wake injection awaiting its `PreInvocation` turn (or remembered
/// briefly after a timeout so a late submission still follows channel rules).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyWakeRecord {
    pub injected_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageId>,
}

/// Durable PTY channel state stored on [`AgentRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyChannelRecord {
    pub process_started_at: DateTime<Utc>,
    pub surface: PtyChannelSurface,
    pub screen: PtyScreenObservation,
    /// Set once Gate (c) positively matches `EmptyIdle` at least once for
    /// this process generation; prevents claiming `Ready` on an unrecognised
    /// CLI version before the 3 s unrecognised pause fires.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_matched_idle: bool,
    /// When an idle unrecognised screen began standing, for the 3 s pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unrecognised_since: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typing_until: Option<DateTime<Utc>>,
    /// Since when the empty idle composer has stood with nothing drawn, as
    /// its controller last reported it; `None` on any other screen. It is
    /// what tells a turn the person cancelled, which the CLI ends with no
    /// hook, from one still running ([`derive_hook_gates`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_since: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_in_flight: Option<PtyWakeRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_wake: Option<PtyWakeRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<PtyChannelPause>,
    pub reported_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at: Option<DateTime<Utc>>,
}

/// What a PTY controller reports to the daemon (`Request::ReportPtyChannel`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PtyChannelReport {
    State {
        surface: PtyChannelSurface,
        screen: PtyScreenObservation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        typing_until: Option<DateTime<Utc>>,
        /// On an `empty_idle` screen, when the CLI last drew anything:
        /// since when that composer has stood ([`ComposerTracker::idle_since`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_since: Option<DateTime<Utc>>,
    },
    WakeInjected {
        surface: PtyChannelSurface,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        messages: Vec<MessageId>,
    },
    WakeTimedOut {
        surface: PtyChannelSurface,
        /// Whether a single `^U` restored `EmptyIdle` (`F3`); when `false`,
        /// pauses with `ComposerUnrecognised` and never sends another `^U`.
        cleared_to_idle: bool,
    },
}

/// The last state the PTY owner sent. Output can keep arriving faster than
/// the composer settles, so the receiver's clock runs independently of it.
#[derive(Default)]
pub struct PtyReportClock {
    last_report_at: Option<DateTime<Utc>>,
    screen: Option<PtyScreenObservation>,
    typing_until: Option<DateTime<Utc>>,
    idle_since: Option<DateTime<Utc>>,
}

impl PtyReportClock {
    /// Record only reports the owner could actually enqueue.
    pub fn sent(&mut self, report: &PtyChannelReport, now: DateTime<Utc>) {
        self.last_report_at = Some(now);
        if let PtyChannelReport::State {
            screen,
            typing_until,
            idle_since,
            ..
        } = report
        {
            self.screen = Some(*screen);
            self.typing_until = *typing_until;
            self.idle_since = *idle_since;
        }
    }

    fn due(&self, now: DateTime<Utc>) -> bool {
        self.last_report_at
            .is_none_or(|at| now - at >= Duration::seconds(30))
    }

    /// Also called just after feeding a batch of output. Never consult the
    /// previous composer or infer a turn end from a frame still being drawn.
    pub fn unsettled(
        &self,
        surface: PtyChannelSurface,
        last_typed_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<PtyChannelReport> {
        self.due(now).then(|| PtyChannelReport::State {
            surface,
            screen: PtyScreenObservation::Unsettled,
            typing_until: typing_until(last_typed_at, now),
            idle_since: None,
        })
    }

    /// On a timer tick, report changes immediately and repeat stable states
    /// often enough for both freshness and the recognition grace period.
    pub fn on_tick(
        &self,
        surface: PtyChannelSurface,
        tracker: &ComposerTracker,
        last_typed_at: Option<DateTime<Utc>>,
        lifecycle_allows_wake: bool,
        paused: bool,
        now: DateTime<Utc>,
    ) -> Option<PtyChannelReport> {
        let Some(screen) = tracker.observation_at(now) else {
            return self.unsettled(surface, last_typed_at, now);
        };
        let typing_until = typing_until(last_typed_at, now);
        let idle_since = tracker.idle_since(now);
        // A freshly drawn idle composer during a turn can be the only
        // evidence of a cancellation that ran no hook.
        let stood_anew =
            !lifecycle_allows_wake && idle_since.is_some() && idle_since != self.idle_since;
        let retry = screen == PtyScreenObservation::Unrecognised
            && !paused
            && lifecycle_allows_wake
            && unrecognised_report_due(self.last_report_at, now);
        (self.screen != Some(screen)
            || self.typing_until != typing_until
            || stood_anew
            || retry
            || self.due(now))
        .then_some(PtyChannelReport::State {
            surface,
            screen,
            typing_until,
            idle_since,
        })
    }
}

fn typing_until(last_typed_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match typing::decide(last_typed_at, now) {
        Hold::Until(until) => Some(until),
        Hold::Deliver => None,
    }
}

/// Outcome of acknowledging messages on a turn when a PTY channel is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeAckOutcome {
    /// Ordinary turn acknowledgement (or no wake was pending).
    Ordinary,
    /// Completed an in-flight PTY wake within [`WAKE_IN_FLIGHT_TIMEOUT`].
    CompletedInFlight,
    /// Completed a late PTY wake after its sender had already been told
    /// `"not read"` (`F4`); carries the message IDs to notify as read now.
    CompletedLate { messages: Vec<MessageId> },
}

impl PtyChannelRecord {
    pub fn new(
        process_started_at: DateTime<Utc>,
        surface: PtyChannelSurface,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            process_started_at,
            surface,
            screen: PtyScreenObservation::Unseen,
            has_matched_idle: false,
            unrecognised_since: None,
            typing_until: None,
            idle_since: None,
            wake_in_flight: None,
            late_wake: None,
            paused: None,
            reported_at: now,
            received_at: None,
        }
    }

    pub fn for_generation(&self, generation: Option<DateTime<Utc>>) -> bool {
        generation == Some(self.process_started_at)
    }

    pub fn paused_for(&self, generation: Option<DateTime<Utc>>) -> Option<&PtyChannelPause> {
        self.paused
            .as_ref()
            .filter(|_| self.for_generation(generation))
    }

    pub fn held_for_typing(
        &self,
        generation: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        self.typing_until
            .filter(|until| now < *until)
            .filter(|_| self.paused.is_none() && self.for_generation(generation))
    }

    pub fn current_for(&self, generation: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        self.paused.is_none()
            && self.for_generation(generation)
            && self.reported_at >= self.process_started_at
            && self.reported_at <= now
            && now - self.reported_at < CHANNEL_CURRENT_FOR
    }

    pub fn received_for(&self, generation: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        self.for_generation(generation)
            && self
                .received_at
                .is_some_and(|at| at >= self.process_started_at && at <= now)
    }

    /// Whether this PTY channel actively wakes the session now (current,
    /// unpaused, and having positively recognised the composer at least once),
    /// so `Stop`-hook standby may yield to it. When `false` (paused, stale,
    /// or not yet recognised), `Stop`-hook standby runs as the fallback.
    pub fn suppresses_standby(
        &self,
        generation: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> bool {
        self.has_matched_idle && self.current_for(generation, now)
    }
}

/// Whether `record` has an active, unpaused owned-PTY channel that should
/// suppress `Stop`-hook standby now (`D1`, `F5`).
///
/// Includes the initial `-i` turn bootstrap window before `agy` has painted its
/// first idle screen (`!has_matched_idle` with `paused.is_none()` and
/// `unrecognised_since.is_none()` while an `InputBinding` or supervised PTY
/// owns this generation), because `agy` keeps its `Working...` spinner up until
/// the first `Stop` hook exits. Once the first idle screen renders, either
/// Gate (c) matches `EmptyIdle` (`has_matched_idle = true`) or, on an
/// unrecognised layout, `UNRECOGNISED_PAUSE_AFTER` (`3s`) sets `paused` so
/// subsequent turns fall back automatically to `Stop`-hook standby.
pub fn record_suppresses_standby(record: &AgentRecord, now: DateTime<Utc>) -> bool {
    if !record.status.is_live() || record.spec.runtime != "antigravity" {
        return false;
    }
    let Some(born) = record.process_started_at else {
        return false;
    };
    let pty = record
        .pty_channel
        .as_ref()
        .filter(|pty| pty.for_generation(Some(born)));
    if pty.is_some_and(|pty| pty.paused.is_some()) {
        return false;
    }
    if pty.is_some_and(|pty| pty.suppresses_standby(Some(born), now)) {
        return true;
    }
    let has_live_pty_owner = record
        .input_binding
        .as_ref()
        .is_some_and(|b| b.provider.process.started_at == born)
        || (record.managed && record.spec.tty && record.owner.is_some());
    has_live_pty_owner
        && pty.is_none_or(|pty| !pty.has_matched_idle && pty.unrecognised_since.is_none())
}

impl PtyChannelRecord {
    /// Whether `PreInvocation(0)` with [`PTY_WAKE_LINE`] at `now` belongs to
    /// an active or recently timed-out wake (`S1` + `F4`).
    pub fn accepts_wake_turn(&self, generation: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        if !self.for_generation(generation) {
            return false;
        }
        if self.wake_in_flight.is_some() {
            return true;
        }
        self.late_wake.as_ref().is_some_and(|late| {
            now >= late.injected_at && now - late.injected_at <= LATE_WAKE_WINDOW
        })
    }

    /// Apply a controller report under the funnel rules (`D1`, `D4`, `F3`, `F4`).
    /// `idle_gates_open` is `true` when Gates (a) and (b) currently allow
    /// waking (or `CancelQuiet`), and `clean_turn_after` is the timestamp of
    /// the latest completed turn (`TurnEndKind::Completed`), if any.
    pub fn apply_report(
        &mut self,
        report: PtyChannelReport,
        observed_at: DateTime<Utc>,
        idle_gates_open: bool,
        clean_turn_after: Option<DateTime<Utc>>,
    ) {
        self.reported_at = observed_at;
        if let Some(late) = &self.late_wake
            && observed_at - late.injected_at > LATE_WAKE_WINDOW
        {
            self.late_wake = None;
        }
        match report {
            PtyChannelReport::State {
                surface,
                screen,
                typing_until,
                idle_since,
            } => {
                self.surface = surface;
                self.screen = screen;
                self.typing_until = typing_until;
                self.idle_since = idle_since.filter(|_| screen == PtyScreenObservation::EmptyIdle);
                match screen {
                    PtyScreenObservation::EmptyIdle => {
                        self.has_matched_idle = true;
                        self.unrecognised_since = None;
                        if let Some(pause) = &self.paused {
                            let clear = match pause.kind {
                                PtyPauseKind::ComposerUnrecognised => true,
                                PtyPauseKind::WakeNotTaken => {
                                    clean_turn_after.is_some_and(|turn_at| turn_at > pause.at)
                                }
                                PtyPauseKind::ControllerEnded | PtyPauseKind::Unknown => false,
                            };
                            if clear {
                                self.paused = None;
                            }
                        }
                    }
                    PtyScreenObservation::DraftPresent => {
                        self.has_matched_idle = true;
                        self.unrecognised_since = None;
                    }
                    PtyScreenObservation::Unrecognised => {
                        if idle_gates_open && self.wake_in_flight.is_none() {
                            let since = *self.unrecognised_since.get_or_insert(observed_at);
                            if self.paused.is_none()
                                && observed_at - since >= UNRECOGNISED_PAUSE_AFTER
                            {
                                self.paused = Some(PtyChannelPause {
                                    kind: PtyPauseKind::ComposerUnrecognised,
                                    at: observed_at,
                                });
                            }
                        } else {
                            self.unrecognised_since = None;
                        }
                    }
                    PtyScreenObservation::Unseen
                    | PtyScreenObservation::Unsettled
                    | PtyScreenObservation::Unknown => {}
                }
            }
            PtyChannelReport::WakeInjected { surface, messages } => {
                self.surface = surface;
                self.unrecognised_since = None;
                self.typing_until = None;
                self.wake_in_flight = Some(PtyWakeRecord {
                    injected_at: observed_at,
                    messages,
                });
            }
            PtyChannelReport::WakeTimedOut {
                surface,
                cleared_to_idle,
            } => {
                self.surface = surface;
                if let Some(in_flight) = self.wake_in_flight.take() {
                    self.late_wake = Some(in_flight);
                }
                self.screen = if cleared_to_idle {
                    PtyScreenObservation::EmptyIdle
                } else {
                    PtyScreenObservation::Unrecognised
                };
                self.paused = Some(PtyChannelPause {
                    kind: if cleared_to_idle {
                        PtyPauseKind::WakeNotTaken
                    } else {
                        PtyPauseKind::ComposerUnrecognised
                    },
                    at: observed_at,
                });
            }
        }
    }

    /// Note that the bound wrapper process ended (`tend_controllers`).
    pub fn note_controller_ended(&mut self, now: DateTime<Utc>) {
        self.paused = Some(PtyChannelPause {
            kind: PtyPauseKind::ControllerEnded,
            at: now,
        });
        self.typing_until = None;
        self.reported_at = now;
    }

    /// Settle queue acknowledgements made during a turn (`D1`, `F4`).
    pub fn note_acknowledged(
        &mut self,
        acknowledged: &[MessageId],
        now: DateTime<Utc>,
    ) -> WakeAckOutcome {
        if acknowledged.is_empty() {
            return WakeAckOutcome::Ordinary;
        }
        if self.wake_in_flight.take().is_some() {
            self.paused = None;
            self.typing_until = None;
            self.received_at = Some(now);
            self.reported_at = self.reported_at.max(now);
            return WakeAckOutcome::CompletedInFlight;
        }
        if let Some(late) = self.late_wake.take()
            && now >= late.injected_at
            && now - late.injected_at <= LATE_WAKE_WINDOW
        {
            let matched: Vec<MessageId> = late
                .messages
                .into_iter()
                .filter(|id| acknowledged.contains(id))
                .collect();
            self.paused = None;
            self.typing_until = None;
            self.received_at = Some(now);
            self.reported_at = self.reported_at.max(now);
            if !matched.is_empty() {
                return WakeAckOutcome::CompletedLate { messages: matched };
            }
            return WakeAckOutcome::CompletedInFlight;
        }
        WakeAckOutcome::Ordinary
    }
}

/// Gate (a): session lifecycle derived from the hook adapter's `ReportActivity`
/// observations (`F1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtyLifecycle {
    /// Process started, no hook activity reported yet for this generation.
    Starting,
    /// Session is between turns (`SessionStart` or `Stop`).
    Idle,
    /// Model turn is running (`PreInvocation` or `PostToolUse`).
    InTurn,
    /// A tool call began (`PreToolUse`) and has not yet finished or been
    /// superseded by the next `PreInvocation` / `Stop`.
    InToolCall { tool: String },
    /// Waiting on the person (`PermissionRequest` / `Notification`).
    Waiting,
}

impl PtyLifecycle {
    pub fn allows_wake(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// Gate (b): turn-end readiness derived from the hook adapter's `ReportActivity`
/// observations (`F1`) plus provider availability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtyTurnEnd {
    /// Positive idle state (`SessionReady`, `Completed`, or `UserCanceled`
    /// past [`CANCEL_QUIET`]) with no provider block.
    Allow,
    /// Inside the [`CANCEL_QUIET`] hold after `Stop(USER_CANCELED)`.
    CancelQuiet { until: DateTime<Utc> },
    /// Inside a turn, stopped on an error/limit, `fully_idle: false`, or
    /// blocked by a provider limit.
    Blocked,
}

impl PtyTurnEnd {
    pub fn allows_wake(self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Derive Gate (a) and Gate (b) from `agent`'s recorded observations and
/// `provider_blocked` (`F1` — zero extra RPCs on hooks).
pub fn derive_hook_gates(
    agent: &AgentRecord,
    provider_blocked: bool,
    now: DateTime<Utc>,
) -> (PtyLifecycle, PtyTurnEnd) {
    if !agent.status.is_live() {
        return (PtyLifecycle::Starting, PtyTurnEnd::Blocked);
    }
    let Some(born) = agent.process_started_at else {
        return (PtyLifecycle::Starting, PtyTurnEnd::Blocked);
    };
    let Some(obs) = agent
        .reported_activity
        .as_ref()
        .filter(|obs| obs.source.is_none() && obs.observed_at >= born)
    else {
        return (PtyLifecycle::Starting, PtyTurnEnd::Blocked);
    };
    // A turn the person cancels with Esc ends with no hook at all: the last
    // word of the hooks stays "in a turn" for good. The terminal says
    // otherwise: the empty idle composer, drawn after that last word and
    // standing since. A running turn never shows it (its composer row reads
    // `esc to cancel`), so it is taken as a cancel, with a cancel's quiet.
    // Not so after a turn whose own end said it left work running: there the
    // empty composer is expected, the session is busy, and the gates stay
    // closed until a later hook says otherwise.
    if obs.activity != ReportedActivity::Idle
        && obs.turn_end != Some(TurnEndKind::BackgroundWork)
        && let Some(stood_since) = idle_composer_since(agent, born, obs.observed_at)
    {
        if provider_blocked {
            return (PtyLifecycle::Idle, PtyTurnEnd::Blocked);
        }
        let until = stood_since + CANCEL_QUIET;
        let turn_end = if now < until {
            PtyTurnEnd::CancelQuiet { until }
        } else {
            PtyTurnEnd::Allow
        };
        return (PtyLifecycle::Idle, turn_end);
    }
    match obs.activity {
        ReportedActivity::Working => {
            let lifecycle = match &obs.tool {
                Some(tool) if !tool.is_empty() => PtyLifecycle::InToolCall { tool: tool.clone() },
                _ => PtyLifecycle::InTurn,
            };
            (lifecycle, PtyTurnEnd::Blocked)
        }
        ReportedActivity::Waiting => (PtyLifecycle::Waiting, PtyTurnEnd::Blocked),
        ReportedActivity::Idle => {
            if provider_blocked {
                return (PtyLifecycle::Idle, PtyTurnEnd::Blocked);
            }
            let turn_end = match obs.turn_end {
                Some(TurnEndKind::SessionReady | TurnEndKind::Completed) => PtyTurnEnd::Allow,
                Some(TurnEndKind::UserCanceled) => {
                    let until = obs.observed_at + CANCEL_QUIET;
                    if now < until {
                        PtyTurnEnd::CancelQuiet { until }
                    } else {
                        PtyTurnEnd::Allow
                    }
                }
                Some(
                    TurnEndKind::StoppedOrError
                    | TurnEndKind::BackgroundWork
                    | TurnEndKind::Unknown,
                )
                | None => PtyTurnEnd::Blocked,
            };
            (PtyLifecycle::Idle, turn_end)
        }
    }
}

/// Since when this process's owned terminal has shown the empty idle composer
/// with nothing drawn, if that began after `after`: what a controller's last
/// state report says, for a record whose hooks have said nothing since.
fn idle_composer_since(
    agent: &AgentRecord,
    born: DateTime<Utc>,
    after: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let pty = agent
        .pty_channel
        .as_ref()
        .filter(|pty| pty.for_generation(Some(born)))?;
    if pty.screen != PtyScreenObservation::EmptyIdle {
        return None;
    }
    pty.idle_since.filter(|since| *since > after)
}

/// Timestamp of the latest cleanly completed turn for this process generation,
/// used to lift a `WakeNotTaken` pause once a turn succeeds (`D1`).
pub fn latest_completed_turn(agent: &AgentRecord) -> Option<DateTime<Utc>> {
    let born = agent.process_started_at?;
    let obs = agent.reported_activity.as_ref()?;
    (obs.source.is_none()
        && obs.observed_at >= born
        && obs.activity == ReportedActivity::Idle
        && obs.turn_end == Some(TurnEndKind::Completed))
    .then_some(obs.observed_at)
}

/// Classification of a rendered `vt100::Screen` under Gate (c)'s positive
/// allow-list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenMatch {
    /// Empty, focused idle composer at `prompt_row`, cursor at `(prompt_row, 2)`.
    EmptyIdle { prompt_row: u16 },
    /// Exact composer box holding [`PTY_WAKE_LINE`] unsubmitted at the end of
    /// the line (`D1` / `F3`).
    OurUnsubmittedWakeLine { prompt_row: u16 },
    /// Recognised composer box holding unsent user draft text (`D4`).
    DraftPresent,
    /// Anything else: active turn, permission prompt, workspace trust dialog,
    /// slash-command modal, alternate screen, hidden cursor, or unknown UI.
    Unrecognised,
}

fn cell_text(screen: &vt100::Screen, row: u16, col: u16) -> &str {
    screen.cell(row, col).map_or("", vt100::Cell::contents)
}

fn is_blank_cell(screen: &vt100::Screen, row: u16, col: u16) -> bool {
    let text = cell_text(screen, row, col);
    text.is_empty() || text == " "
}

fn is_full_horizontal_rule(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    (0..cols).all(|col| cell_text(screen, row, col) == "─")
}

fn is_blank_row(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    (0..cols).all(|col| is_blank_cell(screen, row, col))
}

fn row_starts_with_ascii(screen: &vt100::Screen, row: u16, cols: u16, prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    if usize::from(cols) < bytes.len() {
        return false;
    }
    for (idx, expected) in bytes.iter().copied().enumerate() {
        let col = idx as u16;
        let text = cell_text(screen, row, col);
        let actual = if text.is_empty() {
            b" "
        } else {
            text.as_bytes()
        };
        if actual != [expected] {
            return false;
        }
    }
    true
}

fn has_shortcuts_footer(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    if !row_starts_with_ascii(screen, row, cols, COMPOSER_FOOTER_PREFIX) {
        return false;
    }
    let after = COMPOSER_FOOTER_PREFIX.len() as u16;
    after >= cols || is_blank_cell(screen, row, after)
}

/// When the person types into the idle composer, `agy` erases the left-side
/// `"? for shortcuts"` hint (`\x1b[1K`), leaving leading spaces before any
/// right-aligned mode/model badge (whereas an active turn writes `"esc to cancel"`
/// starting at column 0). `EmptyIdle` still strictly requires
/// [`has_shortcuts_footer`]; non-empty drafts and unsubmitted wake lines accept
/// either the shortcuts hint or the erased blank left margin.
fn has_non_empty_composer_footer(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    has_shortcuts_footer(screen, row, cols)
        || (0..(COMPOSER_FOOTER_PREFIX.len() as u16).min(cols))
            .all(|col| is_blank_cell(screen, row, col))
}

/// Under `NO_COLOR=1` or `TERM=dumb`, Lipgloss omits the grey RGB foreground on
/// `agy`'s mode placeholder (`"Auto mode: ... (shift+tab to cycle)"` or its
/// narrow `"..."` truncation). Recognise that exact placeholder shape when the
/// cursor is at column 2 and `"? for shortcuts"` is visible below (a real user
/// draft erases `"? for shortcuts"` on `agy`).
fn is_uncolored_mode_placeholder(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    let mut text = String::with_capacity(usize::from(cols));
    for col in 2..cols {
        let cell = cell_text(screen, row, col);
        text.push_str(if cell.is_empty() { " " } else { cell });
    }
    let trimmed = text.trim_end();
    (trimmed.starts_with("Auto mode: ")
        || trimmed.starts_with("Ask mode: ")
        || trimmed.starts_with("Plan mode: "))
        && (trimmed.ends_with("(shift+tab to cycle)") || trimmed.ends_with("..."))
}

/// Evaluate Gate (c)'s positive allow-list against `screen`.
pub fn recognise_screen(screen: &vt100::Screen) -> ScreenMatch {
    let (rows, cols) = screen.size();
    if cols < MIN_COMPOSER_COLS || rows < MIN_COMPOSER_ROWS {
        return ScreenMatch::Unrecognised;
    }
    if screen.alternate_screen() || screen.hide_cursor() {
        return ScreenMatch::Unrecognised;
    }
    let (cur_row, cur_col) = screen.cursor_position();

    // Fast path: check single-line composer centred on `cur_row`.
    if cur_row >= 1
        && cur_row + 2 < rows
        && is_full_horizontal_rule(screen, cur_row - 1, cols)
        && is_full_horizontal_rule(screen, cur_row + 1, cols)
        && row_starts_with_ascii(screen, cur_row, cols, "> ")
        && ((cur_row + 3)..rows).all(|rr| is_blank_row(screen, rr, cols))
    {
        if cur_col == 2 {
            let all_placeholder_or_blank =
                (2..cols).all(|col| {
                    is_blank_cell(screen, cur_row, col)
                        || screen
                            .cell(screen.cursor_position().0, col)
                            .is_some_and(|cell| cell.fgcolor() != vt100::Color::Default)
                }) || is_uncolored_mode_placeholder(screen, cur_row, cols);
            if all_placeholder_or_blank {
                if has_shortcuts_footer(screen, cur_row + 2, cols) {
                    return ScreenMatch::EmptyIdle {
                        prompt_row: cur_row,
                    };
                }
                return ScreenMatch::Unrecognised;
            }
            if has_non_empty_composer_footer(screen, cur_row + 2, cols) {
                return ScreenMatch::DraftPresent;
            }
            return ScreenMatch::Unrecognised;
        }

        if !has_non_empty_composer_footer(screen, cur_row + 2, cols) {
            return ScreenMatch::Unrecognised;
        }

        // Check if the single-line composer holds our exact unsubmitted wake line.
        let wake_end = 2usize + PTY_WAKE_LINE.len();
        if usize::from(cols) > wake_end
            && usize::from(cur_col) == wake_end
            && row_starts_with_ascii(screen, cur_row, cols, &format!("> {PTY_WAKE_LINE}"))
            && ((wake_end as u16)..cols).all(|col| is_blank_cell(screen, cur_row, col))
        {
            return ScreenMatch::OurUnsubmittedWakeLine {
                prompt_row: cur_row,
            };
        }

        return ScreenMatch::DraftPresent;
    }

    // Check for a multi-line (wrapped) user draft inside a recognised composer box:
    // top `'─'` rule at `top`, `"> "` at `top + 1`, bottom `'─'` rule at `bot` (`bot > top + 2`),
    // composer footer at `bot + 1`, blank rows below `bot + 1`, and cursor inside `(top + 1)..bot`.
    for bot in (2..(rows - 1)).rev() {
        if !is_full_horizontal_rule(screen, bot, cols) {
            continue;
        }
        if !has_non_empty_composer_footer(screen, bot + 1, cols) {
            break;
        }
        if !((bot + 2)..rows).all(|rr| is_blank_row(screen, rr, cols)) {
            break;
        }
        for top in (0..=(bot - 2)).rev() {
            if is_full_horizontal_rule(screen, top, cols) {
                if row_starts_with_ascii(screen, top + 1, cols, "> ")
                    && cur_row > top
                    && cur_row < bot
                {
                    return ScreenMatch::DraftPresent;
                }
                break;
            }
        }
        break;
    }

    ScreenMatch::Unrecognised
}

/// Tracks ANSI framing state that `vt100::Screen` does not expose directly:
/// incomplete trailing escape sequences and DEC `?2026` synchronized updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EscapeState {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

/// A sequence `vt100` leaves undone that moves the cursor or draws, and that
/// a CLI's renderer does send: applied by [`ComposerTracker::feed`] at the
/// byte that ends it, so the model keeps the screen the terminal shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undone {
    /// `CSI n Z`: back `n` tab stops.
    TabBack(u16),
    /// `CSI n I`: forward `n` tab stops.
    TabForward(u16),
    /// ``CSI n ` ``: to column `n`.
    Column(u16),
    /// `CSI n a`: right `n` columns.
    Right(u16),
    /// `CSI n e`: down `n` rows.
    Down(u16),
    /// `CSI r ; c f`: to row `r`, column `c`.
    Position(u16, u16),
    /// `CSI n b`: the character before the cursor, `n` more times.
    Repeat(u16),
    /// `CSI s` and `CSI u`: the cursor kept and put back.
    SaveCursor,
    RestoreCursor,
    /// `ESC D` and `ESC E`: down a row, and to the start of the next.
    Index,
    NextLine,
}

/// A control sequence as both the parser's report and this module's own
/// reading of the bytes give it: its private marker (`<`, `=`, `>`, `?`), its
/// last intermediate byte, the first value of each parameter and the byte
/// that ends it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Csi {
    private: Option<u8>,
    intermediate: Option<u8>,
    params: Vec<u16>,
    last: u8,
}

/// DEC private modes that swap the screen, move the cursor or change where
/// drawing lands. Every other private mode changes no cell: the cursor's
/// look, the mouse, focus, paste, the keyboard, held output.
const LAYOUT_MODES: &[u16] = &[3, 6, 45, 47, 69, 1047, 1048, 1049];

impl Csi {
    fn from_bytes(buf: &[u8], last: u8) -> Self {
        let private = buf
            .first()
            .copied()
            .filter(|byte| (b'<'..=b'?').contains(byte));
        let intermediate = buf
            .last()
            .copied()
            .filter(|byte| (0x20..=0x2f).contains(byte));
        let digits = &buf[usize::from(private.is_some())..];
        let digits = &digits[..digits.len() - usize::from(intermediate.is_some())];
        let params = digits
            .split(|byte| *byte == b';')
            .map(|param| {
                param
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .fold(0u16, |value, digit| {
                        value
                            .saturating_mul(10)
                            .saturating_add(u16::from(digit - b'0'))
                    })
            })
            .collect();
        Self {
            private,
            intermediate,
            params,
            last,
        }
    }

    fn modes(&self) -> Vec<Mode> {
        let private = self.private.is_some();
        self.params
            .iter()
            .filter(|number| !private || LAYOUT_MODES.contains(number))
            .map(|number| Mode {
                private,
                number: *number,
            })
            .collect()
    }

    /// Whether a sequence with a private marker or an intermediate byte
    /// draws or moves. Most only ask, or set how keys, the mouse or the
    /// cursor behave; these few erase, shift, fill or reset.
    fn marked_draws(&self) -> bool {
        match (self.private, self.intermediate, self.last) {
            (Some(b'?'), None, b'J' | b'K') => true,
            (Some(b'?'), None, b'h' | b'l') => self
                .params
                .iter()
                .any(|number| LAYOUT_MODES.contains(number)),
            (_, Some(b' '), b'@' | b'A') | (_, Some(b'!'), b'p') | (_, Some(b'\''), _) => true,
            (_, Some(b'$'), last) => last != b'p',
            _ => false,
        }
    }

    /// What the parser left undone when it reported this sequence as not
    /// implemented, if that is anything the screen would show.
    fn unhandled(&self) -> Option<Unhandled> {
        let n = |at: usize| {
            self.params
                .get(at)
                .copied()
                .filter(|value| *value != 0)
                .unwrap_or(1)
        };
        if self.private.is_some() || self.intermediate.is_some() {
            return match (self.private, self.intermediate, self.last) {
                (Some(b'?'), None, b'h') => Some(self.modes())
                    .filter(|modes| !modes.is_empty())
                    .map(Unhandled::ModesSet),
                (Some(b'?'), None, b'l') => Some(self.modes())
                    .filter(|modes| !modes.is_empty())
                    .map(Unhandled::ModesReset),
                _ => self.marked_draws().then_some(Unhandled::Unknown),
            };
        }
        Some(match self.last {
            b'Z' => Unhandled::Undone(Undone::TabBack(n(0))),
            b'I' => Unhandled::Undone(Undone::TabForward(n(0))),
            b'`' => Unhandled::Undone(Undone::Column(n(0))),
            b'a' => Unhandled::Undone(Undone::Right(n(0))),
            b'e' => Unhandled::Undone(Undone::Down(n(0))),
            b'f' => Unhandled::Undone(Undone::Position(n(0), n(1))),
            b'b' => Unhandled::Undone(Undone::Repeat(n(0))),
            b's' => Unhandled::Undone(Undone::SaveCursor),
            b'u' => Unhandled::Undone(Undone::RestoreCursor),
            b'h' => Unhandled::ModesSet(self.modes()),
            b'l' => Unhandled::ModesReset(self.modes()),
            b'g' => Unhandled::TabStops,
            // A colour or style this parser has no name for, a report asked
            // of the terminal, a window operation.
            b'm' | b'n' | b'c' | b't' => return None,
            // The lines scrolled off the top erased: none is on the screen.
            b'J' if self.params == [3] => return None,
            _ => Unhandled::Unknown,
        })
    }

    /// What this sequence did to the screen, whoever carried it out.
    fn passed(&self) -> Passed {
        if self.private.is_some() || self.intermediate.is_some() {
            return match (self.private, self.intermediate, self.last) {
                (Some(b'?'), None, b'W') if self.params == [5] => Passed::TabStopsDefault,
                _ if self.marked_draws() => Passed::Drew,
                _ => Passed::Neutral,
            };
        }
        match self.last {
            b'J' if self.params == [2] => Passed::ErasedAll,
            b'J' if self.params == [3] => Passed::Neutral,
            b'H' | b'f' => Passed::Placed,
            b'm' | b'n' | b'c' | b't' | b'h' | b'l' => Passed::Neutral,
            _ => Passed::Drew,
        }
    }
}

/// A mode set with `CSI Pm h` that this model does not have: insert mode,
/// or a private one of [`LAYOUT_MODES`] the parser does not implement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Mode {
    private: bool,
    number: u16,
}

/// What the parser reported as not implemented, at the byte that ended it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Unhandled {
    /// A move or a repeat `feed` makes itself.
    Undone(Undone),
    /// Modes set that change where what is drawn next lands.
    ModesSet(Vec<Mode>),
    /// Modes put back.
    ModesReset(Vec<Mode>),
    /// A tab stop set or cleared: the tab moves above count in eights.
    TabStops,
    /// Anything else that could have drawn or moved.
    Unknown,
}

/// What one byte of output did to the screen, as far as ending a doubt goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Passed {
    /// Nothing yet, or nothing that draws or moves: the inside of a
    /// sequence, a colour, a query, a mode that changes no cell.
    Neutral,
    /// The whole screen erased (`CSI 2 J`).
    ErasedAll,
    /// The cursor put at a row and column counted from the top left.
    Placed,
    /// Tab stops put back to every eighth column (`CSI ? 5 W`).
    TabStopsDefault,
    /// The terminal reset (`ESC c`).
    Reset,
    /// Text, a control character, a move counted from the cursor, or
    /// anything else that draws or moves.
    Drew,
}

/// The parser's callbacks: what it reports as not implemented is kept for
/// [`ComposerTracker::feed`], which hands it one byte at a time and so
/// knows which byte ended the sequence.
#[derive(Debug, Default)]
struct Unmodelled {
    seen: Option<Unhandled>,
}

impl vt100::Callbacks for Unmodelled {
    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let marker = |byte: &u8| (b'<'..=b'?').contains(byte);
        self.seen = Csi {
            private: i1.filter(marker),
            intermediate: i2.or(i1).filter(|byte| !marker(byte)),
            params: params
                .iter()
                .map(|param| param.first().copied().unwrap_or(0))
                .collect(),
            last: u8::try_from(c).unwrap_or(0),
        }
        .unhandled();
    }

    fn unhandled_escape(&mut self, _: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, b: u8) {
        self.seen = match (i1, b) {
            (None, b'D') => Some(Unhandled::Undone(Undone::Index)),
            (None, b'E') => Some(Unhandled::Undone(Undone::NextLine)),
            (None, b'H') => Some(Unhandled::TabStops),
            // The end of a string; with an intermediate byte, a character
            // set chosen, but for the one that fills the screen (`ESC # 8`).
            (None, b'\\') => None,
            (Some(intermediate), _) if intermediate != b'#' => None,
            _ => Some(Unhandled::Unknown),
        };
    }
}

/// Why the model may not hold the screen the terminal shows, and what ends
/// each reason. While any stands the screen reads as unrecognised.
#[derive(Debug, Default)]
struct Doubt {
    /// Something drew or moved that the model did not follow. Ends when the
    /// whole screen is erased with the cursor put at an absolute position
    /// beside it, in either order and with nothing drawn between: from
    /// there the model and the terminal start level again.
    drawn: bool,
    /// Modes set that the model does not have. Each ends when it is reset.
    modes: std::collections::BTreeSet<Mode>,
    /// Nothing has been drawn since those modes were set, or since the
    /// screen was last erased whole: resetting them then leaves no trace.
    modes_unused: bool,
    /// A tab stop was set or cleared. Ends when the stops are put back.
    tab_stops: bool,
    /// The two halves of a whole repaint's start, each standing until
    /// something draws.
    erased: bool,
    placed: bool,
}

impl Doubt {
    fn any(&self) -> bool {
        self.drawn || self.tab_stops || !self.modes.is_empty()
    }

    /// Take one byte's account: what it did to the screen, and what the
    /// parser reported undone at it. Returns a move for `feed` to make.
    fn step(&mut self, passed: Passed, seen: Option<Unhandled>) -> Option<Undone> {
        // As it stood before this byte: the reset of a mode is not itself
        // something drawn under it.
        let modes_unused = self.modes_unused;
        match passed {
            Passed::Neutral => {}
            Passed::ErasedAll => self.erased = true,
            Passed::Placed => self.placed = true,
            Passed::TabStopsDefault => self.tab_stops = false,
            Passed::Reset => *self = Self::default(),
            Passed::Drew => {
                self.erased = false;
                self.placed = false;
                self.modes_unused = false;
            }
        }
        if self.erased && self.placed {
            self.drawn = false;
            self.modes_unused = true;
        }
        match seen? {
            Unhandled::Undone(undone) => return Some(undone),
            Unhandled::ModesSet(modes) => {
                if self.modes.is_empty() {
                    self.modes_unused = true;
                }
                self.modes.extend(modes);
            }
            Unhandled::ModesReset(modes) => {
                let stood = self.modes.len();
                for mode in &modes {
                    self.modes.remove(mode);
                }
                // What was drawn while a mode stood is where that mode put
                // it, not where the model did.
                if self.modes.len() < stood && !modes_unused {
                    self.drawn = true;
                }
            }
            Unhandled::TabStops => self.tab_stops = true,
            Unhandled::Unknown => self.drawn = true,
        }
        None
    }
}

/// Stateful PTY screen tracker shared by Surface A (`supervisor.rs`) and
/// Surface B (`cli/src/pty_channel.rs`).
pub struct ComposerTracker {
    parser: vt100::Parser<Unmodelled>,
    doubt: Doubt,
    size: (u16, u16),
    escape: EscapeState,
    escape_marked: bool,
    csi_buf: Vec<u8>,
    sync_output_open: bool,
    awaiting_resize_repaint: bool,
    last_output_at: Option<DateTime<Utc>>,
}

impl ComposerTracker {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            parser: vt100::Parser::new_with_callbacks(rows, cols, 0, Unmodelled::default()),
            doubt: Doubt::default(),
            size: (cols, rows),
            escape: EscapeState::Ground,
            escape_marked: false,
            csi_buf: Vec::with_capacity(32),
            sync_output_open: false,
            awaiting_resize_repaint: false,
            last_output_at: None,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub fn last_output_at(&self) -> Option<DateTime<Utc>> {
        self.last_output_at
    }

    /// Feed a chunk of PTY output observed at `now`.
    pub fn feed(&mut self, bytes: &[u8], now: DateTime<Utc>) {
        if bytes.is_empty() {
            return;
        }
        // One byte at a time: what the parser reports undone is then known
        // at the byte that ended it, with the cursor where the sequence
        // found it, and in step with this module's own reading of the bytes.
        for &byte in bytes {
            self.parser.process(&[byte]);
            let seen = self.parser.callbacks_mut().seen.take();
            let passed = self.scan_framing(byte);
            if let Some(undone) = self.doubt.step(passed, seen) {
                self.apply(undone);
            }
        }
        self.awaiting_resize_repaint = false;
        self.last_output_at = Some(now);
    }

    /// Do what the parser left undone, in sequences it does implement.
    fn apply(&mut self, undone: Undone) {
        const TAB: u16 = 8;
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        let last_col = self.size.0 - 1;
        let done = match undone {
            Undone::TabBack(stops) => {
                let to = col.div_ceil(TAB).saturating_sub(stops) * TAB;
                format!("\x1b[{}G", to + 1)
            }
            Undone::TabForward(stops) => {
                let to = (col / TAB)
                    .saturating_add(stops)
                    .saturating_mul(TAB)
                    .min(last_col);
                format!("\x1b[{}G", to + 1)
            }
            Undone::Column(column) => format!("\x1b[{column}G"),
            Undone::Right(columns) => format!("\x1b[{columns}C"),
            Undone::Down(rows) => format!("\x1b[{rows}B"),
            Undone::Position(to_row, to_col) => format!("\x1b[{to_row};{to_col}H"),
            Undone::SaveCursor => "\x1b7".to_owned(),
            Undone::RestoreCursor => "\x1b8".to_owned(),
            Undone::Index => "\n".to_owned(),
            Undone::NextLine => "\r\n".to_owned(),
            Undone::Repeat(times) => {
                // The character the renderer has just drawn is the one left
                // of the cursor, or two to the left when it is a wide one.
                let drawn = (1..=2)
                    .filter_map(|back| col.checked_sub(back))
                    .filter_map(|at| screen.cell(row, at))
                    .find(|cell| !cell.is_wide_continuation())
                    .map(vt100::Cell::contents)
                    .filter(|text| !text.is_empty());
                let Some(drawn) = drawn else {
                    self.doubt.drawn = true;
                    return;
                };
                drawn.repeat(usize::from(times.min(self.size.0)))
            }
        };
        self.parser.process(done.as_bytes());
    }

    /// Whether the CLI has sent something this model could not follow, and
    /// nothing since has made the screen known again: the screen it holds
    /// may not be the one the terminal shows.
    pub fn unmodelled(&self) -> bool {
        self.doubt.any()
    }

    /// Record a `TIOCSWINSZ` / `AttachResize` change: fails closed until at
    /// least one post-resize repaint chunk arrives and settles.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.size != (cols, rows) {
            self.size = (cols, rows);
            self.parser.screen_mut().set_size(rows, cols);
            self.awaiting_resize_repaint = true;
        }
    }

    /// True while a `read()` split left an unfinished ESC/CSI/OSC sequence,
    /// DEC `?2026h` synchronized output is open, or a resize has not repainted.
    pub fn mid_frame(&self) -> bool {
        self.escape != EscapeState::Ground || self.sync_output_open || self.awaiting_resize_repaint
    }

    /// Whether output has arrived and settled for at least [`COMPOSER_SETTLE`]
    /// with no mid-frame sequence open.
    pub fn settled_at(&self, now: DateTime<Utc>) -> bool {
        !self.mid_frame()
            && self
                .last_output_at
                .is_some_and(|last| now >= last && now - last >= COMPOSER_SETTLE)
    }

    /// Evaluate the current screen at `now`, returning `None` if output has
    /// not yet settled or is caught mid-frame.
    pub fn settled_match(&self, now: DateTime<Utc>) -> Option<ScreenMatch> {
        self.settled_at(now).then(|| {
            if self.unmodelled() {
                ScreenMatch::Unrecognised
            } else {
                recognise_screen(self.parser.screen())
            }
        })
    }

    /// Project the settled screen onto [`PtyScreenObservation`] for reporting.
    /// Since when the empty idle composer has stood: the time of the last
    /// byte the CLI drew, while the settled screen is that composer.
    pub fn idle_since(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self.settled_match(now)? {
            ScreenMatch::EmptyIdle { .. } => self.last_output_at,
            _ => None,
        }
    }

    pub fn observation_at(&self, now: DateTime<Utc>) -> Option<PtyScreenObservation> {
        Some(match self.settled_match(now)? {
            ScreenMatch::EmptyIdle { .. } => PtyScreenObservation::EmptyIdle,
            ScreenMatch::DraftPresent | ScreenMatch::OurUnsubmittedWakeLine { .. } => {
                PtyScreenObservation::DraftPresent
            }
            ScreenMatch::Unrecognised => PtyScreenObservation::Unrecognised,
        })
    }

    /// Follow one byte through escape framing, and say what it did to the
    /// screen.
    fn scan_framing(&mut self, b: u8) -> Passed {
        match self.escape {
            EscapeState::Ground => match b {
                0x1b => {
                    self.escape = EscapeState::Esc;
                    self.escape_marked = false;
                    Passed::Neutral
                }
                0x00 | 0x07 => Passed::Neutral,
                _ => Passed::Drew,
            },
            EscapeState::Esc => match b {
                b'[' => {
                    self.csi_buf.clear();
                    self.escape = EscapeState::Csi;
                    Passed::Neutral
                }
                b']' => {
                    self.escape = EscapeState::Osc;
                    Passed::Neutral
                }
                0x20..=0x2f => {
                    // `ESC # 8` fills the screen; the others choose a
                    // character set.
                    self.escape_marked = b != b'#';
                    Passed::Neutral
                }
                0x1b => Passed::Neutral,
                _ => {
                    self.escape = EscapeState::Ground;
                    match b {
                        _ if self.escape_marked => Passed::Neutral,
                        b'c' => Passed::Reset,
                        b'\\' | b'=' | b'>' => Passed::Neutral,
                        _ => Passed::Drew,
                    }
                }
            },
            EscapeState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    if (b == b'h' || b == b'l') && self.csi_buf.starts_with(b"?") {
                        for param in self.csi_buf[1..].split(|&c| c == b';') {
                            if param == b"2026" {
                                self.sync_output_open = b == b'h';
                            }
                        }
                    }
                    // A sequence too long to have been kept whole is not
                    // one to judge by its start.
                    let passed = if self.csi_buf.len() < CSI_KEPT {
                        Csi::from_bytes(&self.csi_buf, b).passed()
                    } else {
                        Passed::Drew
                    };
                    self.csi_buf.clear();
                    self.escape = EscapeState::Ground;
                    passed
                } else {
                    if self.csi_buf.len() < CSI_KEPT {
                        self.csi_buf.push(b);
                    }
                    Passed::Neutral
                }
            }
            EscapeState::Osc => {
                if b == 0x07 {
                    self.escape = EscapeState::Ground;
                } else if b == 0x1b {
                    self.escape = EscapeState::OscEsc;
                }
                Passed::Neutral
            }
            EscapeState::OscEsc => {
                self.escape = if b == b'\\' {
                    EscapeState::Ground
                } else {
                    EscapeState::Osc
                };
                Passed::Neutral
            }
        }
    }
}

/// How many bytes of a control sequence's parameters are kept to judge it.
const CSI_KEPT: usize = 64;

/// Combined decision for whether a controller may inject [`PTY_WAKE_BYTES`] on
/// the current tick (`D1`–`D4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeDecision {
    /// All three gates, typing quiet, no wake in flight, and deliverable mail
    /// hold: write [`PTY_WAKE_BYTES`] now.
    InjectWake,
    /// Person typed within [`typing::QUIET`]: hold until `until`.
    HoldForTyping { until: DateTime<Utc> },
    /// Do not inject (gates closed, no mail, draft present, paused, or wake
    /// already in flight).
    Hold,
}

/// Pure three-gate wake check. Every caller re-runs this immediately before
/// writing to the PTY with zero `.await` gap (`D2`).
#[allow(clippy::too_many_arguments)]
pub fn decide_wake(
    lifecycle: &PtyLifecycle,
    turn_end: PtyTurnEnd,
    tracker: &ComposerTracker,
    last_typed_at: Option<DateTime<Utc>>,
    wake_in_flight: bool,
    paused: bool,
    has_deliverable_mail: bool,
    now: DateTime<Utc>,
) -> WakeDecision {
    if let Hold::Until(until) = typing::decide(last_typed_at, now) {
        return WakeDecision::HoldForTyping { until };
    }
    if paused || wake_in_flight || !has_deliverable_mail {
        return WakeDecision::Hold;
    }
    if !lifecycle.allows_wake() || !turn_end.allows_wake() {
        return WakeDecision::Hold;
    }
    match tracker.settled_match(now) {
        Some(ScreenMatch::EmptyIdle { .. }) => WakeDecision::InjectWake,
        _ => WakeDecision::Hold,
    }
}

/// Whether `tracker` at `now` shows our own unsubmitted [`PTY_WAKE_LINE`] with
/// zero user keystrokes since `injected_at`, making a single `Ctrl-U` safe (`D1`, `F3`).
pub fn should_clear_timed_out_wake(
    tracker: &ComposerTracker,
    injected_at: DateTime<Utc>,
    last_typed_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    if last_typed_at.is_some_and(|typed| typed > injected_at) {
        return false;
    }
    matches!(
        tracker.settled_match(now),
        Some(ScreenMatch::OurUnsubmittedWakeLine { .. })
    )
}

#[cfg(test)]
mod heartbeat_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wait::ActivityObservation;
    use crate::{AgentSpec, AgentStatus};

    fn t0() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    /// A cursor move the parser leaves undone is still made, so the model
    /// holds the screen the terminal shows: the CLI's renderer tabs back to a
    /// column when that is the shorter way there.
    #[test]
    fn a_draft_drawn_with_a_tab_back_is_seen_and_seen_cleared() {
        let (mut tracker, now) = feed_settled(
            100,
            28,
            include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin"),
        );
        assert!(matches!(
            tracker.settled_match(now),
            Some(ScreenMatch::EmptyIdle { .. })
        ));
        // As the CLI drew a draft on a busy machine: the footer redrawn part
        // way through the text, and the cursor brought back to the text by
        // tab stops (columns fitted to this fixture's footer).
        let typed = now + Duration::seconds(1);
        tracker.feed(
            b"\x1b[?25ldr\x1b[K\x1b[?25h\x1b[?25laft in compo\n\n\x1b[54C\x1b[1K \
              \x1b[38;2;249;171;0ma\x1b[m\x1b[2A\x1b[7Z\x1b[?25h\x1b[?25lser\x1b[?25h",
            typed,
        );
        let (row, col) = tracker.screen().cursor_position();
        assert_eq!(col, 19, "the cursor stands after the draft");
        assert_eq!(
            tracker.screen().contents_between(row, 0, row, 19),
            "> draft in composer"
        );
        assert_eq!(
            tracker.settled_match(typed + COMPOSER_SETTLE),
            Some(ScreenMatch::DraftPresent)
        );
        // The person clears it, as the CLI drew that.
        let cleared = typed + Duration::seconds(5);
        tracker.feed(
            b"\x1b[?25l\x1b[17D\x1b[K\x1b[?25h\x1b[?25l\r\n\n\
              \x1b[38;2;154;160;166m? for shortcuts\x1b[m\x1b[2A\x1b[13D\x1b[?25h",
            cleared,
        );
        assert!(!tracker.unmodelled());
        assert!(
            matches!(
                tracker.settled_match(cleared + COMPOSER_SETTLE),
                Some(ScreenMatch::EmptyIdle { .. })
            ),
            "a cleared draft must not go on being read as a draft: {:?}",
            tracker.settled_match(cleared + COMPOSER_SETTLE)
        );
    }

    #[test]
    fn moves_and_repeats_the_parser_leaves_undone_are_made() {
        let at = |tracker: &ComposerTracker| tracker.screen().cursor_position();
        let fed = |bytes: &[u8]| {
            let mut tracker = ComposerTracker::new(40, 6);
            tracker.feed(bytes, t0());
            tracker
        };
        // Tab stops, forward and back, held at the screen's edges.
        assert_eq!(at(&fed(b"ab\x1b[2I")), (0, 16));
        assert_eq!(at(&fed(b"ab\x1b[9I")), (0, 39));
        assert_eq!(at(&fed(b"\x1b[17G\x1b[Z")), (0, 8));
        assert_eq!(at(&fed(b"\x1b[10G\x1b[Z")), (0, 8));
        assert_eq!(at(&fed(b"\x1b[30G\x1b[2Z")), (0, 16));
        assert_eq!(at(&fed(b"\x1b[10G\x1b[5Z")), (0, 0));
        // A column, and moves counted from where the cursor is.
        assert_eq!(at(&fed(b"\x1b[10`")), (0, 9));
        assert_eq!(at(&fed(b"\x1b[10`\x1b[3a")), (0, 12));
        assert_eq!(at(&fed(b"\x1b[2e")), (2, 0));
        assert_eq!(at(&fed(b"\x1b[2;5f")), (1, 4));
        assert_eq!(at(&fed(b"\x1b[3;4H\x1b[s\x1b[H\x1b[u")), (2, 3));
        assert_eq!(at(&fed(b"\x1b[1;5H\x1bD")), (1, 4));
        assert_eq!(at(&fed(b"\x1b[1;5H\x1bE")), (1, 0));
        // The character just drawn, again.
        assert_eq!(
            fed(b"x\x1b[4b").screen().contents_between(0, 0, 0, 40),
            "xxxxx"
        );
        assert_eq!(
            fed("\u{2500}\x1b[9b".as_bytes())
                .screen()
                .contents_between(0, 0, 0, 40),
            "\u{2500}".repeat(10)
        );
        assert_eq!(
            fed("\u{4e16}\x1b[2b".as_bytes())
                .screen()
                .contents_between(0, 0, 0, 40),
            "\u{4e16}".repeat(3)
        );
        // A sequence that arrives in pieces is one sequence.
        let mut pieces = ComposerTracker::new(40, 6);
        for piece in [b"\x1b[30G\x1b".as_slice(), b"[", b"2", b"Z"] {
            pieces.feed(piece, t0());
        }
        assert_eq!(at(&pieces), (0, 16));
        // Text that holds the same letters is text.
        let text = fed(b"Zebra sub fade IDE `use`");
        assert_eq!(
            text.screen().contents_between(0, 0, 0, 40),
            "Zebra sub fade IDE `use`"
        );
        assert!(!text.unmodelled());
    }

    /// What asks, or sets a mode or a colour, draws nothing and is passed
    /// over; what could draw or move and is not modelled ends the model's
    /// word on the screen.
    #[test]
    fn an_unmodelled_sequence_that_could_draw_makes_the_screen_unrecognised() {
        let idle = include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin");
        let (mut tracker, now) = feed_settled(100, 28, idle);
        let later = now + Duration::seconds(1);
        tracker.feed(
            b"\x1b[3J\x1b[6n\x1b[c\x1b[22;2t\x1b[>4;2m\x1b[4:3m\x1b[4l\x1b(B\x1b[ q\x1b[?1004h\x1b]0;t\x1b\\",
            later,
        );
        assert!(!tracker.unmodelled());
        assert!(matches!(
            tracker.settled_match(later + COMPOSER_SETTLE),
            Some(ScreenMatch::EmptyIdle { .. })
        ));
        // Insert mode would shift what is drawn next; this model does not.
        let doubted = later + Duration::seconds(1);
        tracker.feed(b"\x1b[4h", doubted);
        assert!(tracker.unmodelled());
        assert_eq!(
            tracker.settled_match(doubted + COMPOSER_SETTLE),
            Some(ScreenMatch::Unrecognised)
        );
        // A repeat with nothing drawn before it has nothing to repeat.
        let mut empty = ComposerTracker::new(40, 6);
        empty.feed(b"\x1b[3b", t0());
        assert!(empty.unmodelled());
        // Nothing in the screens taken from the CLI is left unmodelled.
        for (cols, rows, bytes) in [
            (100, 28, idle.as_slice()),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/active_turn_100x28.bin").as_slice(),
            ),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/permission_100x28.bin").as_slice(),
            ),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/untrusted_100x28.bin").as_slice(),
            ),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/modal_model_100x28.bin").as_slice(),
            ),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/draft_100x28.bin").as_slice(),
            ),
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/wake_ctrl_u_100x28.bin").as_slice(),
            ),
            (
                50,
                22,
                include_bytes!("../tests/fixtures/agy_1_5_21/idle_50x22.bin").as_slice(),
            ),
        ] {
            assert!(!feed_settled(cols, rows, bytes).0.unmodelled());
        }
    }

    /// A doubt ends when the screen is known again, and not before: the
    /// channel must not stay shut for a session's life over one sequence.
    #[test]
    fn a_doubt_ends_when_the_screen_is_known_again() {
        let idle = include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin");
        // The CLI's own whole repaint: the cursor put home, the screen
        // erased, and everything drawn from there.
        let home_then_erase = b"\x1b[H\x1b[2J";
        let from = idle
            .windows(home_then_erase.len())
            .position(|bytes| bytes == home_then_erase)
            .expect("the fixture starts with a whole repaint");
        let repaint = &idle[from..];
        let erase_then_home = [b"\x1b[2J\x1b[H", &repaint[home_then_erase.len()..]].concat();
        let read = |tracker: &ComposerTracker, at| tracker.settled_match(at + COMPOSER_SETTLE);
        let idle_again = |tracker: &ComposerTracker, at| {
            matches!(read(tracker, at), Some(ScreenMatch::EmptyIdle { .. }))
        };

        // A move the model cannot follow (`ESC 6`), then a whole repaint, in
        // either order of its two halves.
        for repaint in [repaint, erase_then_home.as_slice()] {
            let (mut tracker, now) = feed_settled(100, 28, idle);
            let at = now + Duration::seconds(1);
            tracker.feed(b"\x1b6", at);
            assert_eq!(read(&tracker, at), Some(ScreenMatch::Unrecognised));
            // A resize alone, an erase with the cursor left where it was,
            // and a placement with text before the erase make nothing known.
            tracker.feed(b"\x1b[2J> ", at);
            tracker.feed(b"\x1b[H> \x1b[2J", at);
            assert!(tracker.unmodelled());
            tracker.feed(repaint, at);
            assert!(!tracker.unmodelled());
            assert!(idle_again(&tracker, at), "{:?}", read(&tracker, at));
        }

        // A reset of the terminal ends every doubt.
        let (mut tracker, now) = feed_settled(100, 28, idle);
        tracker.feed(b"\x1b6\x1b[4h\x1bH", now);
        assert!(tracker.unmodelled());
        tracker.feed(b"\x1bc", now);
        assert!(!tracker.unmodelled());
        tracker.feed(idle, now);
        assert!(idle_again(&tracker, now));

        // A mode set stands through a whole repaint: what the repaint drew
        // went where the mode put it.
        let (mut tracker, now) = feed_settled(100, 28, idle);
        tracker.feed(b"\x1b[4h", now);
        tracker.feed(repaint, now);
        assert_eq!(read(&tracker, now), Some(ScreenMatch::Unrecognised));
        // Reset, it leaves what was drawn under it in doubt...
        tracker.feed(b"\x1b[4l", now);
        assert_eq!(read(&tracker, now), Some(ScreenMatch::Unrecognised));
        // ...until that is repainted too.
        tracker.feed(repaint, now);
        assert!(idle_again(&tracker, now), "{:?}", read(&tracker, now));

        // Set and reset with nothing drawn between, it leaves no trace; so
        // does one set, the screen erased whole, and reset.
        let (mut tracker, now) = feed_settled(100, 28, idle);
        tracker.feed(b"\x1b[4h\x1b[?2004h\x1b[m\x1b[4l", now);
        assert!(idle_again(&tracker, now));
        tracker.feed(b"\x1b[4hx\x1b[H\x1b[2J\x1b[4l", now);
        assert!(!tracker.unmodelled());
        // A private mode that changes the layout and that the parser does
        // not have is such a mode; one that changes no cell is not.
        tracker.feed(b"\x1b[?69h", now);
        assert!(tracker.unmodelled());
        tracker.feed(b"\x1b[?69l", now);
        assert!(!tracker.unmodelled());
        tracker.feed(b"\x1b[?2031h\x1b[?1016h", now);
        assert!(!tracker.unmodelled());

        // A changed tab stop is not undone by a repaint, only by the stops
        // being put back.
        tracker.feed(b"\x1bH", now);
        tracker.feed(repaint, now);
        assert!(tracker.unmodelled());
        tracker.feed(b"\x1b[?5W", now);
        assert!(!tracker.unmodelled());

        // What draws by an intermediate byte is a draw (a filled rectangle),
        // and what asks by one is not.
        tracker.feed(b"\x1b[?1$p\x1b[>c\x1b[ q", now);
        assert!(!tracker.unmodelled());
        tracker.feed(b"\x1b[88;1;1;2;2$x", now);
        assert!(tracker.unmodelled());
    }

    fn feed_settled(cols: u16, rows: u16, bytes: &[u8]) -> (ComposerTracker, DateTime<Utc>) {
        let start = t0();
        let mut tracker = ComposerTracker::new(cols, rows);
        tracker.feed(bytes, start);
        let settled = start + COMPOSER_SETTLE;
        (tracker, settled)
    }

    #[test]
    fn real_agy_1_5_21_idle_fixtures_match_across_all_sizes_and_sigwinch() {
        for (cols, rows, bytes) in [
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin").as_slice(),
            ),
            (
                80,
                24,
                include_bytes!("../tests/fixtures/agy_1_5_21/idle_80x24.bin").as_slice(),
            ),
            (
                50,
                22,
                include_bytes!("../tests/fixtures/agy_1_5_21/idle_50x22.bin").as_slice(),
            ),
            (
                36,
                18,
                include_bytes!("../tests/fixtures/agy_1_5_21/idle_36x18.bin").as_slice(),
            ),
        ] {
            let (tracker, now) = feed_settled(cols, rows, bytes);
            assert!(
                matches!(
                    tracker.settled_match(now),
                    Some(ScreenMatch::EmptyIdle { .. })
                ),
                "expected EmptyIdle at {cols}x{rows}, got {:?}",
                tracker.settled_match(now)
            );
        }

        // Replay live SIGWINCH shrink (50x22 -> 36x18) and grow (36x18 -> 90x26).
        let start = t0();
        let mut tracker = ComposerTracker::new(50, 22);
        tracker.feed(
            include_bytes!("../tests/fixtures/agy_1_5_21/idle_50x22.bin"),
            start,
        );
        tracker.resize(36, 18);
        assert!(
            tracker
                .settled_match(start + Duration::seconds(1))
                .is_none(),
            "resize must fail closed until post-resize repaint arrives"
        );
        let r1 = start + Duration::seconds(1);
        tracker.feed(
            include_bytes!("../tests/fixtures/agy_1_5_21/sigwinch_50x22_to_36x18_delta.bin"),
            r1,
        );
        assert!(matches!(
            tracker.settled_match(r1 + COMPOSER_SETTLE),
            Some(ScreenMatch::EmptyIdle { .. })
        ));

        tracker.resize(90, 26);
        assert!(tracker.settled_match(r1 + Duration::seconds(1)).is_none());
        let r2 = r1 + Duration::seconds(1);
        tracker.feed(
            include_bytes!("../tests/fixtures/agy_1_5_21/sigwinch_36x18_to_90x26_delta.bin"),
            r2,
        );
        assert!(matches!(
            tracker.settled_match(r2 + COMPOSER_SETTLE),
            Some(ScreenMatch::EmptyIdle { .. })
        ));
    }

    #[test]
    fn real_agy_1_5_21_non_idle_screens_are_rejected_by_gate_c_alone() {
        // Active turns (100x28 and 50x22): type-ahead `> ` is visible, footer is `esc to cancel`.
        for (cols, rows, bytes) in [
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/active_turn_100x28.bin").as_slice(),
            ),
            (
                50,
                22,
                include_bytes!("../tests/fixtures/agy_1_5_21/active_turn_50x22.bin").as_slice(),
            ),
            // Inline tool permission prompts (100x28 and 50x22).
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/permission_100x28.bin").as_slice(),
            ),
            (
                50,
                22,
                include_bytes!("../tests/fixtures/agy_1_5_21/permission_50x22.bin").as_slice(),
            ),
            // Workspace trust dialog (alternate screen).
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/untrusted_100x28.bin").as_slice(),
            ),
            // Interactive `/model` picker modal.
            (
                100,
                28,
                include_bytes!("../tests/fixtures/agy_1_5_21/modal_model_100x28.bin").as_slice(),
            ),
        ] {
            let (tracker, now) = feed_settled(cols, rows, bytes);
            assert_eq!(
                tracker.settled_match(now),
                Some(ScreenMatch::Unrecognised),
                "Gate (c) must reject non-idle screen at {cols}x{rows}"
            );
        }

        // Unsent user draft is recognised as DraftPresent (never EmptyIdle),
        // even if the person moves the cursor back to column 2 (`Home` / `\x1b[3G`).
        let (mut draft_tracker, now) = feed_settled(
            100,
            28,
            include_bytes!("../tests/fixtures/agy_1_5_21/draft_100x28.bin"),
        );
        assert_eq!(
            draft_tracker.settled_match(now),
            Some(ScreenMatch::DraftPresent)
        );
        let moved = now + Duration::seconds(1);
        draft_tracker.feed(b"\x1b[3G", moved);
        assert_eq!(
            draft_tracker.screen().cursor_position().1,
            2,
            "cursor moved back to col 2"
        );
        assert_eq!(
            draft_tracker.settled_match(moved + COMPOSER_SETTLE),
            Some(ScreenMatch::DraftPresent),
            "default-foreground draft text at col >= 2 must still read DraftPresent"
        );
    }

    #[test]
    fn real_agy_1_5_21_ctrl_u_clears_unsubmitted_wake_line_to_empty_idle() {
        let start = t0();
        let (typed_tracker, settled) = feed_settled(
            100,
            28,
            include_bytes!("../tests/fixtures/agy_1_5_21/wake_typed_100x28.bin"),
        );
        assert!(matches!(
            typed_tracker.settled_match(settled),
            Some(ScreenMatch::OurUnsubmittedWakeLine { .. })
        ));
        assert!(should_clear_timed_out_wake(
            &typed_tracker,
            start,
            None,
            settled
        ));
        assert!(
            !should_clear_timed_out_wake(
                &typed_tracker,
                start,
                Some(start + Duration::seconds(1)),
                settled
            ),
            "never send ^U if the person typed after injection"
        );

        let (cleared_tracker, settled_clear) = feed_settled(
            100,
            28,
            include_bytes!("../tests/fixtures/agy_1_5_21/wake_ctrl_u_100x28.bin"),
        );
        assert!(matches!(
            cleared_tracker.settled_match(settled_clear),
            Some(ScreenMatch::EmptyIdle { .. })
        ));
    }

    #[test]
    fn split_frames_and_unsettled_output_fail_closed() {
        let raw = include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin");
        let start = t0();
        let mut tracker = ComposerTracker::new(100, 28);
        tracker.feed(raw, start);
        // Before 150ms settle: blocked.
        assert!(
            tracker
                .settled_match(start + Duration::milliseconds(149))
                .is_none()
        );

        // Every byte prefix where cursor is hidden (`?25l`) or mid-escape fails closed.
        for cut in (1..raw.len()).step_by(17) {
            let mut partial = ComposerTracker::new(100, 28);
            partial.feed(&raw[..cut], start);
            let m = partial.settled_match(start + COMPOSER_SETTLE);
            if partial.mid_frame() || partial.screen().hide_cursor() {
                assert!(
                    !matches!(m, Some(ScreenMatch::EmptyIdle { .. })),
                    "mid-repaint split at byte {cut} must never match EmptyIdle"
                );
            }
        }

        // Open `?2026h` synchronized update blocks until `?2026l`.
        let t2 = start + Duration::seconds(2);
        tracker.feed(b"\x1b[?2026h", t2);
        assert!(tracker.settled_match(t2 + Duration::seconds(1)).is_none());
        let t3 = t2 + Duration::seconds(1);
        tracker.feed(b"\x1b[?2026l", t3);
        assert!(matches!(
            tracker.settled_match(t3 + COMPOSER_SETTLE),
            Some(ScreenMatch::EmptyIdle { .. })
        ));
    }

    /// The CLI ends a turn the person cancels with Esc without running any
    /// hook, so the hooks' last word stays "in a turn". The idle composer,
    /// drawn after that word and standing since, is what says the turn is
    /// over; one that stood before the turn began says nothing.
    #[test]
    fn an_unrecognised_screen_is_reported_once_a_second_and_still_pauses_on_time() {
        let t0 = t0();
        // An owner's tick is a tenth of a second: it owes a report at the
        // first tick and then once a second, not at every tick.
        let mut last = None;
        let mut said = Vec::new();
        for tick in 0..=40 {
            let now = t0 + Duration::milliseconds(tick * 100);
            if unrecognised_report_due(last, now) {
                last = Some(now);
                said.push(now);
            }
        }
        assert_eq!(said.len(), 5, "{said:?}");
        // The fourth of them is the first to come three seconds after the
        // first, which is the one the record pauses on.
        assert!(said[2] - said[0] < UNRECOGNISED_PAUSE_AFTER);
        assert!(said[3] - said[0] >= UNRECOGNISED_PAUSE_AFTER);
    }

    #[test]
    fn a_turn_that_ended_with_work_still_running_is_not_taken_for_a_cancel() {
        let birth = t0();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "agy-1".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);
        // The turn's own end, `fully_idle: false`: said with `working`.
        let stopped = birth + Duration::seconds(60);
        let observation = |turn_end| {
            ActivityObservation {
                activity: ReportedActivity::Working,
                observed_at: stopped,
                reason: None,
                detail: None,
                source: None,
                evidence: None,
                tool: None,
                turn_end,
            }
            .settled(None)
        };
        // The composer is drawn empty right after it and stands a minute.
        let drawn = stopped + Duration::seconds(1);
        let mut pty = PtyChannelRecord::new(birth, PtyChannelSurface::TerminalWrapper, birth);
        pty.apply_report(
            PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::EmptyIdle,
                typing_until: None,
                idle_since: Some(drawn),
            },
            drawn + Duration::milliseconds(200),
            false,
            None,
        );
        agent.pty_channel = Some(pty);
        let later = drawn + Duration::seconds(60);

        agent.reported_activity = Some(observation(Some(TurnEndKind::BackgroundWork)));
        assert_eq!(
            agent.reported_activity.as_ref().unwrap().turn_end,
            Some(TurnEndKind::BackgroundWork),
            "a working observation keeps this one turn end"
        );
        assert_eq!(
            derive_hook_gates(&agent, false, later),
            (PtyLifecycle::InTurn, PtyTurnEnd::Blocked),
            "busy with its own work: no wake, however long the composer stands"
        );

        // The same screen after a turn that only started is a cancel.
        agent.reported_activity = Some(observation(None));
        assert_eq!(
            derive_hook_gates(&agent, false, later),
            (PtyLifecycle::Idle, PtyTurnEnd::Allow)
        );
        // No other turn end rides on a working observation.
        assert_eq!(observation(Some(TurnEndKind::Completed)).turn_end, None);
    }

    #[test]
    fn a_turn_cancelled_with_no_hook_is_known_by_the_idle_composer_standing_after_it() {
        let birth = t0();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "agy-1".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);
        let turn_began = birth + Duration::seconds(60);
        let in_turn = |activity| ActivityObservation {
            activity,
            observed_at: turn_began,
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: None,
        };
        agent.reported_activity = Some(in_turn(ReportedActivity::Working));
        let state = |screen, idle_since| PtyChannelReport::State {
            surface: PtyChannelSurface::TerminalWrapper,
            screen,
            typing_until: None,
            idle_since,
        };
        let mut pty = PtyChannelRecord::new(birth, PtyChannelSurface::TerminalWrapper, birth);

        // The composer as it stood before the turn: no word about the turn.
        pty.apply_report(
            state(
                PtyScreenObservation::EmptyIdle,
                Some(turn_began - Duration::seconds(5)),
            ),
            turn_began + Duration::seconds(1),
            false,
            None,
        );
        agent.pty_channel = Some(pty.clone());
        assert_eq!(
            derive_hook_gates(&agent, false, turn_began + Duration::seconds(30)),
            (PtyLifecycle::InTurn, PtyTurnEnd::Blocked)
        );

        // The running turn's screen: any other screen forgets the standing.
        pty.apply_report(
            state(
                PtyScreenObservation::Unrecognised,
                Some(turn_began + Duration::seconds(2)),
            ),
            turn_began + Duration::seconds(2),
            false,
            None,
        );
        assert_eq!(pty.idle_since, None);

        // Esc: the composer is drawn empty four seconds into the turn, and stands.
        let drawn = turn_began + Duration::seconds(4);
        pty.apply_report(
            state(PtyScreenObservation::EmptyIdle, Some(drawn)),
            drawn + Duration::milliseconds(200),
            false,
            None,
        );
        agent.pty_channel = Some(pty.clone());
        assert_eq!(
            derive_hook_gates(&agent, false, drawn + Duration::seconds(1)),
            (
                PtyLifecycle::Idle,
                PtyTurnEnd::CancelQuiet {
                    until: drawn + CANCEL_QUIET
                }
            ),
            "a cancel's quiet runs from when the composer was drawn"
        );
        assert_eq!(
            derive_hook_gates(&agent, false, drawn + CANCEL_QUIET),
            (PtyLifecycle::Idle, PtyTurnEnd::Allow)
        );
        assert_eq!(
            derive_hook_gates(&agent, true, drawn + CANCEL_QUIET),
            (PtyLifecycle::Idle, PtyTurnEnd::Blocked),
            "a provider block still closes the gate"
        );

        // The same for a tool the person was asked about and dismissed.
        agent.reported_activity = Some(in_turn(ReportedActivity::Waiting));
        assert_eq!(
            derive_hook_gates(&agent, false, drawn + CANCEL_QUIET),
            (PtyLifecycle::Idle, PtyTurnEnd::Allow)
        );

        // A later hook is a later word: the turn runs again.
        let mut later = in_turn(ReportedActivity::Working);
        later.observed_at = drawn + Duration::seconds(20);
        agent.reported_activity = Some(later);
        assert_eq!(
            derive_hook_gates(&agent, false, drawn + Duration::seconds(40)),
            (PtyLifecycle::InTurn, PtyTurnEnd::Blocked)
        );

        // Another process's channel record says nothing about this one.
        agent.reported_activity = Some(in_turn(ReportedActivity::Working));
        let mut other = pty.clone();
        other.process_started_at = birth - Duration::seconds(1);
        agent.pty_channel = Some(other);
        assert_eq!(
            derive_hook_gates(&agent, false, drawn + CANCEL_QUIET),
            (PtyLifecycle::InTurn, PtyTurnEnd::Blocked)
        );
    }

    /// The tracker says since when the empty idle composer has stood: the
    /// last byte drawn, and nothing on any other screen or before it settles.
    #[test]
    fn the_tracker_says_since_when_the_idle_composer_has_stood() {
        let (tracker, settled) = feed_settled(
            100,
            28,
            include_bytes!("../tests/fixtures/agy_1_5_21/idle_100x28.bin"),
        );
        assert_eq!(
            tracker.idle_since(settled - Duration::milliseconds(1)),
            None
        );
        assert_eq!(tracker.idle_since(settled), Some(t0()));
        assert_eq!(
            tracker.idle_since(settled + Duration::seconds(30)),
            Some(t0())
        );
        for other in [
            include_bytes!("../tests/fixtures/agy_1_5_21/draft_100x28.bin").as_slice(),
            include_bytes!("../tests/fixtures/agy_1_5_21/active_turn_100x28.bin").as_slice(),
            include_bytes!("../tests/fixtures/agy_1_5_21/permission_100x28.bin").as_slice(),
        ] {
            let (tracker, settled) = feed_settled(100, 28, other);
            assert_eq!(tracker.idle_since(settled), None);
        }
    }

    #[test]
    fn hook_gates_derive_every_lifecycle_and_turn_end_transition() {
        let birth = t0();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "agy-1".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);

        // 1. Pre-SessionStart -> Starting / Blocked.
        assert_eq!(
            derive_hook_gates(&agent, false, birth),
            (PtyLifecycle::Starting, PtyTurnEnd::Blocked)
        );

        // 2. SessionStart -> Idle / Allow.
        agent.reported_activity = Some(ActivityObservation {
            activity: ReportedActivity::Idle,
            observed_at: birth + Duration::seconds(1),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: Some(TurnEndKind::SessionReady),
        });
        assert_eq!(
            derive_hook_gates(&agent, false, birth + Duration::seconds(2)),
            (PtyLifecycle::Idle, PtyTurnEnd::Allow)
        );
        assert_eq!(
            derive_hook_gates(&agent, true, birth + Duration::seconds(2)),
            (PtyLifecycle::Idle, PtyTurnEnd::Blocked),
            "provider block closes Gate (b)"
        );

        // 3. PreToolUse -> InToolCall / Blocked.
        agent.reported_activity = Some(ActivityObservation {
            activity: ReportedActivity::Working,
            observed_at: birth + Duration::seconds(3),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: Some("run_command".into()),
            turn_end: None,
        });
        assert_eq!(
            derive_hook_gates(&agent, false, birth + Duration::seconds(3)),
            (
                PtyLifecycle::InToolCall {
                    tool: "run_command".into()
                },
                PtyTurnEnd::Blocked
            )
        );

        // 4. Denied tool (no PostToolUse) followed by PreInvocation -> InTurn (clears InToolCall!).
        agent.reported_activity = Some(ActivityObservation {
            activity: ReportedActivity::Working,
            observed_at: birth + Duration::seconds(4),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: None,
        });
        assert_eq!(
            derive_hook_gates(&agent, false, birth + Duration::seconds(4)),
            (PtyLifecycle::InTurn, PtyTurnEnd::Blocked)
        );

        // 5. Stop(USER_CANCELED) -> CancelQuiet for 10s, then Allow.
        let cancel_at = birth + Duration::seconds(10);
        agent.reported_activity = Some(ActivityObservation {
            activity: ReportedActivity::Idle,
            observed_at: cancel_at,
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: Some(TurnEndKind::UserCanceled),
        });
        assert_eq!(
            derive_hook_gates(&agent, false, cancel_at + Duration::seconds(9)),
            (
                PtyLifecycle::Idle,
                PtyTurnEnd::CancelQuiet {
                    until: cancel_at + CANCEL_QUIET
                }
            )
        );
        assert_eq!(
            derive_hook_gates(&agent, false, cancel_at + CANCEL_QUIET),
            (PtyLifecycle::Idle, PtyTurnEnd::Allow)
        );

        // 6. Stop(ERROR) -> Blocked.
        agent.reported_activity = Some(ActivityObservation {
            activity: ReportedActivity::Idle,
            observed_at: cancel_at + Duration::seconds(20),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: Some(TurnEndKind::StoppedOrError),
        });
        assert_eq!(
            derive_hook_gates(&agent, false, cancel_at + Duration::seconds(30)),
            (PtyLifecycle::Idle, PtyTurnEnd::Blocked)
        );
    }

    #[test]
    fn channel_record_funnel_covers_unrecognised_pause_timeout_late_wake_and_recovery() {
        let birth = t0();
        let mut rec = PtyChannelRecord::new(birth, PtyChannelSurface::TerminalWrapper, birth);
        assert!(!rec.suppresses_standby(Some(birth), birth));

        // Unrecognised idle screen pauses after 3s without ever claiming has_matched_idle.
        rec.apply_report(
            PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::Unrecognised,
                typing_until: None,
                idle_since: None,
            },
            birth + Duration::seconds(1),
            true,
            None,
        );
        assert!(rec.paused.is_none());
        rec.apply_report(
            PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::Unrecognised,
                typing_until: None,
                idle_since: None,
            },
            birth + Duration::seconds(4),
            true,
            None,
        );
        assert_eq!(
            rec.paused.as_ref().map(|p| p.kind),
            Some(PtyPauseKind::ComposerUnrecognised)
        );
        assert!(!rec.suppresses_standby(Some(birth), birth + Duration::seconds(4)));

        // Matching EmptyIdle clears ComposerUnrecognised immediately.
        rec.apply_report(
            PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::EmptyIdle,
                typing_until: None,
                idle_since: None,
            },
            birth + Duration::seconds(5),
            true,
            None,
        );
        assert!(rec.paused.is_none());
        assert!(rec.has_matched_idle);
        assert!(rec.suppresses_standby(Some(birth), birth + Duration::seconds(5)));

        // Wake injected -> times out after 15s (cleared_to_idle: true) -> WakeNotTaken + late_wake.
        let m1 = MessageId::from("msg-1".to_owned());
        rec.apply_report(
            PtyChannelReport::WakeInjected {
                surface: PtyChannelSurface::TerminalWrapper,
                messages: vec![m1.clone()],
            },
            birth + Duration::seconds(10),
            true,
            None,
        );
        assert!(rec.accepts_wake_turn(Some(birth), birth + Duration::seconds(12)));
        rec.apply_report(
            PtyChannelReport::WakeTimedOut {
                surface: PtyChannelSurface::TerminalWrapper,
                cleared_to_idle: true,
            },
            birth + Duration::seconds(25),
            true,
            None,
        );
        assert_eq!(
            rec.paused.as_ref().map(|p| p.kind),
            Some(PtyPauseKind::WakeNotTaken)
        );
        assert!(!rec.suppresses_standby(Some(birth), birth + Duration::seconds(25)));
        // Late wake submission at +30s is still accepted as channel's turn and notifies sender!
        assert!(rec.accepts_wake_turn(Some(birth), birth + Duration::seconds(30)));
        assert_eq!(
            rec.note_acknowledged(std::slice::from_ref(&m1), birth + Duration::seconds(30)),
            WakeAckOutcome::CompletedLate { messages: vec![m1] }
        );
        assert!(rec.paused.is_none());
        assert!(rec.received_for(Some(birth), birth + Duration::seconds(30)));
    }

    #[test]
    fn live_trial_edge_cases_no_color_placeholder_bootstrap_standby_and_idle_turn_end_carry() {
        use crate::{InputBinding, ProcessIdentity, ProviderGeneration};

        // 1. NO_COLOR / TERM=dumb mode placeholder at col 2 with `? for shortcuts` matches EmptyIdle.
        let rule = "─".repeat(80);
        let frame = format!(
            "\x1b[H\x1b[2J\n{rule}\r\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n{rule}\r\n? for shortcuts\r\x1b[2A\x1b[2C\x1b[?25h"
        );
        let (tracker, settled) = feed_settled(80, 24, frame.as_bytes());
        assert!(matches!(
            tracker.settled_match(settled),
            Some(ScreenMatch::EmptyIdle { .. })
        ));

        // 2. First-turn `-i` bootstrap: bound controller suppresses Stop-hook standby
        //    before the first idle screen renders, and yields back to standby once paused.
        let birth = t0();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "agy-bootstrap".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);
        assert!(
            !record_suppresses_standby(&agent, birth),
            "plain agy without PTY controller must not suppress standby"
        );
        agent.input_binding = Some(InputBinding {
            provider: ProviderGeneration {
                process: ProcessIdentity {
                    pid: 100,
                    started_at: birth,
                },
                session: "conv-1".into(),
                profile: "/tmp/profile".into(),
            },
            controller: ProcessIdentity {
                pid: 99,
                started_at: birth,
            },
            controller_since: birth,
            token_sha256: "0".repeat(64),
            bound_at: birth,
            controller_generations: 1,
            uncertain: Default::default(),
            launch: None,
            restart: Default::default(),
        });
        assert!(
            record_suppresses_standby(&agent, birth),
            "bound wrapper must suppress first-turn Stop standby so agy can render idle composer"
        );
        let mut paused_pty =
            PtyChannelRecord::new(birth, PtyChannelSurface::TerminalWrapper, birth);
        paused_pty.paused = Some(PtyChannelPause {
            kind: PtyPauseKind::ComposerUnrecognised,
            at: birth + Duration::seconds(3),
        });
        agent.pty_channel = Some(paused_pty);
        assert!(
            !record_suppresses_standby(&agent, birth + Duration::seconds(3)),
            "paused PTY channel must fall back to Stop-hook standby"
        );

        // 3. Repeated untyped Idle report within the same idle span preserves turn_end.
        let first_idle = ActivityObservation {
            activity: ReportedActivity::Idle,
            observed_at: birth + Duration::seconds(5),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: Some(TurnEndKind::Completed),
        }
        .settled(None);
        let repeat_idle = ActivityObservation {
            activity: ReportedActivity::Idle,
            observed_at: birth + Duration::seconds(6),
            reason: None,
            detail: None,
            source: None,
            evidence: None,
            tool: None,
            turn_end: None,
        }
        .settled(Some(&first_idle));
        assert_eq!(repeat_idle.turn_end, Some(TurnEndKind::Completed));
    }
}
