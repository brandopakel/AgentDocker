//! Agents: the specs that describe them and the records that track them.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ProjectRef;

/// Unique identifier of an agent instance. Like a Docker container ID: a
/// random hex string that can be abbreviated to any unique prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(String);

impl AgentId {
    pub fn generate() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Abbreviated form for tables, like the 12-character IDs in `docker ps`.
    pub fn short(&self) -> &str {
        short(&self.0)
    }
}

/// The first twelve characters of an id-like string, the abbreviation
/// `docker ps` shows, without splitting a character: a shorter string is
/// returned whole.
pub fn short(s: &str) -> &str {
    let end = s.char_indices().nth(12).map_or(s.len(), |(i, _)| i);
    &s[..end]
}

impl From<String> for AgentId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for AgentId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Immutable description of how an agent is created — the "image".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    /// Human-friendly name, unique among live agents.
    pub name: String,
    /// Runtime hosting the agent: `claude-code`, `codex`, `gemini-cli`,
    /// `cursor`, `custom`, ... Free-form so new runtimes need no code change.
    #[serde(default)]
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Command line that launches the agent. Empty for externally managed
    /// agents that only register themselves.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// `run` gives the agent its own linked worktree and branch instead of
    /// the checkout it was pointed at, so its edits are a layer of their own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolate: bool,
    /// `run` gives the agent a terminal rather than pipes, so an
    /// interactive runtime works under supervision and `attach` can reach
    /// it. Output still lands in the log.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tty: bool,
    /// A restarted daemon relaunches this agent under the same identity,
    /// so the read set, journal cursor, checkpoints and leases it already
    /// has still describe it. Opt-in: starting `agentd` should not spawn
    /// processes nobody asked it to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restore: bool,
    /// `run` puts the agent in a `tmux` pane instead of running it
    /// itself, so a person can reach it with `tmux attach`. tmux owns
    /// the process, so the agent is registered rather than supervised:
    /// no captured log, and it ends when its command does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_pane: bool,
    /// When to start it again after it exits. Only a managed agent can
    /// have one: the daemon has to own the process to restart it.
    #[serde(default, skip_serializing_if = "RestartPolicy::is_no")]
    pub restart: RestartPolicy,
    /// Names that must be running before this one starts. Ordering for
    /// `agentdocker up`, where a set of agents is started together and
    /// one of them is a server the others talk to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// An Antigravity CLI launch asks that AgentDocker's own MCP tools run
    /// without agy asking each time, for this session alone: the person's
    /// opt-in, honoured only on a launch the daemon verifies as theirs
    /// ([`LAUNCHED_BY_LABEL`]), and never shell commands or another server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_agentdocker_tools: bool,
    /// The verified human launch explicitly requested full access. Evidence
    /// for display only. Never turn this bit back into tool arguments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_access: bool,
}

/// When a managed agent that has exited should be started again.
///
/// The daemon watches its own children, so this is the one place that
/// can act on an exit the moment it happens. The default is `No`:
/// restarting is a decision, and a supervisor that restarts by default
/// turns a command that fails immediately into a loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// Never. What exited stays exited.
    #[default]
    No,
    /// Only when it failed, and only so many times. A command that is
    /// broken rather than flaky should stop being retried.
    OnFailure { max: u32 },
    /// Whatever the exit code — a service that is meant to be up.
    Always,
}

/// How many times `on-failure` retries when no number is given. Enough
/// to ride out a flake, few enough that a genuinely broken command stops
/// quickly and says so.
pub const DEFAULT_RESTART_LIMIT: u32 = 3;

impl RestartPolicy {
    /// `no`, `always`, `on-failure`, `on-failure:5`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        match text {
            "no" | "never" => Some(Self::No),
            "always" => Some(Self::Always),
            "on-failure" => Some(Self::OnFailure {
                max: DEFAULT_RESTART_LIMIT,
            }),
            _ => {
                let max = text.strip_prefix("on-failure:")?;
                Some(Self::OnFailure {
                    max: max.parse().ok()?,
                })
            }
        }
    }

    /// Whether an agent that ended like this, having already been
    /// restarted this many times, should be started again.
    ///
    /// `Failed` counts as a failure — it is how a spawn that never got
    /// off the ground is recorded — and so does an exit with no code,
    /// which is what a signal leaves behind.
    pub fn restarts(&self, status: &AgentStatus, already: u32) -> bool {
        match self {
            Self::No => false,
            Self::Always => true,
            Self::OnFailure { max } => already < *max && failed(status),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::No => "no".to_owned(),
            Self::Always => "always".to_owned(),
            Self::OnFailure { max } => format!("on-failure:{max}"),
        }
    }

    pub fn is_no(&self) -> bool {
        matches!(self, Self::No)
    }

    /// Whether this policy would restart an ending like this but has used
    /// up its restarts: `on-failure`, a failure, the limit reached.
    /// `always` never runs out, and an ending the policy would not
    /// restart anyway (an exit 0 under `on-failure`) is not giving up.
    pub fn exhausted(&self, status: &AgentStatus, already: u32) -> bool {
        match self {
            Self::OnFailure { max } => already >= *max && failed(status),
            Self::No | Self::Always => false,
        }
    }
}

/// Whether an ending was a failure. A clean zero is the only success.
fn failed(status: &AgentStatus) -> bool {
    !matches!(status, AgentStatus::Exited { code: Some(0) })
}

/// How long to wait before the nth restart.
///
/// Doubling from a fifth of a second and capped at half a minute. The
/// first restart is nearly immediate, because the common case is a
/// process that died for a reason that has passed; the cap is there
/// because the other case is a command that will fail every time, and
/// the daemon should not spend a core discovering that.
pub fn restart_delay(already: u32) -> std::time::Duration {
    let millis = 200_u64.saturating_mul(1_u64 << already.min(8));
    std::time::Duration::from_millis(millis.min(30_000))
}

/// Which branch and commit an agent's checkout is on, as last observed —
/// by the daemon reading `.git` on a timer, or reported by a hook the
/// moment it sees a tool run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcsState {
    /// `None` when HEAD is detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit HEAD points at; `None` on an unborn branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Uncommitted changes, when something cheap can tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    pub updated_at: DateTime<Utc>,
}

impl VcsState {
    /// Same branch, commit, and dirtiness — the timestamp does not count.
    pub fn same_as(&self, other: &VcsState) -> bool {
        self.branch == other.branch && self.head == other.head && self.dirty == other.dirty
    }

    /// The first seven characters of the commit, as git prints it.
    pub fn short_head(&self) -> Option<&str> {
        self.head.as_deref().map(|head| {
            let end = head.char_indices().nth(7).map_or(head.len(), |(i, _)| i);
            &head[..end]
        })
    }

    /// `main@3f9c1e0`, `(detached)@3f9c1e0`, or `main (unborn)`.
    pub fn describe(&self) -> String {
        match (&self.branch, self.short_head()) {
            (Some(branch), Some(head)) => format!("{branch}@{head}"),
            (None, Some(head)) => format!("(detached)@{head}"),
            (Some(branch), None) => format!("{branch} (unborn)"),
            (None, None) => "-".to_owned(),
        }
    }
}

/// A running agent process nobody has registered, as `discover` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProcess {
    pub pid: u32,
    pub ppid: u32,
    /// From the known-runtime table: `claude-code`, `codex`, ...
    pub runtime: String,
    /// The command line, as `ps` shows it.
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// The project containing `cwd`, without a fingerprint — the id is
    /// assigned when the process is adopted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// The multiplexer this process lives in, where it lives in one:
    /// `tmux`, `screen`, `zellij`, herdr. A person can attach to it with
    /// the tool that already owns its terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::multiplexer::Session>,
    /// The Claude Code team its command line puts it in, as a teammate;
    /// a lead is only known once its session is registered. See
    /// [`crate::team`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<crate::team::TeamMembership>,
}

impl DiscoveredProcess {
    /// The name `adopt` gives the agent unless told otherwise.
    pub fn default_name(&self) -> String {
        format!("{}-{}", self.runtime, self.pid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentStatus {
    Created,
    Running,
    /// A stop signal was sent; exit has not yet been observed.
    Stopping,
    Exited {
        code: Option<i32>,
    },
    Failed {
        reason: String,
    },
}

impl AgentStatus {
    /// Created or running: the agent still counts as present.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Created | Self::Running | Self::Stopping)
    }
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Created => f.write_str("created"),
            Self::Running => f.write_str("running"),
            Self::Stopping => f.write_str("stopping"),
            Self::Exited { code: Some(code) } => write!(f, "exited ({code})"),
            Self::Exited { code: None } => f.write_str("exited (code unknown)"),
            Self::Failed { reason } => write!(f, "failed: {reason}"),
        }
    }
}

/// How hard a run was asked to stop. Ordered: a kill is the stronger,
/// and a request never weakens one already made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopIntent {
    /// Asked to end, and given its grace to do so.
    Graceful,
    /// Ended at once.
    Kill,
}

impl StopIntent {
    /// What a stop request with this `force` asks.
    pub fn of(force: bool) -> Self {
        if force { Self::Kill } else { Self::Graceful }
    }

    /// Whether it is sent as a forced stop.
    pub fn force(self) -> bool {
        self == Self::Kill
    }
}

/// Why a hook's report of a model was not kept ([`AgentRecord::take_report`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportRefusal {
    /// The report itself is malformed, or dated after now.
    Invalid(&'static str),
    /// Of a session other than the record's.
    OtherSession,
    /// Of a process generation other than the record's.
    OtherProcess,
}

/// How a run ended, where the daemon held evidence of it at the moment
/// it ended; kept beside [`AgentStatus`], which it never changes. A run
/// ended without such evidence has none, which reads as unknown: never
/// as a signal, never as anything the status alone cannot say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunEnd {
    /// Its process was ended by this signal, as the owner that waited
    /// for it saw.
    Signal { signal: i32 },
    /// The previous run's owner disappeared without a final report.
    OwnerLost {
        /// True until the serving daemon confirms the previous run is gone.
        process_live: bool,
    },
    /// Its process was found gone, by a look that did not see it end.
    FoundGone,
    /// Its program never began: the launch failed before exec.
    NeverStarted,
    /// It was taken off the register with no process of its own to end.
    Deregistered,
    /// One a newer daemon recorded.
    #[serde(other)]
    Unknown,
}

impl RunEnd {
    /// What a reader says of it.
    pub fn words(self) -> String {
        match self {
            Self::Signal { signal } => format!("ended by signal {signal}"),
            Self::OwnerLost { process_live: false } => "not receiving messages: its supervisor is gone".to_owned(),
            Self::OwnerLost { process_live: true } => "not receiving messages: its supervisor is gone. Wait for the previous process to exit before reconnecting".to_owned(),
            Self::FoundGone => "ended, found gone".to_owned(),
            Self::NeverStarted => "never started".to_owned(),
            Self::Deregistered => "deregistered".to_owned(),
            Self::Unknown => "ended".to_owned(),
        }
    }
}

/// Everything the daemon knows about one agent instance — the "container".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub id: AgentId,
    pub spec: AgentSpec,
    pub status: AgentStatus,
    /// Host that supervises the agent. Always `local` until federation lands.
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// When the process behind `pid` started, so a recycled pid is not
    /// mistaken for the agent. `None` when the platform can't tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_started_at: Option<DateTime<Utc>>,
    /// Dedicated process group created by agentd for a managed command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_group: Option<u32>,
    /// `true` when agentd spawned the process, `false` when an external
    /// process registered itself.
    pub managed: bool,
    /// This run began with a checked terminal reconnect. While Created, its
    /// PID and birth identify the launcher, until the provider registers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_reconnect: bool,
    /// The multiplexer this agent lives in, where it lives in one. Set
    /// when it registers or is adopted; `None` for a managed agent,
    /// which lives in the daemon's own terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::multiplexer::Session>,
    /// The application its terminal is in (Terminal, iTerm, an editor)
    /// and its terminal device, read from its ancestry when it registers
    /// or is adopted. What the app names it by and brings forward to reach
    /// it. `None` for a managed agent, for one inside a multiplexer whose
    /// server has no such ancestor, and where nothing could be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<crate::terminal::Host>,
    /// How many times the daemon has started this agent again after an
    /// exit. Kept on the record because `on-failure` counts, and because
    /// a reader deserves to know an agent has died nine times.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub restarts: u32,
    /// Whether a stop was asked of this agent's current run, so that once
    /// it has ended its record says whether that ending followed one: the
    /// exit a stop ends in may be 0, and its status alone would read as
    /// success. `Some(true)` from the transition that publishes
    /// `agent_stopping` ([`AgentRecord::mark_stopping`]), kept once the
    /// agent has exited, through a daemon restart and for as long as the
    /// record is retained. `Some(false)` when a run begins under this id
    /// ([`AgentRecord::begin_run`]: a new record, a restart by its policy,
    /// a restore, a relaunch, a process joining the record) and no stop
    /// has been asked of it since; where a fresh process's record is
    /// folded into this one (a session resumed, input resumed), the fresh
    /// process's own mark comes with its run. `None` on a record no daemon
    /// that keeps
    /// this has written since its run began: unknown, and never taken as
    /// `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_requested: Option<bool>,
    /// How hard its current run was asked to stop, by a person or an
    /// agent: the strongest request made of it, raised and never lowered,
    /// and no run's but this one's ([`AgentRecord::ask_stop`],
    /// [`AgentRecord::begin_run`]). Committed before anything is
    /// signalled, so that a daemon that reopens with the stop still
    /// undelivered sends what was asked and not something weaker, or
    /// nothing ([`AgentRecord::stop_owed`]). Absent where nobody asked: a
    /// daemon stopping its agents as it shuts down marks the stop
    /// (`stop_requested`) and leaves this alone, since that stop is its
    /// own to deliver and not the next daemon's, under which the agent is
    /// meant to carry on or be brought back. Absent too on a record a
    /// daemon that does not keep it wrote last, where nothing is owed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_intent: Option<StopIntent>,
    /// How its current run ended, where the daemon held evidence at the
    /// moment it ended ([`RunEnd`]). Written with the ending status, in
    /// the same transition ([`AgentRecord::end_run`]), and cleared when a
    /// run begins ([`AgentRecord::begin_run`]); a fresh process folded
    /// into this record brings its own. `None` when nothing proved how it
    /// ended, on a run that has not ended, and on a record written before
    /// this was kept: unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<RunEnd>,
    /// Whether `spec`'s provider and model are what its current run's own
    /// launch or registration stated, a statement of none included. Set
    /// when a run begins under this id ([`AgentRecord::begin_run`]); where
    /// a fresh process's record is folded into this one, the fresh one's
    /// comes with its provider and model ([`AgentRecord::take_model`]).
    /// `false` on a record no daemon that keeps this has written since its
    /// run began: its provider and model may be an earlier run's, and are
    /// evidence of no launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_of_run: bool,
    /// The model its provider's hook last reported for a root turn of its
    /// current run ([`AgentRecord::take_report`]). Run-scoped like
    /// `spec`'s provider and model: cleared when a run begins or states
    /// its own, carried with a fresh run folded into this record. `None`
    /// when nothing was reported, and on a record written before this was
    /// kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<crate::evidence::ReportedModel>,
    /// The restart policy a stop cleared, kept beside the `No` the stop
    /// writes into `spec.restart` (which an older daemon reads, so it is
    /// written as before). Written in the same commit as that `No` and
    /// its `agent_restart_cleared`; a later stop, finding the policy
    /// already `No`, leaves it. It is history: a reader says the policy
    /// is cleared only while `spec.restart` is still `No`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_before_stop: Option<RestartPolicy>,
    /// Engine identity and intent for a managed container; never a host PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<crate::container::ManagedContainer>,
    /// The session owner holding this managed agent's child, when one
    /// does; absent for adopted, registered and older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::session::SessionOwner>,
    /// The project derived from `spec.workdir` when the agent was created;
    /// `None` when there was no working directory to derive it from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectRef>,
    /// Branch and head of the checkout, when the agent has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcs: Option<VcsState>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub last_seen: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_activity: Option<crate::ActivityObservation>,
    /// When the newest first-hand (strong) observation of this agent was
    /// made — its own adapter's report, Codex's shared server's — kept
    /// apart from `reported_activity`, which a later weak word may
    /// replace. A screen read before it is never judged waiting
    /// ([`crate::judgment::ScreenJudgment::superseded_on`]). A daemon
    /// predating it ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_hand_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_delivery: Option<crate::InputDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_availability: Option<crate::ProviderAvailability>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub adapter_contacts: std::collections::BTreeMap<crate::AdapterKind, crate::AdapterContact>,
    /// When this process last read its own queue (`inbox`, `ack_inbox`): a
    /// session with no adapter that takes its messages itself is reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_read: Option<crate::AdapterContact>,
    /// The last contact of a session known by its key alone (no process
    /// here, nothing supervising it): what a verified provider host sent
    /// for it, and when. Its presence is reckoned from this
    /// ([`SESSION_PRESENCE`]); its lifecycle never is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_contact: Option<SessionContact>,
    /// The external controller that consumes this agent's queued input,
    /// while one is bound. See [`crate::InputBinding`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_binding: Option<crate::InputBinding>,
    /// Proof carried across a native terminal reservation until the daemon
    /// accepts its replacement. Never a queue consumer or restart target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_codex_input: Option<Box<crate::InputBinding>>,
    /// Only between the terminal reservation and its first successful bind.
    /// An explicit unbind after that returns control to ordinary readers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_codex_input: bool,
    /// When each queued message was first offered to a legacy reader (a
    /// hook's delivery queue, an inbox read, a subscription backlog), kept
    /// so a controller that binds later knows which messages may already
    /// have been injected. Cleared as messages leave the queue.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub legacy_offers: std::collections::BTreeMap<crate::MessageId, DateTime<Utc>>,
    /// The opt-in judge read its quiet screen as waiting on the person:
    /// what for, how sure, and which screen of which process. It raises
    /// the agent's activity while it stands and never lowers it; a change
    /// of screen, a screen that can no longer be read, a first-hand report
    /// made after the screen was read (which takes it off the record for
    /// good) or another process ends it (see [`crate::judgment`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<crate::judgment::ScreenJudgment>,
    /// Its place in a Claude Code agent team — the lead of one, or a
    /// teammate with the name and colour its lead gave it — as the
    /// daemon reads it from the process's command line and Claude's team
    /// files ([`crate::team`]). Attached and taken away by the daemon
    /// alone (`agent_team_changed`); a client's own value is dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<crate::team::TeamMembership>,
    /// What the provider itself says of this agent's conversation: the
    /// role it gave the thread and the thread that spawned it (Codex's
    /// multi-agent threads). Learned once the conversation is bound and
    /// its rollout or shared server has been read; `None` until then, and
    /// for runtimes that say nothing of the kind. See [`ProviderThread`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ProviderThread>,
    /// Its standby at the end of a turn, where one was ever set: see
    /// [`Standby`]. `None` for a record that never had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby: Option<Standby>,
    /// The conversation its provider is in now, where it moved from the
    /// one the session began with (its `session_id`): an Antigravity CLI
    /// process after `/clear`, or a switch. What a relaunch resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// Whether this record's isolated worktree is trusted for its
    /// Antigravity CLI session alone: set only by a card start that verified
    /// trust on the checkout it isolated from, never by a client launch spec.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_worktree: bool,
    /// Owned-PTY live channel state for this process generation, when
    /// supervised on a PTY or wrapped by `agentdocker agy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty_channel: Option<crate::pty_channel::PtyChannelRecord>,
    /// Consecutive mid-turn tool boundaries reported while the front unoffered
    /// message in this agent's delivery queue stayed waiting; absent when the
    /// queue is clear or no boundary has missed since the message arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_delivery: Option<MissedDelivery>,
    /// Queue head a bound external receiver offered to an active-turn hook
    /// while awaiting its exact provider receipt; cleared on receipt, pause,
    /// acknowledgement, or a new process generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered_input: Option<OfferedInput>,
    /// Observed on list and inspect only. The session may still be
    /// receiving even though its receiver can no longer restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub controller_release_missing: bool,
}

/// Queue head reserved and offered by a bound external receiver on an active-turn
/// hook boundary while awaiting its exact provider receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferedInput {
    pub process_started_at: DateTime<Utc>,
    pub message: crate::MessageId,
}

/// Minimum consecutive missed mid-turn boundaries before an ordinary queued
/// message changes the session's reading out of `"Receiving messages"`.
pub const MISSED_BOUNDARY_THRESHOLD: u32 = 3;

/// Minimum age in seconds of the oldest waiting message before consecutive
/// missed mid-turn boundaries change an ordinary message's reading.
pub const MISSED_BOUNDARY_MIN_AGE_SECS: i64 = 30;

/// Consecutive mid-turn `ReportActivity(Working)` observations recorded while
/// `message` stood unoffered at the front of the session's delivery queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissedDelivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_started_at: Option<DateTime<Utc>>,
    pub message: crate::MessageId,
    pub kind: String,
    pub oldest_waiting_at: DateTime<Utc>,
    pub consecutive: u32,
    pub last_missed_at: DateTime<Utc>,
}

impl MissedDelivery {
    /// Whether this record belongs to `agent`'s current live generation.
    /// Intentionally has no wall-clock expiry: a single long tool call emits no
    /// hooks while running, so the reading must stay in place until delivery,
    /// acknowledgement, turn end, or process restart clears it.
    pub fn current_for(&self, agent: &AgentRecord) -> bool {
        self.process_started_at == agent.process_started_at && self.consecutive > 0
    }
}

/// A session's standby at the end of each turn the model finished: its
/// turn-end hook listens for up to `bound_secs` for a message to the agent
/// and, when one comes, keeps the session going with it, at most
/// [`STANDBY_WAKES`] times in one turn. The hook can wait only so long at
/// a time ([`STANDBY_WAIT_MAX_SECS`]), so a longer listening is several
/// waits: one that runs out with listening left keeps the session going
/// with a line that asks nothing of it, and its next turn's end waits
/// again. Only a runtime whose turn-end hook may wait has one (the
/// Antigravity CLI). The person arms it; the agent itself may shorten or
/// end its own, and arm itself again only in a session launched to stand
/// by ([`standby_change`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standby {
    /// How long the session listens after a turn ends; 0 is off.
    pub bound_secs: u64,
    /// Who set it last: `user`, or the agent itself.
    pub set_by: String,
    /// The session was launched to stand by (`agentdocker agy --standby`,
    /// a card's start, a crew).
    #[serde(default)]
    pub launched: bool,
    /// The standby in progress, while its hook waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing_by: Option<StandingBy>,
    /// Until when the listening in progress lasts: set when a standby
    /// begins after a turn, kept across the waits that carry it, and gone
    /// once it ends for any reason but a wait running out with time left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listening_until: Option<DateTime<Utc>>,
    /// How the last standby ended, and when; none while one is in
    /// progress. What tells a session that has stopped listening from one
    /// that was never armed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<StandbyEnded>,
}

impl Standby {
    /// The standby carried across a session resume (`AD-181`): keeps the
    /// armed bound and who set it when `bound_secs > 0`, clears all per-run
    /// listening state (`standing_by`, `listening_until`, `ended`), and resets
    /// `launched` to `false` (a plain resume was not launched to stand by, so
    /// self-arm authority does not carry over and an explicit `PrepareLaunch`
    /// grant on resume still applies through the normal guard). Returns `None`
    /// when standby was explicitly turned off (`bound_secs == 0`).
    pub fn carried_across_resume(&self) -> Option<Self> {
        (self.bound_secs > 0).then(|| Self {
            bound_secs: self.bound_secs,
            set_by: self.set_by.clone(),
            launched: false,
            standing_by: None,
            listening_until: None,
            ended: None,
        })
    }

    /// The listening a wait beginning at `now` belongs to, where an
    /// earlier wait left one to take up: the one in progress, or one whose
    /// last wait ran out at its bound no longer than
    /// [`STANDBY_BETWEEN_WAITS`] ago. A listening left by a wait that
    /// nothing carried on is over, and the next wait begins a new one.
    pub fn listening_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let carried = self.ended.as_ref().is_none_or(|ended| {
            ended.reason == StandbyEnd::Bound && now - ended.at < STANDBY_BETWEEN_WAITS
        });
        self.listening_until.filter(|until| carried && *until > now)
    }
}

/// The end of a standby: when, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyEnded {
    pub at: DateTime<Utc>,
    pub reason: StandbyEnd,
}

/// What a standby's clock reads: the session is listening until a time, or
/// it stopped listening at one and nothing wakes it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandbyClock {
    Listening {
        until: DateTime<Utc>,
    },
    Ended {
        at: DateTime<Utc>,
        reason: StandbyEnd,
    },
}

/// How long after a wait ran out its session may take to begin the next
/// one before it no longer reads as listening: the turn that carries a
/// listening from one wait to the next is a line and its answer.
pub const STANDBY_BETWEEN_WAITS: chrono::Duration = chrono::Duration::minutes(5);

/// How long after a standby ended a hook contact of its session is still
/// that standby's own: the turn-end hook that waited goes on for a moment
/// after its wait, and its last word to the daemon is not the session
/// back at work.
pub const STANDBY_END_SETTLES: chrono::Duration = chrono::Duration::seconds(15);

/// How long a woken standby gives the turn-end hook and CLI to begin the
/// continuation turn (`standby_turn`) before an unanswered wake is settled
/// as not listening and its sender is told the message was not read.
pub const STANDBY_WAKE_SETTLES: chrono::Duration = chrono::Duration::seconds(30);

/// What `record`'s standby clock reads at `now`: listening, while a wait
/// is in progress or the next one of the same listening is about to
/// begin; ended, when an armed session's standby ran out, was cut or was
/// not taken up again and nothing of the session has run since; none for a
/// session that is not armed, or that left its standby to work (a message
/// woke it, the person typed, or one of its hooks has run since the
/// standby ended: it is in a turn, and stands by again at that turn's
/// end). A wait that ran out with listening left is carried on by a short
/// turn of the session: that turn's hooks are the standby's own, so a
/// listening no wait took up within [`STANDBY_BETWEEN_WAITS`] reads as
/// ended whatever ran in that time, and only a hook that ran after it
/// says the session is in a turn again.
pub fn standby_clock(record: &AgentRecord, now: DateTime<Utc>) -> Option<StandbyClock> {
    let standby = record
        .standby
        .as_ref()
        .filter(|standby| standby.bound_secs > 0 && record.status.is_live())?;
    if let Some(standing) = standby
        .standing_by
        .as_ref()
        .filter(|standing| standing.until > now)
    {
        return Some(StandbyClock::Listening {
            until: standby
                .listening_until
                .map_or(standing.until, |until| until.max(standing.until)),
        });
    }
    let ended = standby.ended.as_ref()?;
    // Whether a hook of the session has run later than `after` the end.
    let ran_since = |after: chrono::Duration| {
        record
            .adapter_contacts
            .get(&crate::AdapterKind::Hooks)
            .is_some_and(|contact| contact.observed_at > ended.at + after)
    };
    let stopped = Some(StandbyClock::Ended {
        at: ended.at,
        reason: ended.reason,
    });
    match ended.reason {
        StandbyEnd::Bound if standby.listening_until.is_some() => {
            if let Some(until) = standby.listening_at(now) {
                Some(StandbyClock::Listening { until })
            } else if ran_since(STANDBY_BETWEEN_WAITS) {
                None
            } else {
                stopped
            }
        }
        StandbyEnd::Bound | StandbyEnd::Closed | StandbyEnd::Stopped | StandbyEnd::Unknown => {
            if ran_since(STANDBY_END_SETTLES) {
                None
            } else {
                stopped
            }
        }
        StandbyEnd::Woke => {
            let active_turn = record.reported_activity.as_ref().is_some_and(|obs| {
                obs.activity == crate::ReportedActivity::Working
                    && obs.observed_at > ended.at + STANDBY_END_SETTLES
                    && now - obs.observed_at < STANDBY_BETWEEN_WAITS
            });
            if now - ended.at < STANDBY_BETWEEN_WAITS
                || ran_since(STANDBY_END_SETTLES)
                || active_turn
            {
                None
            } else {
                stopped
            }
        }
        StandbyEnd::Typed | StandbyEnd::ParentGone | StandbyEnd::Off | StandbyEnd::Superseded => {
            None
        }
    }
}

/// A span for a clock: `7h 12m`, `41m`, `50s`.
pub fn clock_span(span: chrono::Duration) -> String {
    let seconds = span.num_seconds().max(0);
    match (seconds / 3600, seconds % 3600 / 60) {
        (0, 0) => format!("{seconds}s"),
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

impl StandbyClock {
    /// The clock in words, beside a session's state: how long it still
    /// listens, or how long ago it stopped.
    pub fn words(&self, now: DateTime<Utc>) -> String {
        match self {
            Self::Listening { until } => format!("{} left", clock_span(*until - now)),
            Self::Ended { at, .. } => format!("ended {} ago", clock_span(now - *at)),
        }
    }
}

/// A standby in progress: its hook process, which waits, and until when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingBy {
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub pid: u32,
    pub born: DateTime<Utc>,
}

/// How long a session launched to stand by listens, unless told: a
/// working day, so that a team started in the morning still hears one
/// another in the evening.
pub const STANDBY_LAUNCH_SECS: u64 = 8 * 60 * 60;
/// The longest a standby may be armed to listen for.
pub const STANDBY_MAX_SECS: u64 = 24 * 60 * 60;
/// The longest one wait of a standby lasts: under the turn-end hook's
/// timeout setup writes ([`crate::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS`]),
/// less a margin for the hook's own ending.
pub const STANDBY_WAIT_MAX_SECS: u64 = crate::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS - 30;
/// The shortest wait that may carry a listening on to the next: each
/// carrying is a call to the session's model, so a hooks file that gives
/// the hook little room ends the listening at its first wait instead of
/// calling the model every few seconds.
pub const STANDBY_KEEP_MIN_SECS: u64 = 20 * 60;
/// How many times one turn is kept going by its standby: by a message it
/// waited for, or to carry its listening from one wait to the next. A
/// backstop against two sessions waking each other without end; a team
/// that works a day through messages stays well inside it.
pub const STANDBY_WAKES: u64 = 100;

/// Why a standby ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandbyEnd {
    /// A message came: the session goes on with it.
    Woke,
    /// Its time ran out with nothing to tell.
    Bound,
    /// The person typed a line at the session's own prompt.
    Typed,
    /// The session's CLI is gone.
    ParentGone,
    /// The standby was turned off, or its record ended.
    Off,
    /// A newer standby of the same session began.
    Superseded,
    /// The hook went without a word: the person pressed Esc, or the hook
    /// was killed.
    Closed,
    /// A turn of the armed session ended and no standby followed it: the
    /// turn did not finish (it failed, met a provider limit, or the person
    /// stopped it), it had been kept going [`STANDBY_WAKES`] times, or a
    /// wait that ran out with listening left was too short to carry on.
    Stopped,
    #[serde(other)]
    Unknown,
}

impl StandbyEnd {
    pub fn word(self) -> &'static str {
        match self {
            Self::Woke => "woke",
            Self::Bound => "bound",
            Self::Typed => "typed",
            Self::ParentGone => "parent_gone",
            Self::Off => "off",
            Self::Superseded => "superseded",
            Self::Closed => "closed",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }
}

/// What a request to arm, change or end a standby makes of `record`'s
/// (`bound_secs` 0 ends it), asked by `by`: the person arms any session's;
/// an agent may shorten or end its own, and arm itself (or lengthen its
/// own) only in a session launched to stand by; never another's. A message
/// from another agent can therefore never put a session into standby. A
/// wait in progress at `now` goes on under the new bound: the session
/// listens for `bound_secs` from `now`, and its wait ends no later.
pub fn standby_change(
    record: &AgentRecord,
    by: &str,
    by_is_human: bool,
    bound_secs: u64,
    now: DateTime<Utc>,
) -> Result<Standby, &'static str> {
    if bound_secs > STANDBY_MAX_SECS {
        return Err("a standby is at most 24 hours");
    }
    let current = record.standby.as_ref();
    let launched = current.is_some_and(|standby| standby.launched);
    if !by_is_human {
        if by != record.id.as_str() {
            return Err("only the person, or the agent itself, sets an agent's standby");
        }
        let shorter = bound_secs <= current.map_or(0, |standby| standby.bound_secs);
        if !shorter && !launched {
            return Err(
                "only the person arms a standby; an agent may shorten or end its own, and arm itself only in a session launched to stand by",
            );
        }
    }
    // The wait in progress, kept unless the standby is turned off: the
    // listening it belongs to is the bound now set, from now, whether that
    // is longer than what it had or shorter, and the wait ends within it.
    let listening = now + chrono::Duration::seconds(bound_secs as i64);
    let standing_by = current
        .and_then(|standby| standby.standing_by.clone())
        .filter(|_| bound_secs > 0)
        .map(|standing| StandingBy {
            until: standing.until.min(listening),
            ..standing
        });
    Ok(Standby {
        bound_secs,
        set_by: by.to_owned(),
        launched,
        // With no wait in progress the next one begins a listening of the
        // bound now set, never one an earlier bound left.
        listening_until: standing_by.as_ref().map(|_| listening),
        standing_by,
        ended: current.and_then(|standby| standby.ended.clone()),
    })
}

/// The label an agent's roles are kept in (`role=reviewer`, or
/// `role=reviewer,tester` for several, sorted), so a hand-off or a message
/// can name an agent by what it does: `role:reviewer`.
pub const ROLE_LABEL: &str = "role";

/// Roles as the label keeps them: sorted, each once, comma-joined; `None`
/// for none.
pub fn join_roles<'a>(roles: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut roles: Vec<&str> = roles
        .into_iter()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    roles.sort_unstable();
    roles.dedup();
    (!roles.is_empty()).then(|| roles.join(","))
}
/// The prefix that names an agent by its role in a reference.
pub const ROLE_PREFIX: &str = "role:";
/// A role's shape: a short lowercase word of letters, digits and hyphens.
pub const ROLE_CHARS: usize = 40;

/// Whether a role can be set: one to forty characters of `a-z`, `0-9`
/// and `-`, neither starting nor ending with a hyphen.
pub fn check_role(role: &str) -> Result<(), &'static str> {
    if role.is_empty() || role.len() > ROLE_CHARS {
        return Err("a role is one to forty characters");
    }
    if !role
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("a role is lowercase letters, digits and hyphens");
    }
    if role.starts_with('-') || role.ends_with('-') {
        return Err("a role neither starts nor ends with a hyphen");
    }
    Ok(())
}

/// The longest name a person can give an agent, in characters.
pub const NAME_CHARS: usize = 64;

/// Whether `name` can be given to an agent by `rename`: one to
/// [`NAME_CHARS`] characters, no control characters or surrounding space,
/// and none of the spellings that address something other than an agent
/// (`project`, `all`, `project:…`, `topic:…`, `role:…`).
pub fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.chars().count() > NAME_CHARS {
        return Err("a name is one to sixty-four characters");
    }
    if name.trim() != name {
        return Err("a name neither starts nor ends with a space");
    }
    if name.chars().any(char::is_control) {
        return Err("a name has no control characters");
    }
    if matches!(name, "project" | "all" | "user")
        || ["project:", "topic:", ROLE_PREFIX]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return Err("that name is how something else is addressed; pick another");
    }
    Ok(())
}

/// The base name requested by a launcher. Choosing a role is a choice of
/// name too. Only the tool fallback is marked for renaming in the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchName {
    pub base: String,
    pub generated: bool,
}

impl LaunchName {
    pub fn for_start(runtime: &str, role: Option<&str>, typed: Option<&str>) -> Self {
        let chosen = typed.or(role);
        let tool = crate::runtime::spec(runtime)
            .and_then(|spec| spec.clis.first().copied())
            .unwrap_or(runtime);
        Self {
            base: chosen.unwrap_or(tool).to_owned(),
            generated: chosen.is_none(),
        }
    }

    pub fn apply(&self, spec: &mut AgentSpec) {
        spec.name.clone_from(&self.base);
        spec.labels.insert(
            NAME_LABEL.into(),
            if self.generated {
                TOOL_NAME
            } else {
                CHOSEN_NAME
            }
            .into(),
        );
    }
}

/// The first free spelling of a base name. A client can suggest it, but
/// only the daemon, holding the registry for the write, can allocate it.
pub fn available_name(base: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(base) && check_name(base).is_ok() {
        return base.to_owned();
    }
    for n in 2u64.. {
        let suffix = format!("-{n}");
        let stem: String = base.chars().take(NAME_CHARS - suffix.len()).collect();
        let candidate = format!("{stem}{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("more live sessions than session numbers")
}

/// Label an adapter sets when it made the name up from a runtime and an
/// identifier rather than a person choosing it.
pub const NAME_LABEL: &str = "name";
/// The value of [`NAME_LABEL`] for a made-up name.
pub const GENERATED_NAME: &str = "generated";
/// A no-role launch uses the tool's command as a readable generated name.
pub const TOOL_NAME: &str = "tool";
/// The value of [`NAME_LABEL`] for a name a person chose with `rename`. It
/// overrides every inference from the name's shape: `codex-4242` chosen for
/// the process 4242 is a chosen name, not the adapter's.
pub const CHOSEN_NAME: &str = "chosen";

/// The label that says who started an agent. `user` (the person): a `run`,
/// `run_container` or `resume_session` sent by a process the daemon found
/// outside every agent's session (the app, the person's own terminal); an
/// agent started on a card by the person or by one of their board's rules;
/// or a session that registered itself (hooks, MCP, `adopt`) whose
/// process's parents reach the top through one of the person's session
/// roots (a terminal or editor application root installed, `login`,
/// `sshd`) with no agent's session anywhere among them.
/// [`LAUNCHED_BY_AGENT`] or [`LAUNCHED_BY_UNKNOWN`] for such a session
/// whose parents say otherwise. Only the daemon sets it, and once set it
/// stays: a client's spec never brings it in, and a record without it (a
/// launch from inside an agent's session, a connector agent, a session
/// known by its key alone, a record from before) is nobody's in particular.
///
/// It is attribution, for showing and filtering (`mine`), never
/// authorization: a terminal window an agent opens through the system's
/// app launcher (`open`, `osascript`) has the same parents as the person's
/// own and is not told apart from it, so nothing may grant rights from it.
pub const LAUNCHED_BY_LABEL: &str = "launched_by";
/// [`LAUNCHED_BY_LABEL`] for a registered session an agent's session stands
/// above.
pub const LAUNCHED_BY_AGENT: &str = "agent";
/// [`LAUNCHED_BY_LABEL`] for a registered session whose parents could no
/// longer say who started it (orphaned, a parent ended or its pid reused).
pub const LAUNCHED_BY_UNKNOWN: &str = "unknown";

/// Label the remote connector puts on the agent it registers
/// (`connector=true`): an external agent with no process on this machine.
/// Its runtime (`claude-browser`, `chatgpt-browser`) names the vendor
/// account it came through, not a browser: every client of that account
/// presents the same grant.
pub const CONNECTOR_LABEL: &str = "connector";

/// Label the remote connector puts on the agent it registers, saying what
/// is known of the surface that will use it: [`UNVERIFIED_SURFACE`], since
/// the browser side panel, the web and desktop apps and a terminal reaching
/// the account's connectors are indistinguishable at consent.
pub const SURFACE_LABEL: &str = "surface";
/// The value of [`SURFACE_LABEL`] when nothing proves which surface it is.
pub const UNVERIFIED_SURFACE: &str = "unverified";

/// How long a browser agent reached through the remote connector counts as
/// connected after its last tool call: one access token's lifetime. Such an
/// agent has no process here whose end could retire it, and its record stays
/// registered until its grant is revoked, so its last tool call is the only
/// evidence that anyone is still on the other side (the connector does not
/// count a client initializing or listing tools). Past this, the vendor
/// has to come back with a refresh before it can say anything at all.
pub const CONNECTOR_PRESENCE: chrono::Duration = chrono::Duration::hours(1);

/// The provider profile a session belongs to, as its verified host names it
/// (for Codex, its canonical `CODEX_HOME`). With the runtime and the
/// provider's session id it is the session's key: the same thread id under
/// another profile is another session.
pub const PROFILE_LABEL: &str = "provider_profile";

/// How long a session known by its key alone counts as present after its
/// last contact. An open conversation can sit idle for hours, so passing
/// this only stops counting it as somebody working now: its record, queue,
/// leases and channels stay until it ends in fact or is retired.
pub const SESSION_PRESENCE: chrono::Duration = chrono::Duration::hours(8);

/// A provider session's key: its runtime, the profile it belongs to, and
/// the provider's own id for it (Claude's session, Codex's root thread).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionKey {
    pub runtime: String,
    pub profile: Option<String>,
    pub session: String,
}

/// The last contact of a session known by its key alone: which adapter
/// made it, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContact {
    pub adapter: crate::AdapterKind,
    pub observed_at: DateTime<Utc>,
}

/// A conversation named by the provider's own thread id, and the agent
/// whose conversation it is when the daemon has a record keyed by it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadRef {
    pub thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
}

/// Where what the provider says of a thread was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadSource {
    /// The first record of the thread's rollout file.
    #[default]
    Rollout,
    /// Codex's shared app-server, read for the thread.
    CodexServer,
}

/// What the provider itself says of an agent's conversation. A Codex
/// thread spawned by another carries the role the spawning agent gave it
/// (`agent_role`), a nickname and its parent thread; a root thread has
/// none of these, and its record still says it was read. These are the
/// provider's words about its own threads, apart from the roles the
/// person gives agents in AgentDocker (the `role` label).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderThread {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadRef>,
    #[serde(default)]
    pub source: ThreadSource,
}

impl ProviderThread {
    /// This, with what `later` adds: a role, nickname or parent this
    /// lacks, and a parent's agent once one is known. What this already
    /// says stands, and a reading that adds nothing leaves it as it is,
    /// its source included; otherwise the source is the later reading's.
    pub fn merged(&self, later: &ProviderThread) -> ProviderThread {
        let parent = match (&self.parent, &later.parent) {
            (Some(mine), Some(theirs)) if mine.thread == theirs.thread => Some(ThreadRef {
                thread: mine.thread.clone(),
                agent: mine.agent.clone().or_else(|| theirs.agent.clone()),
            }),
            (Some(mine), _) => Some(mine.clone()),
            (None, theirs) => theirs.clone(),
        };
        let merged = ProviderThread {
            role: self.role.clone().or_else(|| later.role.clone()),
            nickname: self.nickname.clone().or_else(|| later.nickname.clone()),
            parent,
            source: self.source,
        };
        if merged == *self {
            return merged;
        }
        ProviderThread {
            source: later.source,
            ..merged
        }
    }
}

impl AgentRecord {
    /// A browser agent the remote connector registered: labelled
    /// `connector=true`, external and without a process here.
    pub fn via_connector(&self) -> bool {
        !self.managed
            && self.pid.is_none()
            && self
                .spec
                .labels
                .get(CONNECTOR_LABEL)
                .is_some_and(|value| value == "true")
    }

    /// A live connector agent nothing has been heard from for longer than
    /// [`CONNECTOR_PRESENCE`]: still registered (its grant stands, messages
    /// wait for it, and its next request makes it connected again), but not
    /// a session anybody is working in now. `now` is the caller's clock.
    pub fn connector_absent(&self, now: DateTime<Utc>) -> bool {
        self.status.is_live()
            && self.via_connector()
            && now.signed_duration_since(self.last_seen) > CONNECTOR_PRESENCE
    }

    /// Whether the agent counts as present now: live, and, for a connector
    /// agent, heard from within [`CONNECTOR_PRESENCE`], and for a session
    /// known by its key alone within [`SESSION_PRESENCE`]. Counts of live
    /// agents count these; [`AgentStatus::is_live`] still says whether the
    /// record has ended.
    pub fn is_present(&self, now: DateTime<Utc>) -> bool {
        self.status.is_live() && !self.connector_absent(now) && !self.session_absent(now)
    }

    /// This session's key, when it names its provider session.
    pub fn session_key(&self) -> Option<SessionKey> {
        let session = self
            .spec
            .labels
            .get("session_id")
            .filter(|id| !id.is_empty())?;
        Some(SessionKey {
            runtime: self.spec.runtime.clone(),
            profile: self.spec.labels.get(PROFILE_LABEL).cloned(),
            session: session.clone(),
        })
    }

    /// A session known by its key alone: no process here and nothing
    /// supervising it, kept by its contact. Not a connector agent.
    pub fn keyed_only(&self) -> bool {
        !self.managed
            && self.pid.is_none()
            && !self.via_connector()
            && self.session_contact.is_some()
            && self.session_key().is_some()
    }

    /// A live session known by its key alone that nothing has been heard
    /// from for longer than [`SESSION_PRESENCE`]: still registered, its
    /// messages waiting, but nobody is working in it now.
    pub fn session_absent(&self, now: DateTime<Utc>) -> bool {
        self.status.is_live()
            && self.keyed_only()
            && self.session_contact.as_ref().is_some_and(|contact| {
                now.signed_duration_since(contact.observed_at) > SESSION_PRESENCE
            })
    }

    /// The role this agent holds, when it has one.
    /// The roles this agent holds, as its label lists them.
    pub fn roles(&self) -> Vec<&str> {
        self.spec
            .labels
            .get(ROLE_LABEL)
            .map(|label| {
                label
                    .split(',')
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn holds_role(&self, role: &str) -> bool {
        self.roles().contains(&role)
    }

    /// Whether the person launched it through AgentDocker, as its
    /// [`LAUNCHED_BY_LABEL`] says.
    pub fn launched_by_person(&self) -> bool {
        self.spec
            .labels
            .get(LAUNCHED_BY_LABEL)
            .is_some_and(|by| by == crate::HUMAN)
    }

    /// The person's: their own record, or an agent they launched. A card
    /// held by one of these is in the person's `mine`.
    pub fn persons(&self) -> bool {
        self.spec.runtime == crate::HUMAN_RUNTIME || self.launched_by_person()
    }

    /// Launched by the daemon from `spec` (managed, in a pane it opened, in
    /// a container): its next run is launched from the same `spec`, so what
    /// is true of one run alone is not written there.
    pub fn launched_from_spec(&self) -> bool {
        self.managed || self.spec.in_pane || self.container.is_some()
    }

    /// A session that registered itself whose starter the daemon may still
    /// find from its process's parents: live, not the person, not launched
    /// by the daemon (managed, in a pane it opened, in a container), not a
    /// connector agent, with a process whose birth was recorded, and nothing
    /// said yet of who launched it — what is said once stays.
    pub fn starter_traceable(&self) -> bool {
        self.status.is_live()
            && self.spec.runtime != crate::HUMAN_RUNTIME
            && !self.launched_from_spec()
            && !self.via_connector()
            && self.pid.is_some()
            && self.process_started_at.is_some()
            && !self.spec.labels.contains_key(LAUNCHED_BY_LABEL)
    }

    /// Whether this record's name was generated by an adapter rather than
    /// chosen. Newer registrations say so with a label; older ones are
    /// recognised only by the exact form an adapter produces from this
    /// record's own pid or session id, never by how the name looks.
    pub fn name_is_generated(&self) -> bool {
        match self.spec.labels.get(NAME_LABEL).map(String::as_str) {
            Some(GENERATED_NAME | TOOL_NAME) => return true,
            Some(CHOSEN_NAME) => return false,
            _ => {}
        }
        let name = self.spec.name.as_str();
        if let Some(pid) = self.pid
            && name == format!("{}-{pid}", self.spec.runtime)
        {
            return true;
        }
        if self.spec.runtime == "claude-code"
            && let Some(session) = self.spec.labels.get("session_id")
        {
            let end = session
                .char_indices()
                .nth(8)
                .map_or(session.len(), |(i, _)| i);
            if name == format!("claude-{}", &session[..end]) {
                return true;
            }
        }
        name == format!(
            "agent-{}",
            self.id.as_str().chars().take(6).collect::<String>()
        )
    }

    /// A stop is under way for its current run, as `agent_stopping` says:
    /// the record is `stopping`, and goes on saying a stop was asked once
    /// the agent has exited, whatever it exited with. This alone is the
    /// daemon's own stop (its shutdown, a leader it found gone): nothing
    /// is owed to the run beyond the daemon that made it.
    pub fn mark_stopping(&mut self) {
        self.status = AgentStatus::Stopping;
        self.stop_requested = Some(true);
    }

    /// A person or an agent asked its current run to stop, this hard:
    /// marked as [`AgentRecord::mark_stopping`] marks it, and the strength
    /// kept, only ever raised. A gentler request after a kill leaves the
    /// kill standing.
    pub fn ask_stop(&mut self, intent: StopIntent) {
        self.mark_stopping();
        self.stop_intent = Some(self.stop_intent.map_or(intent, |asked| asked.max(intent)));
    }

    /// The stop its current run is owed while it has not ended: what was
    /// asked of it, at the strength asked, to be sent to whatever holds
    /// its process, again after a daemon restart or a lost connection.
    /// Nothing is owed by a run nobody asked to stop, by one a daemon
    /// stopped on its own account, or by one whose mark is unknown.
    pub fn stop_owed(&self) -> Option<StopIntent> {
        (self.status.is_live() && self.stopped_on_request())
            .then_some(self.stop_intent)
            .flatten()
    }

    /// A run begins under this id. Whatever stop was asked of the run
    /// before, and however it ended, belongs to that run, not to this one.
    /// Its provider and model are `spec`'s, which a launch runs from; a run
    /// that is not launched from `spec` states its own
    /// ([`AgentRecord::state_model`]).
    pub fn begin_run(&mut self) {
        self.terminal_reconnect = false;
        self.awaiting_codex_input = false;
        self.stop_requested = Some(false);
        self.stop_intent = None;
        self.ending = None;
        self.model_of_run = true;
        self.reported_model = None;
        self.pty_channel = None;
        self.missed_delivery = None;
        self.offered_input = None;
    }

    /// Its current run states this provider and model, replacing both: one
    /// left unstated is none, never an earlier run's.
    pub fn state_model(&mut self, provider: Option<String>, model: Option<String>) {
        self.spec.provider = provider;
        self.spec.model = model;
        self.model_of_run = true;
        self.reported_model = None;
    }

    /// The provider and model of `run`, a fresh run folded into this
    /// record, as that run's record has them.
    pub fn take_model(&mut self, run: &AgentRecord) {
        self.spec.provider = run.spec.provider.clone();
        self.spec.model = run.spec.model.clone();
        self.model_of_run = run.model_of_run;
        self.reported_model = run.reported_model.clone();
    }

    /// Keep `report`, a model its provider's hook named for a root turn,
    /// when it is of this record's own session (`session_id`) and process
    /// generation (`process_started_at`; a record known by its key alone
    /// has none) and newer, by the hook's clock, than the one kept for
    /// that session. `Ok(false)` leaves the kept one: an older or equal
    /// report, which hooks racing within one prompt can give. Its model
    /// and turn are bounded labels. After the clock steps back, reports
    /// are passed over until it passes the kept one again.
    pub fn take_report(
        &mut self,
        report: crate::evidence::ReportedModel,
        generation: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<bool, ReportRefusal> {
        if !crate::model_choice::plain_choice(&report.model) {
            return Err(ReportRefusal::Invalid("a model is one word"));
        }
        if report.turn.is_empty()
            || report.turn.len() > 128
            || !report
                .turn
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        {
            return Err(ReportRefusal::Invalid("a turn is one bounded label"));
        }
        if report.observed_at > now {
            return Err(ReportRefusal::Invalid("a report from the future"));
        }
        if crate::identity::resumed_session_id(self) != Some(report.session.as_str()) {
            return Err(ReportRefusal::OtherSession);
        }
        if self.process_started_at != generation {
            return Err(ReportRefusal::OtherProcess);
        }
        if self.reported_model.as_ref().is_some_and(|kept| {
            kept.session == report.session && kept.observed_at >= report.observed_at
        }) {
            return Ok(false);
        }
        self.reported_model = Some(report);
        Ok(true)
    }

    /// The active model for `session` (the conversation being resumed or
    /// inspected): the reported model when its report names `session`,
    /// otherwise the model named at launch (`spec.model`), and `None` when
    /// neither is known. Unvalidated values are rejected (`plain_choice`).
    pub fn effective_model_for(&self, session: &str) -> Option<&str> {
        if !session.is_empty()
            && let Some(reported) = self.reported_model.as_ref()
            && reported.session == session
            && crate::model_choice::plain_choice(&reported.model)
        {
            return Some(reported.model.as_str());
        }
        self.spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && crate::model_choice::plain_choice(model))
    }

    /// Any raw non-empty model string recorded for `session` (its report for
    /// `session` or its launch `spec.model`) that failed `plain_choice`, used
    /// only so reconnect can surface a one-time notice instead of silently
    /// ignoring an unmappable value when `effective_model_for(session)` is `None`.
    pub fn unvalidated_model_for(&self, session: &str) -> Option<&str> {
        if !session.is_empty()
            && let Some(reported) = self.reported_model.as_ref()
            && reported.session == session
        {
            let trimmed = reported.model.trim();
            if !trimmed.is_empty() && !crate::model_choice::plain_choice(trimmed) {
                return Some(trimmed);
            }
        }
        self.spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && !crate::model_choice::plain_choice(model))
    }

    /// The model this session is running, shared by `ps`, the app's Agents
    /// view, and reconnect: the current conversation's reported model when one
    /// is known, the model named at launch when none has been reported, and
    /// `None` only when neither is known. An earlier conversation's report is
    /// ignored, unvalidated values are rejected (`plain_choice`), and when
    /// both are present the reported model wins.
    pub fn effective_model(&self) -> Option<&str> {
        if let Some(session) = crate::identity::resumed_session_id(self) {
            return self.effective_model_for(session);
        }
        self.spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && crate::model_choice::plain_choice(model))
    }

    /// The stop of `run`, a fresh run folded into this record, as that
    /// run's record has it: whether one was asked of it, and how hard.
    /// What was asked of the run this record held before is not the new
    /// one's, the strength least of all: a kill kept from the last run
    /// would make the next plain stop a kill.
    pub fn take_stop(&mut self, run: &AgentRecord) {
        self.stop_requested = run.stop_requested;
        self.stop_intent = run.stop_intent;
    }

    /// Its current run ends in `status`, with the evidence of how, or
    /// none: every write of an ending status goes through here, so an
    /// ending from an earlier run is never left beside a later one. When
    /// it ended (`finished_at`) is the caller's, as before.
    pub fn end_run(&mut self, status: AgentStatus, ending: Option<RunEnd>) {
        self.status = status;
        self.awaiting_codex_input = false;
        self.ending = ending;
    }

    /// What a reader says of a restart policy a stop cleared: only while
    /// `spec.restart` is still the `No` the stop wrote. Once a policy is
    /// set again, the earlier clearing is history and is not said.
    pub fn restart_cleared_words(&self) -> Option<String> {
        let previous = self.restart_before_stop?;
        self.spec
            .restart
            .is_no()
            .then(|| format!("restart cleared by a stop (was {})", previous.describe()))
    }

    /// What its status says, or, for a run that exited with evidence of
    /// how, that: `ended by signal 15` rather than `exited (code
    /// unknown)`. A live record says its status, whatever an earlier run
    /// left, and a failure keeps its own reason.
    pub fn ended_words(&self) -> String {
        match (self.ending, &self.status) {
            (Some(end @ RunEnd::OwnerLost { .. }), AgentStatus::Failed { .. }) => end.words(),
            (Some(ending), AgentStatus::Exited { .. }) if ending != RunEnd::Unknown => {
                ending.words()
            }
            _ => self.status.to_string(),
        }
    }

    /// Whether a stop is known to have been asked of its current run —
    /// once it has ended, whether that ending followed a stop request.
    pub fn stopped_on_request(&self) -> bool {
        self.stop_requested == Some(true)
    }

    pub fn new(spec: AgentSpec, managed: bool, now: DateTime<Utc>) -> Self {
        Self {
            id: AgentId::generate(),
            spec,
            status: AgentStatus::Created,
            session: None,
            terminal: None,
            restarts: 0,
            stop_requested: Some(false),
            stop_intent: None,
            ending: None,
            model_of_run: true,
            reported_model: None,
            restart_before_stop: None,
            host: "local".to_owned(),
            pid: None,
            process_started_at: None,
            process_group: None,
            managed,
            terminal_reconnect: false,
            container: None,
            owner: None,
            project: None,
            vcs: None,
            created_at: now,
            started_at: None,
            finished_at: None,
            last_seen: now,
            reported_activity: None,
            first_hand_at: None,
            input_delivery: None,
            provider_availability: None,
            adapter_contacts: Default::default(),
            queue_read: None,
            session_contact: None,
            input_binding: None,
            retired_codex_input: None,
            awaiting_codex_input: false,
            legacy_offers: Default::default(),
            judged: None,
            team: None,
            thread: None,
            standby: None,
            conversation: None,
            trust_worktree: false,
            pty_channel: None,
            missed_delivery: None,
            offered_input: None,
            controller_release_missing: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An exit with no recorded code says only that: the process may have
    /// been found gone without anyone seeing it end, and a missing code
    /// names no cause. A recorded code is shown as it is, zero included.
    #[test]
    fn an_exit_without_a_recorded_code_claims_no_cause() {
        let shown = |code| AgentStatus::Exited { code }.to_string();
        assert_eq!(shown(None), "exited (code unknown)");
        assert_eq!(shown(Some(0)), "exited (0)");
        assert_eq!(shown(Some(137)), "exited (137)");
    }

    /// How a run ended is kept beside its status only where proved: in
    /// storage as a tagged value, none from a record written without it,
    /// an unknown kind read as `Unknown`. It goes with the run: a run that
    /// begins clears it, a later ending replaces it, and a reader says it
    /// only for an exit, never for a live record or in a failure's place.
    #[test]
    fn a_runs_ending_is_said_only_where_it_was_proved() {
        let mut record = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        assert_eq!(record.ending, None);
        for (ending, kind, words) in [
            (
                RunEnd::Signal { signal: 15 },
                "signal",
                "ended by signal 15",
            ),
            (RunEnd::FoundGone, "found_gone", "ended, found gone"),
            (RunEnd::NeverStarted, "never_started", "never started"),
            (RunEnd::Deregistered, "deregistered", "deregistered"),
        ] {
            record.end_run(AgentStatus::Exited { code: None }, Some(ending));
            assert_eq!(record.ended_words(), words);
            let stored = serde_json::to_value(&record).unwrap();
            assert_eq!(stored["ending"]["kind"], kind);
            let back: AgentRecord = serde_json::from_value(stored).unwrap();
            assert_eq!(back, record);
        }
        let stored = serde_json::to_value(&record).unwrap();
        let mut newer = stored.clone();
        newer["ending"] = serde_json::json!({"kind": "a_newer_ending"});
        let newer: AgentRecord = serde_json::from_value(newer).unwrap();
        assert_eq!(newer.ending, Some(RunEnd::Unknown));
        assert_eq!(newer.ended_words(), "exited (code unknown)");
        let mut older = stored;
        older.as_object_mut().unwrap().remove("ending");
        let older: AgentRecord = serde_json::from_value(older).unwrap();
        assert_eq!(older.ending, None);
        assert_eq!(
            older.ended_words(),
            "exited (code unknown)",
            "never a signal"
        );

        // Deregistered beside the code it has always written.
        record.end_run(
            AgentStatus::Exited { code: Some(0) },
            Some(RunEnd::Deregistered),
        );
        assert_eq!(record.ended_words(), "deregistered");
        // A failure keeps its reason, whatever else is known.
        record.end_run(
            AgentStatus::Failed {
                reason: "could not be executed".into(),
            },
            Some(RunEnd::NeverStarted),
        );
        assert_eq!(record.ended_words(), "failed: could not be executed");
        // A later ending without evidence replaces the earlier one.
        record.end_run(
            AgentStatus::Exited { code: None },
            Some(RunEnd::Signal { signal: 9 }),
        );
        record.end_run(AgentStatus::Exited { code: Some(1) }, None);
        assert_eq!(record.ending, None);
        assert_eq!(record.ended_words(), "exited (1)");
        // A run that begins carries no ending of the last, and a live
        // record says its status whatever was left.
        record.end_run(
            AgentStatus::Exited { code: None },
            Some(RunEnd::Signal { signal: 9 }),
        );
        record.begin_run();
        assert_eq!(record.ending, None);
        let mut live = record.clone();
        live.ending = Some(RunEnd::Signal { signal: 9 });
        live.status = AgentStatus::Running;
        assert_eq!(live.ended_words(), "running");
    }

    /// A provider and model are a run's own where the record says so: an
    /// older record does not, through storage, until its next run begins.
    #[test]
    fn a_model_is_its_run_s_where_the_record_says_so() {
        let new = AgentRecord::new(AgentSpec::default(), false, chrono::Utc::now());
        assert!(new.model_of_run, "a new run");
        let mut older = serde_json::to_value(&new).unwrap();
        assert_eq!(older["model_of_run"], true);
        older.as_object_mut().unwrap().remove("model_of_run");
        let mut older: AgentRecord = serde_json::from_value(older).unwrap();
        assert!(!older.model_of_run, "an older record does not say");
        assert!(
            serde_json::to_value(&older)
                .unwrap()
                .get("model_of_run")
                .is_none(),
            "nor once it is written again"
        );
        older.begin_run();
        assert!(older.model_of_run);
        // A run's own statement replaces both, one left unstated too; and
        // what a fresh run's record says of it comes with it.
        older.spec.provider = Some("provider-a".into());
        older.spec.model = Some("model-a".into());
        older.state_model(None, Some("model-b".into()));
        assert_eq!(older.spec.provider, None);
        assert_eq!(older.spec.model.as_deref(), Some("model-b"));
        let mut unsaid = new;
        unsaid.model_of_run = false;
        older.take_model(&unsaid);
        assert_eq!((&older.spec.provider, &older.spec.model), (&None, &None));
        assert!(!older.model_of_run);
    }

    /// A stop that was asked for keeps the strength it was asked with. A
    /// stronger request raises it and a gentler one after it changes
    /// nothing; it is owed for as long as the run has not ended; a new
    /// run under the same id owes none. A stop the daemon made on its own
    /// account (its shutdown) is marked and owes nothing, and neither
    /// does one marked by a daemon that kept no strength.
    #[test]
    fn a_stop_keeps_its_strength_and_is_only_ever_raised() {
        let mut record = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        record.status = AgentStatus::Running;
        assert_eq!(record.stop_owed(), None, "nobody asked");
        assert!(
            serde_json::to_value(&record)
                .unwrap()
                .get("stop_intent")
                .is_none(),
            "nothing is stored of a stop nobody asked for"
        );
        // The daemon's own stop: marked, and nothing owed after it.
        record.mark_stopping();
        assert!(record.stopped_on_request());
        assert_eq!(record.stop_owed(), None);
        record.ask_stop(StopIntent::Graceful);
        assert_eq!(record.stop_owed(), Some(StopIntent::Graceful));
        record.ask_stop(StopIntent::Kill);
        assert_eq!(record.stop_owed(), Some(StopIntent::Kill));
        // Neither a gentler request nor the daemon's own takes it back.
        record.mark_stopping();
        record.ask_stop(StopIntent::Graceful);
        assert_eq!(
            record.stop_owed(),
            Some(StopIntent::Kill),
            "a gentler request does not take a kill back"
        );
        assert!(StopIntent::of(true).force() && !StopIntent::of(false).force());

        // Through storage, as a JSON blob.
        let stored = serde_json::to_value(&record).unwrap();
        assert_eq!(stored["stop_intent"], "kill");
        let back: AgentRecord = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(back, record);

        // A daemon that kept the mark and no strength wrote it last.
        let mut older = stored;
        older.as_object_mut().unwrap().remove("stop_intent");
        let older: AgentRecord = serde_json::from_value(older).unwrap();
        assert!(older.stopped_on_request());
        assert_eq!(older.stop_owed(), None);

        // Once the run has ended nothing is owed, and the record still
        // says what was asked of it.
        record.status = AgentStatus::Exited { code: None };
        assert_eq!(record.stop_owed(), None);
        assert_eq!(record.stop_intent, Some(StopIntent::Kill));

        // The next run under this id owes nothing of the last one's.
        record.begin_run();
        record.status = AgentStatus::Running;
        assert_eq!(record.stop_intent, None);
        assert_eq!(record.stop_owed(), None);
        record.ask_stop(StopIntent::Graceful);
        assert_eq!(record.stop_owed(), Some(StopIntent::Graceful));

        // A mark that is unknown owes nothing.
        record.stop_requested = None;
        assert_eq!(record.stop_owed(), None);

        // A fresh run folded into a record whose last run was killed
        // brings its own stop, which is none: the next plain stop is a
        // plain stop.
        let mut killed = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        killed.status = AgentStatus::Running;
        killed.ask_stop(StopIntent::Kill);
        killed.status = AgentStatus::Exited { code: None };
        let fresh = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        killed.take_stop(&fresh);
        killed.status = AgentStatus::Running;
        assert_eq!(
            (killed.stop_requested, killed.stop_intent),
            (Some(false), None)
        );
        killed.ask_stop(StopIntent::Graceful);
        assert_eq!(killed.stop_owed(), Some(StopIntent::Graceful));
        // And one that was itself asked to stop keeps what was asked.
        let mut asked = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        asked.status = AgentStatus::Running;
        asked.ask_stop(StopIntent::Kill);
        let mut taking = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        taking.take_stop(&asked);
        assert_eq!(
            (taking.stop_requested, taking.stop_intent),
            (Some(true), Some(StopIntent::Kill))
        );
    }

    /// A stop is marked on the run it was asked of, outlives the exit,
    /// and is not the next run's; a record written without the mark reads
    /// as unknown, never as "no stop".
    #[test]
    fn a_stop_is_marked_on_its_run_and_an_older_record_is_unknown() {
        let mut record = AgentRecord::new(AgentSpec::default(), true, chrono::Utc::now());
        assert_eq!(record.stop_requested, Some(false), "a new run");
        record.status = AgentStatus::Running;
        record.mark_stopping();
        assert_eq!(record.status, AgentStatus::Stopping);
        record.status = AgentStatus::Exited { code: Some(0) };
        assert!(record.stopped_on_request(), "kept once it has exited");

        // Through storage, as a JSON blob.
        let stored = serde_json::to_value(&record).unwrap();
        assert_eq!(stored["stop_requested"], true);
        let back: AgentRecord = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(back, record);

        // A run that begins under the same id carries no stop of the last.
        record.begin_run();
        assert_eq!(record.stop_requested, Some(false));
        assert!(!record.stopped_on_request());
        assert_eq!(
            serde_json::to_value(&record).unwrap()["stop_requested"],
            false
        );

        // A record from a daemon that did not keep the mark.
        let mut older = stored;
        older.as_object_mut().unwrap().remove("stop_requested");
        let older: AgentRecord = serde_json::from_value(older).unwrap();
        assert_eq!(older.stop_requested, None);
        assert!(!older.stopped_on_request());
        assert!(
            serde_json::to_value(&older)
                .unwrap()
                .get("stop_requested")
                .is_none(),
            "and unknown stays unknown when it is written again"
        );
    }

    #[test]
    fn an_agents_roles_are_kept_sorted_once_each_in_its_label() {
        assert_eq!(
            join_roles(["tester", "reviewer", " tester "]).as_deref(),
            Some("reviewer,tester")
        );
        assert_eq!(join_roles([""; 0]), None);
        let mut record = AgentRecord::new(AgentSpec::default(), false, chrono::Utc::now());
        assert!(record.roles().is_empty());
        record
            .spec
            .labels
            .insert(ROLE_LABEL.into(), "reviewer, tester".into());
        assert_eq!(record.roles(), ["reviewer", "tester"]);
        assert!(record.holds_role("tester") && !record.holds_role("test"));
    }

    /// The person's are their own record and the agents the label says they
    /// launched; nothing else is guessed at.
    #[test]
    fn the_persons_are_their_record_and_the_agents_they_launched() {
        let record = |runtime: &str, launcher: Option<&str>| {
            let mut record = AgentRecord::new(
                AgentSpec {
                    runtime: runtime.into(),
                    ..AgentSpec::default()
                },
                true,
                chrono::Utc::now(),
            );
            if let Some(by) = launcher {
                record
                    .spec
                    .labels
                    .insert(LAUNCHED_BY_LABEL.into(), by.into());
            }
            record
        };
        assert!(record(crate::HUMAN_RUNTIME, None).persons(), "the person");
        assert!(record("codex", Some(crate::HUMAN)).launched_by_person());
        assert!(record("codex", Some(crate::HUMAN)).persons(), "launched");
        assert!(!record("codex", None).persons(), "nobody said");
        assert!(
            !record("codex", Some("a1b2c3")).persons(),
            "launched by somebody else"
        );
    }

    /// Only a live, self-registered session with a process of known birth,
    /// whose starter nothing has said, is traced: never a pidless or
    /// connector record, a daemon launch, the person, or one already said.
    #[test]
    fn a_starter_is_traced_only_for_a_registered_session_with_a_known_process() {
        let session = || {
            let mut record = AgentRecord::new(
                AgentSpec {
                    runtime: "claude-code".into(),
                    ..AgentSpec::default()
                },
                false,
                chrono::Utc::now(),
            );
            record.status = AgentStatus::Running;
            record.pid = Some(4242);
            record.process_started_at = Some(chrono::Utc::now());
            record
        };
        assert!(session().starter_traceable());
        let mut pidless = session();
        pidless.pid = None;
        let mut unborn = session();
        unborn.process_started_at = None;
        let mut connector = session();
        connector.pid = None;
        connector
            .spec
            .labels
            .insert(CONNECTOR_LABEL.into(), "true".into());
        let mut managed = session();
        managed.managed = true;
        let mut paned = session();
        paned.spec.in_pane = true;
        let mut contained = session();
        contained.container = Some(crate::container::fixture());
        let mut person = session();
        person.spec.runtime = crate::HUMAN_RUNTIME.into();
        let mut said = session();
        said.spec
            .labels
            .insert(LAUNCHED_BY_LABEL.into(), crate::HUMAN.into());
        let mut by_agent = session();
        by_agent
            .spec
            .labels
            .insert(LAUNCHED_BY_LABEL.into(), LAUNCHED_BY_AGENT.into());
        let mut unknown = session();
        unknown
            .spec
            .labels
            .insert(LAUNCHED_BY_LABEL.into(), LAUNCHED_BY_UNKNOWN.into());
        let mut ended = session();
        ended.status = AgentStatus::Exited { code: Some(0) };
        for (record, why) in [
            (pidless, "no process"),
            (unborn, "no recorded birth"),
            (connector, "a connector agent"),
            (managed, "the daemon's launch"),
            (paned, "a pane the daemon opened"),
            (contained, "a container the daemon runs"),
            (person, "the person"),
            (said, "already said"),
            (by_agent, "said to be an agent's"),
            (unknown, "said to be unknowable"),
            (ended, "ended"),
        ] {
            assert!(!record.starter_traceable(), "{why}");
        }
    }

    #[test]
    fn a_record_the_daemon_launched_runs_from_its_spec() {
        let plain = AgentRecord::new(AgentSpec::default(), false, chrono::Utc::now());
        assert!(!plain.launched_from_spec(), "one that registered itself");
        let mut managed = plain.clone();
        managed.managed = true;
        let mut paned = plain.clone();
        paned.spec.in_pane = true;
        let mut contained = plain.clone();
        contained.container = Some(crate::container::fixture());
        for (record, why) in [
            (managed, "managed"),
            (paned, "in a pane"),
            (contained, "in a container"),
        ] {
            assert!(record.launched_from_spec(), "{why}");
        }
    }

    /// A hook's report of a turn's model is kept for the record's own
    /// session and process, only when newer by the hook's clock, and for
    /// the current run alone.
    #[test]
    fn a_reported_model_is_its_session_s_latest_and_its_run_s_alone() {
        use crate::evidence::{ReportSource, ReportedModel};
        let born = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let at = |seconds: i64| born + chrono::Duration::seconds(seconds);
        let now = at(100);
        let mut record = AgentRecord::new(
            AgentSpec {
                runtime: "codex".into(),
                labels: [("session_id".to_owned(), "s1".to_owned())].into(),
                ..AgentSpec::default()
            },
            false,
            born,
        );
        record.process_started_at = Some(born);
        let report = |model: &str, session: &str, seconds: i64| ReportedModel {
            model: model.into(),
            session: session.into(),
            turn: format!("turn-{seconds}"),
            observed_at: at(seconds),
            source: ReportSource::CodexHook,
        };
        assert_eq!(
            record.take_report(report("gpt-6", "s1", 10), Some(born), now),
            Ok(true)
        );
        assert_eq!(record.reported_model.as_ref().unwrap().model, "gpt-6");
        for (older, why) in [
            (report("o9", "s1", 10), "equal"),
            (report("o9", "s1", 9), "older"),
        ] {
            assert_eq!(
                record.take_report(older, Some(born), now),
                Ok(false),
                "{why}"
            );
            assert_eq!(
                record.reported_model.as_ref().unwrap().model,
                "gpt-6",
                "{why}: kept"
            );
        }
        assert_eq!(
            record.take_report(report("o9", "s1", 11), Some(born), now),
            Ok(true)
        );
        assert_eq!(record.reported_model.as_ref().unwrap().model, "o9");
        assert_eq!(
            record.take_report(report("x", "s2", 50), Some(born), now),
            Err(ReportRefusal::OtherSession)
        );
        assert_eq!(
            record.take_report(report("x", "s1", 50), Some(at(1)), now),
            Err(ReportRefusal::OtherProcess),
            "an earlier or later process of the same session"
        );
        assert_eq!(
            record.take_report(report("x", "s1", 50), None, now),
            Err(ReportRefusal::OtherProcess)
        );
        assert!(
            matches!(
                record.take_report(report("x", "s1", 101), Some(born), now),
                Err(ReportRefusal::Invalid(_))
            ),
            "from the future"
        );
        for bad in ["", "two words", "--flag", &"m".repeat(65)] {
            assert!(
                matches!(
                    record.take_report(report(bad, "s1", 50), Some(born), now),
                    Err(ReportRefusal::Invalid(_))
                ),
                "model {bad:?}"
            );
        }
        let mut odd_turn = report("x", "s1", 50);
        odd_turn.turn = "a turn".into();
        assert!(matches!(
            record.take_report(odd_turn, Some(born), now),
            Err(ReportRefusal::Invalid(_))
        ));
        assert_eq!(
            record.reported_model.as_ref().unwrap().model,
            "o9",
            "nothing refused changed it"
        );

        // Run-scoped: carried with a fresh run folded in, cleared when a
        // run begins or states its own.
        let mut canonical = AgentRecord::new(AgentSpec::default(), false, born);
        canonical.take_model(&record);
        assert_eq!(canonical.reported_model, record.reported_model);
        let mut began = record.clone();
        began.begin_run();
        assert_eq!(began.reported_model, None);
        let mut stated = record.clone();
        stated.state_model(None, Some("gpt-6".into()));
        assert_eq!(stated.reported_model, None);

        // Kept only while present: an older record reads none.
        let mut older = serde_json::to_value(&record).unwrap();
        assert!(older.get("reported_model").is_some());
        older.as_object_mut().unwrap().remove("reported_model");
        let older: AgentRecord = serde_json::from_value(older).unwrap();
        assert_eq!(older.reported_model, None);
        assert!(
            serde_json::to_value(&older)
                .unwrap()
                .get("reported_model")
                .is_none()
        );
    }

    #[test]
    fn effective_model_prefers_current_session_report_then_spec_model() {
        use crate::evidence::{ReportSource, ReportedModel};
        let born = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let make =
            |spec_model: Option<&str>, session: Option<&str>, reported: Option<(&str, &str)>| {
                let mut labels = BTreeMap::new();
                if let Some(s) = session {
                    labels.insert("session_id".to_owned(), s.to_owned());
                }
                let mut record = AgentRecord::new(
                    AgentSpec {
                        runtime: "claude-code".into(),
                        model: spec_model.map(str::to_owned),
                        labels,
                        ..AgentSpec::default()
                    },
                    false,
                    born,
                );
                record.reported_model = reported.map(|(s, m)| ReportedModel {
                    session: s.into(),
                    model: m.into(),
                    turn: "turn-1".into(),
                    observed_at: born,
                    source: ReportSource::ClaudeHook,
                });
                record
            };

        // 1. Reported model only.
        assert_eq!(
            make(None, Some("s1"), Some(("s1", "claude-opus-4-6"))).effective_model(),
            Some("claude-opus-4-6")
        );
        // 2. Launch spec model only (no report, or report from another conversation).
        assert_eq!(
            make(Some("opus"), Some("s1"), None).effective_model(),
            Some("opus")
        );
        assert_eq!(
            make(Some("opus"), Some("s2"), Some(("s1", "claude-sonnet-4-6"))).effective_model(),
            Some("opus")
        );
        // 3. Both set and differing: reported wins.
        assert_eq!(
            make(Some("opus"), Some("s1"), Some(("s1", "claude-opus-4-6"))).effective_model(),
            Some("claude-opus-4-6")
        );
        // 4. Neither known (including empty/whitespace spec, stale report, or
        // unvalidated launch spec values: control characters, >64 chars, leading '-').
        assert_eq!(make(None, Some("s1"), None).effective_model(), None);
        assert_eq!(make(Some("  "), Some("s1"), None).effective_model(), None);
        assert_eq!(
            make(None, Some("s2"), Some(("s1", "claude-sonnet-4-6"))).effective_model(),
            None
        );
        assert_eq!(
            make(Some("x\u{001b}[2J"), Some("s1"), None).effective_model(),
            None
        );
        let too_long = "a".repeat(65);
        assert_eq!(
            make(Some(&too_long), Some("s1"), None).effective_model(),
            None
        );
        assert_eq!(make(Some("-bad"), Some("s1"), None).effective_model(), None);

        // 5. Switched conversation (`record.conversation` set after /clear):
        //    report from the active conversation wins, while an older
        //    conversation's report never leaks onto the switched conversation.
        let mut switched = make(Some("launch-m"), Some("s1"), Some(("s2", "reported-s2")));
        switched.conversation = Some("s2".into());
        assert_eq!(switched.effective_model(), Some("reported-s2"));
        assert_eq!(switched.effective_model_for("s2"), Some("reported-s2"));
        assert_eq!(switched.effective_model_for("s1"), Some("launch-m"));
        let mut stale_after_clear = make(None, Some("s1"), Some(("s1", "reported-s1")));
        stale_after_clear.conversation = Some("s2".into());
        assert_eq!(stale_after_clear.effective_model(), None);
        assert_eq!(stale_after_clear.effective_model_for("s2"), None);
    }

    #[test]
    fn legacy_claude_names_do_not_replace_other_runtimes_chosen_names() {
        let now = chrono::DateTime::from_timestamp(1000, 0).unwrap();
        let mut record = AgentRecord::new(
            AgentSpec {
                name: "claude-12345678".into(),
                runtime: "custom-runtime".into(),
                ..Default::default()
            },
            false,
            now,
        );
        record
            .spec
            .labels
            .insert("session_id".into(), "12345678-rest".into());
        assert!(!record.name_is_generated());
        record.spec.runtime = "claude-code".into();
        assert!(record.name_is_generated());
        record.id = AgentId::from("ééééééé");
        record.spec.name = "chosen name".into();
        assert!(
            !record.name_is_generated(),
            "non-ASCII retained ids must not panic"
        );
    }

    #[test]
    fn short_id_is_twelve_chars() {
        let id = AgentId::generate();
        assert_eq!(id.short().len(), 12);
        assert!(id.as_str().starts_with(id.short()));
        assert_eq!(AgentId::from("abc").short(), "abc");
    }

    /// Twelve characters, not twelve bytes: a multi-byte id is cut on a
    /// character boundary, and one shorter than twelve comes back whole.
    #[test]
    fn short_counts_characters_not_bytes() {
        assert_eq!(short("ééééééééééééééé"), "éééééééééééé");
        assert_eq!(short("ééééééééééééééé").chars().count(), 12);
        assert_eq!(short("日本語の識別子です長い"), "日本語の識別子です長い");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(""), "");
        assert_eq!(short("0123456789abcdef"), "0123456789ab");
    }

    /// A session known by its key alone: its key is runtime, profile and
    /// the provider's id; it is present while heard from within
    /// SESSION_PRESENCE and, past it, absent but never ended.
    #[test]
    fn a_session_known_by_its_key_is_present_by_contact_and_never_ended_by_silence() {
        let at = chrono::DateTime::from_timestamp(1_000_000, 0).unwrap();
        let mut session = AgentRecord::new(
            AgentSpec {
                name: "codex-thread".into(),
                runtime: "codex".into(),
                labels: [
                    ("session_id".to_owned(), "thread-1".to_owned()),
                    (PROFILE_LABEL.to_owned(), "/home/p/.codex".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
            false,
            at,
        );
        session.status = AgentStatus::Running;
        assert_eq!(
            session.session_key(),
            Some(SessionKey {
                runtime: "codex".into(),
                profile: Some("/home/p/.codex".into()),
                session: "thread-1".into(),
            })
        );
        assert!(
            !session.keyed_only(),
            "no contact yet: not a keyed-only session"
        );
        session.session_contact = Some(SessionContact {
            adapter: crate::AdapterKind::Mcp,
            observed_at: at,
        });
        assert!(session.keyed_only());
        assert!(session.is_present(at + SESSION_PRESENCE));
        let later = at + SESSION_PRESENCE + chrono::Duration::seconds(1);
        assert!(session.session_absent(later) && !session.is_present(later));
        assert!(session.status.is_live(), "silence is not an end");
        // A process here, or a supervisor, is reckoned by that instead.
        let mut with_process = session.clone();
        with_process.pid = Some(42);
        assert!(!with_process.keyed_only() && with_process.is_present(later));
        // Stored without the field until there is a contact, and read back.
        let mut fresh = session.clone();
        fresh.session_contact = None;
        let stored = serde_json::to_value(&fresh).unwrap();
        assert!(stored.get("session_contact").is_none());
        assert_eq!(
            serde_json::from_value::<AgentRecord>(stored).unwrap(),
            fresh
        );
    }
    /// A browser agent the connector registered has no process to end it, so
    /// before this it counted as a live session for as long as its grant
    /// stood: weeks after anybody last used it. Its last tool call is the
    /// evidence; a call after the window makes it present again.
    #[test]
    fn a_connector_agent_is_present_only_while_it_is_heard_from() {
        let registered = chrono::DateTime::from_timestamp(1_000_000, 0).unwrap();
        let mut browser = AgentRecord::new(
            AgentSpec {
                name: "chatgpt-browser-ab12".into(),
                runtime: "chatgpt-browser".into(),
                labels: BTreeMap::from([
                    (CONNECTOR_LABEL.into(), "true".into()),
                    ("vendor".into(), "ChatGPT".into()),
                ]),
                ..Default::default()
            },
            false,
            registered,
        );
        browser.status = AgentStatus::Running;
        assert!(browser.via_connector());
        assert!(browser.is_present(registered));
        assert!(browser.is_present(registered + CONNECTOR_PRESENCE));
        let later = registered + CONNECTOR_PRESENCE + chrono::Duration::seconds(1);
        assert!(browser.connector_absent(later));
        assert!(!browser.is_present(later));
        assert!(
            browser.status.is_live(),
            "absent is not ended: the grant stands"
        );
        // Heard from again: present again.
        browser.last_seen = later;
        assert!(browser.is_present(later));
        // Only connector agents go quiet this way. A terminal session's
        // liveness is its process, however long it has been silent, and an
        // ended record is simply not present.
        let mut terminal = browser.clone();
        terminal.spec.labels.remove(CONNECTOR_LABEL);
        terminal.last_seen = registered;
        assert!(!terminal.connector_absent(later) && terminal.is_present(later));
        let mut with_process = browser.clone();
        with_process.last_seen = registered;
        with_process.pid = Some(42);
        assert!(with_process.is_present(later));
        let mut ended = browser.clone();
        ended.status = AgentStatus::Exited { code: None };
        assert!(!ended.is_present(registered) && !ended.connector_absent(later));
    }

    #[test]
    fn status_liveness() {
        assert!(AgentStatus::Created.is_live());
        assert!(AgentStatus::Running.is_live());
        assert!(!AgentStatus::Exited { code: Some(0) }.is_live());
        assert!(!AgentStatus::Failed { reason: "x".into() }.is_live());
    }

    #[test]
    fn status_serialises_with_state_tag() {
        let json = serde_json::to_string(&AgentStatus::Exited { code: Some(1) }).unwrap();
        assert_eq!(json, r#"{"state":"exited","code":1}"#);
    }

    #[test]
    fn legacy_agent_records_omit_container_identity() {
        let record = AgentRecord::new(AgentSpec::default(), true, Utc::now());
        let json = serde_json::to_value(&record).unwrap();
        assert!(json.get("container").is_none());
        let restored: AgentRecord = serde_json::from_value(json).unwrap();
        assert_eq!(restored, record);
        assert!(restored.container.is_none());
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    fn exited(code: i32) -> AgentStatus {
        AgentStatus::Exited { code: Some(code) }
    }

    #[test]
    fn policies_are_parsed_the_way_they_are_written() {
        assert_eq!(RestartPolicy::parse("no"), Some(RestartPolicy::No));
        assert_eq!(RestartPolicy::parse("never"), Some(RestartPolicy::No));
        assert_eq!(RestartPolicy::parse("always"), Some(RestartPolicy::Always));
        assert_eq!(
            RestartPolicy::parse("on-failure"),
            Some(RestartPolicy::OnFailure {
                max: DEFAULT_RESTART_LIMIT
            })
        );
        assert_eq!(
            RestartPolicy::parse(" on-failure:5 "),
            Some(RestartPolicy::OnFailure { max: 5 })
        );
        assert_eq!(RestartPolicy::parse("on-failure:x"), None);
        assert_eq!(RestartPolicy::parse("sometimes"), None);
        // And a policy round-trips through the text it prints.
        for text in ["no", "always", "on-failure:3", "on-failure:0"] {
            let parsed = RestartPolicy::parse(text).unwrap();
            assert_eq!(parsed.describe(), text);
        }
    }

    #[test]
    fn no_never_restarts_and_always_always_does() {
        let never = RestartPolicy::No;
        assert!(!never.restarts(&exited(0), 0));
        assert!(!never.restarts(&exited(1), 0));

        let always = RestartPolicy::Always;
        assert!(always.restarts(&exited(0), 0), "a clean exit too");
        assert!(always.restarts(&exited(1), 99), "and however many times");
    }

    #[test]
    fn on_failure_counts_and_only_counts_failures() {
        let policy = RestartPolicy::OnFailure { max: 2 };
        // A clean exit is the end of it, whatever the count.
        assert!(!policy.restarts(&exited(0), 0));
        // A failure restarts until the limit, then stops.
        assert!(policy.restarts(&exited(1), 0));
        assert!(policy.restarts(&exited(1), 1));
        assert!(!policy.restarts(&exited(1), 2), "the limit is a limit");
        // A signal leaves no code, and a spawn that never started is a
        // failure too — both are things worth retrying.
        assert!(policy.restarts(&AgentStatus::Exited { code: None }, 0));
        assert!(policy.restarts(
            &AgentStatus::Failed {
                reason: "no such file".into()
            },
            0
        ));
        // Zero retries means the policy is on but spent immediately.
        assert!(!RestartPolicy::OnFailure { max: 0 }.restarts(&exited(1), 0));
    }

    #[test]
    fn the_delay_backs_off_and_then_stops_growing() {
        assert_eq!(restart_delay(0), std::time::Duration::from_millis(200));
        assert_eq!(restart_delay(1), std::time::Duration::from_millis(400));
        assert_eq!(restart_delay(3), std::time::Duration::from_millis(1600));
        // Capped, so a command that always fails costs a restart every
        // half minute rather than a core.
        assert_eq!(restart_delay(20), std::time::Duration::from_secs(30));
        // And it never goes backwards.
        let mut last = std::time::Duration::ZERO;
        for n in 0..40 {
            let delay = restart_delay(n);
            assert!(delay >= last, "delay went backwards at {n}");
            last = delay;
        }
    }

    #[test]
    fn a_policy_that_is_off_is_left_out_of_the_wire() {
        let spec = AgentSpec::default();
        let json = serde_json::to_string(&spec).unwrap();
        assert!(!json.contains("restart"), "{json}");
        let with = AgentSpec {
            restart: RestartPolicy::Always,
            ..AgentSpec::default()
        };
        let json = serde_json::to_string(&with).unwrap();
        assert!(json.contains(r#""policy":"always""#), "{json}");
        assert_eq!(
            serde_json::from_str::<AgentSpec>(&json).unwrap().restart,
            RestartPolicy::Always
        );
    }

    #[test]
    fn launch_names_distinguish_the_tool_default_from_a_choice() {
        for (runtime, tool) in [
            ("claude-code", "claude"),
            ("codex", "codex"),
            ("antigravity", "agy"),
        ] {
            let default = LaunchName::for_start(runtime, None, None);
            assert_eq!(default.base, tool);
            assert!(default.generated);
            let role = LaunchName::for_start(runtime, Some("reviewer"), None);
            assert_eq!(role.base, "reviewer");
            assert!(!role.generated);
            let given = LaunchName::for_start(runtime, Some("reviewer"), Some(tool));
            assert_eq!(given.base, tool);
            assert!(!given.generated);
        }
        let name = "界".repeat(NAME_CHARS);
        let numbered = available_name(&name, |s| s == name || s.ends_with("-2"));
        assert_eq!(numbered, format!("{}-3", "界".repeat(NAME_CHARS - 2)));
        assert!(check_name(&numbered).is_ok());
    }

    #[test]
    fn a_chosen_name_is_short_printable_and_never_another_address() {
        for good in ["Release helper", "reviewer-2", "Codex · Otter", "é"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            " lead",
            "trail ",
            "a\nb",
            "project",
            "all",
            "user",
            "project:x",
            "topic:y",
            "role:reviewer",
        ] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name(&"x".repeat(NAME_CHARS)).is_ok());
        assert!(check_name(&"x".repeat(NAME_CHARS + 1)).is_err());
    }
}

#[cfg(test)]
mod standby_tests {
    use super::*;

    fn session(runtime: &str) -> AgentRecord {
        AgentRecord::new(
            AgentSpec {
                name: "lead".into(),
                runtime: runtime.into(),
                ..AgentSpec::default()
            },
            false,
            Utc::now(),
        )
    }

    /// The person arms a standby; an agent may shorten or end its own, and
    /// arm itself only where it was launched to stand by; another agent
    /// sets none; and none is longer than the turn-end hook has room for.
    #[test]
    fn the_person_arms_and_an_agent_only_shortens_or_ends_its_own() {
        let mut record = session("antigravity");
        let me = record.id.to_string();
        let now = Utc::now();
        let armed = standby_change(&record, crate::HUMAN, true, 600, now).unwrap();
        assert_eq!((armed.bound_secs, armed.launched), (600, false));
        record.standby = Some(armed);
        assert!(
            standby_change(&record, &me, false, 300, now).is_ok(),
            "shorter"
        );
        assert!(standby_change(&record, &me, false, 0, now).is_ok(), "off");
        assert!(
            standby_change(&record, &me, false, 900, now).is_err(),
            "longer"
        );
        assert!(
            standby_change(&record, "another", false, 0, now).is_err(),
            "another's"
        );
        assert!(standby_change(&record, crate::HUMAN, true, STANDBY_MAX_SECS + 1, now).is_err());
        record.standby.as_mut().unwrap().launched = true;
        record.standby.as_mut().unwrap().bound_secs = 0;
        let again = standby_change(&record, &me, false, STANDBY_MAX_SECS, now).unwrap();
        assert!(again.launched, "launched stays launched");
        const { assert!(STANDBY_WAIT_MAX_SECS < crate::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS) };
        const { assert!(STANDBY_KEEP_MIN_SECS < STANDBY_WAIT_MAX_SECS) };
    }

    /// Arming again during a wait keeps the session listening for the
    /// bound now set, from now: longer, and the wait in progress goes on to
    /// be carried; shorter, and the wait ends with it. With no wait in
    /// progress the next one begins a listening of the new bound.
    #[test]
    fn arming_again_during_a_wait_listens_for_the_new_bound_from_now() {
        let now = Utc::now();
        let minutes = chrono::Duration::minutes;
        let mut record = session("antigravity");
        let wait = StandingBy {
            since: now - minutes(18),
            until: now + minutes(41),
            pid: 40,
            born: now,
        };
        record.standby = Some(Standby {
            bound_secs: 3570,
            set_by: crate::HUMAN.into(),
            launched: false,
            standing_by: Some(wait.clone()),
            listening_until: Some(now + minutes(41)),
            ended: None,
        });
        let longer = standby_change(&record, crate::HUMAN, true, 8 * 3600, now).unwrap();
        assert_eq!(longer.standing_by, Some(wait.clone()), "the wait goes on");
        assert_eq!(longer.listening_until, Some(now + minutes(480)));
        record.standby = Some(longer);
        record.status = AgentStatus::Running;
        assert_eq!(
            standby_clock(&record, now).unwrap().words(now),
            "8h left",
            "what the person was just told"
        );
        let shorter = standby_change(&record, crate::HUMAN, true, 600, now).unwrap();
        assert_eq!(shorter.listening_until, Some(now + minutes(10)));
        assert_eq!(
            shorter.standing_by.map(|standing| standing.until),
            Some(now + minutes(10)),
            "the wait ends with the shorter listening"
        );
        let off = standby_change(&record, crate::HUMAN, true, 0, now).unwrap();
        assert_eq!((off.standing_by, off.listening_until), (None, None));
        // No wait in progress: what an earlier bound left is not kept.
        record.standby = Some(Standby {
            standing_by: None,
            ended: Some(StandbyEnded {
                at: now - minutes(1),
                reason: StandbyEnd::Bound,
            }),
            ..record.standby.clone().unwrap()
        });
        let idle = standby_change(&record, crate::HUMAN, true, 3600, now).unwrap();
        assert_eq!((idle.standing_by, idle.listening_until), (None, None));
    }

    /// The listening a new wait takes up: one in progress, or one whose
    /// last wait ran out a moment ago; never one nothing carried on, one
    /// that ended for another reason, or one that is over.
    #[test]
    fn a_wait_takes_up_only_a_listening_that_was_carried_to_it() {
        let now = Utc::now();
        let minutes = chrono::Duration::minutes;
        let left = |listening_until, ended: Option<(i64, StandbyEnd)>| Standby {
            bound_secs: 8 * 3600,
            set_by: crate::HUMAN.into(),
            launched: false,
            standing_by: None,
            listening_until,
            ended: ended.map(|(ago, reason)| StandbyEnded {
                at: now - minutes(ago),
                reason,
            }),
        };
        let later = Some(now + minutes(400));
        assert_eq!(left(later, None).listening_at(now), later, "in progress");
        assert_eq!(
            left(later, Some((1, StandbyEnd::Bound))).listening_at(now),
            later,
            "carried"
        );
        assert_eq!(
            left(later, Some((30, StandbyEnd::Bound))).listening_at(now),
            None,
            "nothing carried it on"
        );
        assert_eq!(
            left(later, Some((1, StandbyEnd::Stopped))).listening_at(now),
            None
        );
        assert_eq!(
            left(Some(now - minutes(1)), Some((1, StandbyEnd::Bound))).listening_at(now),
            None,
            "over"
        );
        assert_eq!(left(None, None).listening_at(now), None);
    }

    /// The standby's clock: listening until the listening's end while a
    /// wait is in progress and between two waits of one listening; ended,
    /// with when and why, once a wait ran out or was cut and nothing of the
    /// session has run since; nothing to read once a hook of the session
    /// has run after the end (it is in a turn), for a standby that ended
    /// because the session went to work, and for a session never armed.
    #[test]
    fn the_standby_clock_reads_listening_then_ended_and_never_lies_to_a_sender() {
        let now = Utc::now();
        let minutes = chrono::Duration::minutes;
        let mut record = session("antigravity");
        record.status = AgentStatus::Running;
        assert_eq!(standby_clock(&record, now), None, "never armed");
        let armed = |standing_by, listening_until, ended| Standby {
            bound_secs: 8 * 3600,
            set_by: crate::HUMAN.into(),
            launched: false,
            standing_by,
            listening_until,
            ended,
        };
        let wait = StandingBy {
            since: now,
            until: now + minutes(59),
            pid: 40,
            born: now,
        };
        record.standby = Some(armed(Some(wait), Some(now + minutes(480)), None));
        let listening = standby_clock(&record, now).unwrap();
        assert_eq!(
            listening,
            StandbyClock::Listening {
                until: now + minutes(480)
            },
            "the listening's end, not the wait's"
        );
        assert_eq!(listening.words(now), "8h left");
        assert_eq!(listening.words(now + minutes(48)), "7h 12m left");
        let ran_out = |minutes_ago| {
            Some(StandbyEnded {
                at: now - minutes(minutes_ago),
                reason: StandbyEnd::Bound,
            })
        };
        // Between two waits: the one that ran out a moment ago left time.
        record.standby = Some(armed(None, Some(now + minutes(400)), ran_out(1)));
        assert!(matches!(
            standby_clock(&record, now),
            Some(StandbyClock::Listening { .. })
        ));
        // The next wait never began: the session stopped listening.
        record.standby = Some(armed(None, Some(now + minutes(400)), ran_out(30)));
        let ended = standby_clock(&record, now).unwrap();
        assert!(matches!(
            ended,
            StandbyClock::Ended {
                reason: StandbyEnd::Bound,
                ..
            }
        ));
        assert_eq!(ended.words(now), "ended 30m ago");
        record.standby = Some(armed(None, None, ran_out(185)));
        assert_eq!(
            standby_clock(&record, now).unwrap().words(now),
            "ended 3h 5m ago"
        );
        // The waiting hook's own last word, a moment after its wait, is
        // not the session back at work.
        let contact = |observed_at| crate::AdapterContact {
            process_started_at: now,
            observed_at,
        };
        record.adapter_contacts.insert(
            crate::AdapterKind::Hooks,
            contact(now - minutes(185) + chrono::Duration::seconds(2)),
        );
        assert!(matches!(
            standby_clock(&record, now),
            Some(StandbyClock::Ended { .. })
        ));
        // A hook of the session has run since: it is in a turn again.
        record
            .adapter_contacts
            .insert(crate::AdapterKind::Hooks, contact(now - minutes(2)));
        assert_eq!(standby_clock(&record, now), None);
        // A wait ran out with listening left, and the turn that was to
        // carry it on never stood by again (it failed, or was stopped):
        // that turn's own hooks do not make the session read as at work.
        record.standby = Some(armed(None, Some(now + minutes(400)), ran_out(30)));
        record
            .adapter_contacts
            .insert(crate::AdapterKind::Hooks, contact(now - minutes(28)));
        assert_eq!(
            standby_clock(&record, now).unwrap().words(now),
            "ended 30m ago",
            "the carrying turn's hooks are the standby's own"
        );
        // A hook later than any carrying turn is a turn begun since.
        record
            .adapter_contacts
            .insert(crate::AdapterKind::Hooks, contact(now - minutes(2)));
        assert_eq!(standby_clock(&record, now), None);
        record.adapter_contacts.clear();
        // Right after `Woke`, while the continuation turn may be starting,
        // `standby_clock` reads as in-turn (`None`), not ended.
        record.standby = Some(armed(
            None,
            None,
            Some(StandbyEnded {
                at: now - chrono::Duration::seconds(30),
                reason: StandbyEnd::Woke,
            }),
        ));
        assert_eq!(standby_clock(&record, now), None);
        for (reason, reads) in [
            (StandbyEnd::Closed, true),
            (StandbyEnd::Stopped, true),
            (StandbyEnd::Woke, true),
            (StandbyEnd::Typed, false),
            (StandbyEnd::Off, false),
        ] {
            record.standby = Some(armed(
                None,
                None,
                Some(StandbyEnded {
                    at: now - minutes(10),
                    reason,
                }),
            ));
            assert_eq!(standby_clock(&record, now).is_some(), reads, "{reason:?}");
        }
        assert_eq!(clock_span(chrono::Duration::seconds(50)), "50s");
        assert_eq!(clock_span(chrono::Duration::seconds(3600)), "1h");
        assert_eq!(clock_span(chrono::Duration::seconds(-5)), "0s");
    }

    /// A standby in progress reads as standing by for messages, and only
    /// until its time is up; turning one off leaves none in progress.
    #[test]
    fn a_standby_in_progress_reads_as_standing_by_until_its_time() {
        let now = Utc::now();
        let mut record = session("antigravity");
        record.status = AgentStatus::Running;
        let standing = |until| StandingBy {
            since: now,
            until,
            pid: 40,
            born: now,
        };
        record.standby = Some(Standby {
            bound_secs: 600,
            set_by: crate::HUMAN.into(),
            launched: false,
            standing_by: Some(standing(now + chrono::Duration::minutes(5))),
            listening_until: None,
            ended: None,
        });
        assert_eq!(
            crate::InputReadiness::for_agent(&record, now),
            crate::InputReadiness::StandingBy
        );
        assert_eq!(
            crate::InputReadiness::StandingBy.label(),
            "Standing by for messages"
        );
        record.standby.as_mut().unwrap().standing_by = Some(standing(now));
        assert_ne!(
            crate::InputReadiness::for_agent(&record, now),
            crate::InputReadiness::StandingBy,
            "its time is up"
        );
        let off = standby_change(&record, crate::HUMAN, true, 0, now).unwrap();
        assert!(off.standing_by.is_none());
        assert_eq!(
            crate::runtime::hook_timeout_floor("antigravity", "Stop"),
            Some(crate::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS)
        );
        assert_eq!(
            crate::runtime::hook_timeout_floor("antigravity", "PreToolUse"),
            None
        );
        assert_eq!(
            crate::runtime::hook_timeout_floor("claude-code", "Stop"),
            None
        );
    }
}
