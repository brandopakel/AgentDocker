//! Wire protocol between clients and `agentd`.
//!
//! Transport is newline-delimited JSON over a Unix socket. A client writes
//! one [`Request`] per line and reads one or more [`Response`] lines. Most
//! requests get exactly one response. Streaming requests (`subscribe`,
//! `events`, `logs`) keep sending responses until the client closes the
//! connection or the daemon sends [`Response::End`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::handoff::HandoffBundle;
use crate::journal::{Digest, SummarySource};
use crate::{
    AgentId, AgentRecord, Change, ContestId, DiscoveredProcess, Envelope, Event, JournalEntry,
    Lease, LeaseId, LeaseMode, MessageId, VcsState,
};

pub const DEFAULT_LEASE_TTL_SECS: u64 = 300;

/// Per-request capabilities. Old clients omit these fields, and old daemons
/// ignore them. Capability negotiation never changes whether a request is safe
/// to retry: only an explicit refusal before application establishes that.
#[derive(Debug, Deserialize)]
pub struct RequestFrame {
    #[serde(flatten)]
    pub request: Request,
    #[serde(default)]
    pub handover_retry: bool,
    #[serde(default)]
    pub startup_retry: bool,
}

/// Encode a current client request, advertising both explicit retry errors.
pub fn request_json(request: &Request) -> serde_json::Result<String> {
    let mut frame = serde_json::to_value(request)?;
    frame
        .as_object_mut()
        .expect("requests are JSON objects")
        .insert("handover_retry".into(), Value::Bool(true));
    frame["startup_retry"] = Value::Bool(true);
    serde_json::to_string(&frame)
}

/// Older binaries cannot decode `transferring`, and cannot acquire automatic
/// retry logic from a new daemon. Preserve a decodable, safe refusal for them;
/// only clients advertising the capability receive the dedicated retry code.
pub fn handover_response(response: Response, handover_retry: bool) -> Response {
    if !handover_retry
        && let Response::Error {
            code: ErrorCode::Transferring,
            message,
            ..
        } = &response
    {
        return Response::error(
            ErrorCode::Unavailable,
            format!(
                "{message}; nothing was applied. Retry after the handover; update this client for automatic retry."
            ),
        );
    }
    response
}

/// The digest form of `journal`; see [`crate::journal::digest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestRequest {
    /// An agent reference, or `user` for the human's own cursor.
    pub reader: String,
    pub max_entries: usize,
    pub max_chars: usize,
    /// The UTF-8 bytes the digest's text may take as well, for a reader
    /// whose room is counted in bytes. A daemon that predates it bounds
    /// the characters alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub all_branches: bool,
    /// Move the reader's cursor to the digest's head in the same request.
    #[serde(default)]
    pub advance: bool,
}

/// A claim's `fresh` is honoured: the claimer's own conflicting leases
/// are in its way ([`Request::Claim`]).
pub const FEATURE_FRESH_CLAIM: &str = "fresh_claim";

/// A journal digest bounds its text by `digest.max_bytes` as well as by
/// its characters; a daemon that does not list it bounds characters alone.
pub const FEATURE_DIGEST_MAX_BYTES: &str = "digest_max_bytes";

/// `plan_save` holds an edit of a plan's text to the `revision` it names
/// ([`Request::PlanSave`]). A daemon that does not list it takes the
/// request and ignores the revision, writing the text over whatever is
/// there, so a client asks first and sends no such edit to one.
pub const FEATURE_PLAN_REVISION: &str = "plan_revision";

/// A role granted at guided terminal launch (`Request::PrepareLaunch`), with
/// any existing live holders whose role is moved to the new session atomically.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRole {
    pub role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replace: Vec<AgentId>,
}

/// Ordinary shutdown leaves supervised sessions with their session owners.
/// The client must see this before asking a live daemon to stop for an upgrade.
pub const FEATURE_PRESERVE_SESSIONS: &str = "preserve_sessions";

/// The names a daemon of this build answers in `pong.features`.
pub const FEATURES: &[&str] = &[
    FEATURE_FRESH_CLAIM,
    FEATURE_DIGEST_MAX_BYTES,
    FEATURE_PLAN_REVISION,
    #[cfg(unix)]
    FEATURE_PRESERVE_SESSIONS,
];

/// Whether a daemon may write coordination state, as its `pong` says.
/// Derived from the daemon's memory at the moment it answers; nothing
/// about it is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonAuthority {
    /// It writes coordination state.
    Serving,
    /// It offered coordination to a successor: every write answers
    /// `transferring` until the offer is settled.
    Offering,
    /// It opened while another daemon's offer was open: every write
    /// answers `transferring` until that offer is settled.
    Candidate,
    /// Coordination was handed off; this process stays fenced.
    Transferred,
    /// Its storage failed, and nothing is served until it restarts. Never
    /// in a `pong`: `ping` is refused then, and only the details of that
    /// refusal name it.
    StorageFailed,
    /// A word from a daemon newer than this client.
    #[serde(other)]
    Unknown,
}

/// What a client says when the daemon it reached does not hold a plan's
/// edit to its revision: said in one wording by the command, the tool and
/// the app, before anything is sent.
pub const PLAN_REVISION_UNKNOWN: &str = "the running daemon does not hold a plan's edit to the revision it names: it is older than this client and would write the text over whatever is there. Nothing was sent. Restart the daemon on the installed build (`agentdocker daemon restart`, once no agent work is running) and save again";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// Best-effort metadata after a completed output write, never a delivery receipt.
    RecordEmission {
        agent: String,
        emission: crate::usage::emission::Emission,
    },
    /// Provider-reported tokens and explicit local collection coverage.
    Usage {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        until: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        by: crate::usage::report::Group,
    },
    BuildImage {
        spec: crate::ImageBuildSpec,
    },
    Images,
    WorktreeCreate {
        agent: String,
        /// Where the new checkout goes. Absent, it goes in the project's
        /// own worktrees folder, in a folder named for the branch: inside
        /// the project ([`crate::paths::PROJECT_WORKTREES`]) unless the
        /// daemon's settings name another place.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        branch: String,
        /// The start point: a branch, tag or commit of the repository;
        /// the agent's HEAD when absent.
        #[serde(default)]
        from: Option<String>,
        /// Directories, relative to the agent's checkout, to seed the new
        /// worktree with (`target`, `node_modules`): cloned copy-on-write
        /// where the filesystem can, else copied. See [`crate::seed`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        seed_build: Vec<String>,
    },
    WorktreeDiff {
        agent: String,
    },
    /// Remove an ended session's linked worktree (clean, non-force) and its
    /// branch when git considers it merged. Answers `worktree_removed`.
    WorktreeRemove {
        agent: String,
    },
    /// Remove a linked worktree of the asking agent's project that nobody
    /// works in, named by its path or by the branch checked out in it
    /// (one of the two): clean and without force as `worktree_remove`
    /// does, its branch deleted only when git considers it merged.
    /// Answers `worktree_removed`.
    WorktreeRemoveNamed {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// Take out what AgentDocker put in a git repository (worktrees and
    /// dangling entries, `.git/info/exclude` rules, the shared witness hook
    /// and its lock, and crash probes), fenced against concurrent worktree
    /// creation. The person's to do (`actor.human`). Answers `repo_clean`.
    RepoClean {
        from: String,
        path: std::path::PathBuf,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preview: bool,
        /// Apply a previously prepared receipt saved under `<home>/repos/receipts/<id>.json`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_id: Option<String>,
    },
    /// What an agent's branch would bring to the branch in the project's
    /// main checkout, and whether it can be merged now. Answers
    /// `branch_review`.
    ReviewBranch {
        agent: String,
    },
    /// Merge an agent's branch into the branch in the project's main
    /// checkout with a merge commit, if its head is still `head` and
    /// nothing stops it. Answers `branch_merged`.
    MergeBranch {
        #[serde(default = "default_human")]
        from: String,
        agent: String,
        head: String,
    },
    /// What the post-commit hook the daemon installs for a worktree it
    /// created sends: the commit just made in `checkout`, with the
    /// worktree's witness token, its HEAD and the full ref HEAD names
    /// (none when detached). The daemon checks both against git, finds who
    /// made it, and keeps it as that agent's authorship of the branch.
    /// `agent` is the daemon's to fill on its socket, from the sender's
    /// session. Answers `commit_witnessed`.
    ReportCommit {
        checkout: std::path::PathBuf,
        token: crate::secret::SecretText,
        head: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    /// Commit an agent's checkout through the daemon, so the act is
    /// journaled against the agent that asked for it rather than guessed
    /// afterwards from a HEAD that moved.
    Commit {
        agent: String,
        message: String,
        /// Stage tracked modifications and deletions first, as `-a` does.
        /// Without it only what is already staged is committed.
        #[serde(default)]
        all: bool,
        /// Push the branch to its upstream once the commit is made.
        #[serde(default)]
        push: bool,
    },
    Integrate {
        agent: String,
        source: String,
        validation: String,
        #[serde(default)]
        apply: bool,
    },
    /// Only accepted as the first frame on the separate restricted endpoint.
    Authenticate {
        token: String,
    },
    GrantAccess {
        agent: String,
        container_root: String,
        #[serde(default = "access_ttl")]
        ttl_secs: u64,
    },
    RevokeAccess {
        grant: String,
    },
    Checkpoint {
        agent: String,
        key: String,
        task: String,
        #[serde(default)]
        assumptions: Vec<String>,
        #[serde(default)]
        next_steps: Vec<String>,
        /// Typed references for whoever takes the work up.
        #[serde(default)]
        links: Vec<crate::Link>,
        #[serde(default)]
        release_leases: bool,
    },
    /// Review a handoff; acknowledgement is explicit and refuses changed content.
    Resume {
        agent: String,
        checkpoint: String,
        #[serde(default)]
        acknowledge: bool,
    },
    Checkpoints {
        #[serde(default)]
        agent: Option<String>,
    },
    /// Hand work to another agent: a checkpoint addressed to `to` with the
    /// sender's state bundled around it, announced to `to` as a `handoff`
    /// message. Without `to` the bundle is an export nobody is addressed
    /// to yet. Leases are released unless `transfer_leases`, which moves
    /// them at acceptance instead.
    Handoff {
        agent: String,
        #[serde(default)]
        to: Option<String>,
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        note: Option<String>,
        /// Typed references for the recipient to open first.
        #[serde(default)]
        links: Vec<crate::Link>,
        #[serde(default)]
        transfer_leases: bool,
        /// Retries with the same key return the same bundle.
        #[serde(default)]
        key: Option<String>,
    },
    /// Bundles sent by or addressed to an agent; every bundle without one.
    Handoffs {
        #[serde(default)]
        agent: Option<String>,
    },
    /// Bring a bundle exported on another host here, addressed to `agent`
    /// and re-homed to its checkout; `resume` then accepts it as usual.
    Import {
        agent: String,
        bundle: Box<HandoffBundle>,
    },
    Validate {
        agent: String,
        command: Vec<String>,
        #[serde(default = "validation_timeout")]
        timeout_secs: u64,
    },
    Validations {
        agent: String,
    },
    /// Record content immediately before reading these paths (not after a delayed tool result).
    Observe {
        agent: String,
        paths: Vec<String>,
    },
    /// Compare retained reads with current content. Querying never clears staleness.
    Stale {
        agent: String,
        #[serde(default)]
        paths: Vec<String>,
    },
    Reads {
        agent: String,
    },

    /// Which process is the daemon serving this socket, born when, and the
    /// successor it is handing over to, if any. Answers `daemon_process`.
    DaemonProcess,
    /// Spawn `spec.command` and supervise it.
    Run {
        spec: crate::AgentSpec,
    },
    /// Bring an ended session back as a process this daemon supervises:
    /// `spec` is the launch — the session's own tool with `--resume` and
    /// its conversation, in its checkout, on a terminal — and `agent` the
    /// ended record whose identity, queue, aliases and everything else the
    /// new process continues. Refused while the old process lives, while
    /// anything is bound to or subscribed on the record, for another
    /// checkout or runtime, or for a session id that is not plain. Answers
    /// `agent`; a launch that fails leaves the record ended with its queue.
    ResumeSession {
        agent: String,
        spec: crate::AgentSpec,
    },
    /// Reserve this exact ended identity for a person's terminal launch.
    /// The socket peer is the launcher. Registration proves the provider.
    ResumeTerminal {
        agent: crate::AgentId,
        spec: crate::AgentSpec,
        launcher: crate::ProcessIdentity,
    },
    /// Launch a command inside a retained immutable image, with optional scoped mounts.
    RunContainer {
        spec: crate::AgentSpec,
        build: String,
        #[serde(default)]
        options: crate::container::ContainerRunOptions,
    },
    /// Replace a managed container after observing its exit; returns a new agent ID.
    RestartContainer {
        agent: String,
    },
    /// Announce an already-running process (e.g. a Claude Code session).
    Register {
        spec: crate::AgentSpec,
        #[serde(default)]
        pid: Option<u32>,
        /// The multiplexer the *client* can see it is in. A registering
        /// client runs inside the session it is reporting, so this is
        /// first-hand — and on macOS it is the only exact answer, since
        /// the daemon cannot read another process's environment there.
        #[serde(default)]
        session: Option<crate::multiplexer::Session>,
    },
    /// Find or make the one record of a provider session by its key
    /// (runtime, verified profile, the provider's session id), and note its
    /// contact. What a verified Codex host sends for a conversation that no
    /// binding names and no terminal proves: the conversation is the
    /// identity, its process (if one is ever proven) attaches to the same
    /// record. Answers `agent`.
    SessionAttach {
        runtime: String,
        profile: String,
        session: String,
        workdir: std::path::PathBuf,
        adapter: crate::AdapterKind,
    },
    /// Mark an externally managed agent as finished.
    Deregister {
        agent: String,
    },
    /// Running agent processes (known runtimes) that nobody registered.
    Discover,
    /// The agent tools installed on this machine and whether AgentDocker
    /// is wired into each, with how many unregistered processes of each
    /// the last scan saw.
    Runtimes,
    /// Register a running process found by `discover`, by pid.
    Adopt {
        pid: u32,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        runtime: Option<String>,
    },
    /// Signal a managed agent to stop (SIGTERM, or SIGKILL when `force`).
    Stop {
        agent: String,
        #[serde(default)]
        force: bool,
    },
    /// Forget a finished agent.
    Remove {
        agent: String,
    },
    /// List and Inspect include `controller_release_missing` on a live
    /// session when its receiver release has disappeared.
    List {
        #[serde(default)]
        all: bool,
        /// A project id (any unique prefix), or an absolute path inside the
        /// project.
        #[serde(default)]
        project: Option<String>,
        /// Only agents carrying every one of these labels.
        #[serde(default)]
        labels: BTreeMap<String, String>,
    },
    Inspect {
        agent: String,
    },
    /// Where agents' restarts stand (`crate::restart::Outlook`): every
    /// agent's, or one's, each with the run it was read against. Read only.
    Restarts {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    Heartbeat {
        agent: String,
    },
    /// What an adapter observed about its agent. Everything is optional;
    /// the daemon keeps what changed and emits events for it.
    Report {
        agent: String,
        #[serde(default)]
        vcs: Option<VcsState>,
    },
    /// Give a live agent a role (`reviewer`, `implementer`…) or take it
    /// away, so a message or a hand-off can name it as `role:<name>`.
    /// Kept as the `role` label. Answers `agent`.
    Role {
        agent: String,
        #[serde(default)]
        role: Option<String>,
    },
    /// Give a live agent the name a person chose. Unique among live agents;
    /// the record keeps its id, so references by id are untouched.
    Rename {
        agent: String,
        name: String,
    },
    /// A provider lifecycle observation, separate from process liveness.
    /// Older observations are ignored; observations expire after five minutes.
    ReportActivity {
        agent: String,
        observation: crate::ActivityObservation,
    },
    /// The model a provider's hook named for one of the agent's root turns:
    /// Codex's `UserPromptSubmit`, sent from inside the agent's own session
    /// (the sender is held to it as a verdict's is), for its exact
    /// `session` and process generation (`process_started_at`, none for a
    /// record known by its key). `observed_at` is when the hook began; an
    /// older or equal one than the kept report is passed over. Answers
    /// `ok`.
    ReportModel {
        agent: String,
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_started_at: Option<chrono::DateTime<chrono::Utc>>,
        turn: String,
        model: String,
        observed_at: chrono::DateTime<chrono::Utc>,
    },
    /// Arm, change or end `target`'s standby at the end of its turns, for
    /// `bound_secs` (0 ends it; at most `agent::STANDBY_MAX_SECS`), asked
    /// by `agent`. The person arms any session's; an agent may shorten or
    /// end its own, and arm itself only in a session launched to stand by
    /// (`agent::standby_change`). Answers `agent`.
    StandbySet {
        agent: String,
        target: String,
        bound_secs: u64,
    },
    /// The person's launch of a session to stand by (`agentdocker agy
    /// --standby`), before the CLI starts in its process: the session that
    /// registers from process `pid`, born at `born`, is armed for
    /// `bound_secs`, as launched. Superseded by `PrepareLaunch`, kept for
    /// older CLIs. Answers `ok`.
    StandbyLaunch {
        agent: String,
        pid: u32,
        born: chrono::DateTime<chrono::Utc>,
        bound_secs: u64,
    },
    /// The person's pre-launch grant (`agentdocker start`, `agentdocker agy`),
    /// keyed on the launched process `(pid, born)` verified against the kernel.
    /// Grants a role (with optional atomic holder replacement), a standby
    /// bound, recorded launch command options (without prompts, tokens, or
    /// settings snapshots), or `allow_agentdocker_tools`, consumed at most once
    /// when that process registers. Answers `ok`.
    PrepareLaunch {
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        pid: u32,
        born: chrono::DateTime<chrono::Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<LaunchRole>,
        /// Requested before exec. Register returns the allocated name on the agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<crate::agent::LaunchName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standby_secs: Option<u64>,
        /// Sanitized launch command (`[program, ...options]`) to preserve on
        /// the registered record for `agentdocker reconnect`. Never carries
        /// initial prompts, capability tokens, or `--settings` snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<Vec<String>>,
        /// Whether the person explicitly opted into `--allow-agentdocker-tools`
        /// for this Antigravity CLI launch.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_agentdocker_tools: bool,
    },
    /// A turn-end hook stands by for `agent`, as process `pid` (born at
    /// `born`), until `until`. Held: answered `standby {ended}` when a
    /// message waits for the agent (`woke`), at `until` (`bound`), when the
    /// standby is turned off or the record ends (`off`), or when a newer
    /// standby of the session begins (`superseded`); the connection
    /// closing ends it as well (`closed`).
    Standby {
        agent: String,
        until: chrono::DateTime<chrono::Utc>,
        pid: u32,
        born: chrono::DateTime<chrono::Utc>,
    },
    /// The hook ends its standby itself: the person typed a line, or the
    /// session's CLI is gone. Answers `ok`.
    StandbyEnd {
        agent: String,
        reason: crate::agent::StandbyEnd,
    },
    /// The messages a woken standby is about to tell the session: kept,
    /// unacknowledged, until its next call to the model says whether it
    /// read them (`standby_turn`). Answers `ok`.
    StandbyTold {
        agent: String,
        messages: Vec<MessageId>,
    },
    /// A call to the model of `agent` began: a `continuation` of a turn a
    /// standby kept going acknowledges the messages it told; the person's
    /// next prompt drops them unacknowledged, to be told again there.
    /// Answers `ok`.
    StandbyTurn {
        agent: String,
        continuation: bool,
    },
    /// The conversation `agent`'s provider is in now, where it moved from
    /// the one the session began with: what a relaunch resumes
    /// (`AgentRecord::conversation`). From inside the agent's session.
    /// Answers `ok`.
    ReportConversation {
        agent: String,
        conversation: String,
    },
    /// Actual adapter contact, bound to a live provider process generation.
    /// It does not establish idle wake or provider message consumption.
    ReportAdapter {
        agent: String,
        adapter: crate::AdapterKind,
        contact: crate::AdapterContact,
    },
    /// Provider evidence, bound to the exact live process generation.
    /// Receipt reports persist before the existing explicit queue ACK.
    /// A paused report can name a retained head. Only its bound receiver
    /// can report it. The daemon checks the head and looks up the sender.
    ReportInput {
        agent: String,
        process_started_at: chrono::DateTime<chrono::Utc>,
        observed_at: chrono::DateTime<chrono::Utc>,
        report: crate::InputReport,
        /// The bound controller's token, required while an input binding
        /// stands so nobody else can report readiness or a receipt for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// Owned-PTY live channel state or wake transition, bound to the exact
    /// live process generation and fenced by the bound controller's token.
    /// A state with an unsettled screen reports liveness without a composer match.
    /// Answers `ok`.
    ReportPtyChannel {
        agent: String,
        process_started_at: chrono::DateTime<chrono::Utc>,
        observed_at: chrono::DateTime<chrono::Utc>,
        report: crate::PtyChannelReport,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// Make one external controller process the sole consumer of an agent's
    /// queued input, bound to one exact provider generation. The token is
    /// the caller's, generated and kept before the first bind, so a lost
    /// reply is recoverable: the same provider, controller and token bind
    /// again as a no-op, and a restarted controller with the same token
    /// resumes the binding. A Codex terminal reservation carries its
    /// previous generation as `AgentRecord::retired_codex_input` until
    /// this request verifies the retained queue. The first bind clears
    /// `awaiting_codex_input`, so a later unbind restores legacy access.
    /// Answers `input_bound`.
    BindInput {
        agent: String,
        provider: crate::ProviderGeneration,
        controller: crate::ProcessIdentity,
        token: String,
        /// How the daemon starts the controller again once it has ended.
        /// Fixed at the first bind: a resume sends the same one or none.
        #[serde(default)]
        launch: Option<crate::ControllerLaunch>,
    },
    /// Explicitly replace a receiver executable without unbinding its provider.
    /// The expected process and launch fence stale requests. Only the executable
    /// changes; the same token, provider, queue and controller ledger remain.
    /// The new descriptor is committed and pinned before the old receiver stops.
    UpgradeController {
        agent: String,
        provider: crate::ProviderGeneration,
        controller: crate::ProcessIdentity,
        previous: crate::ControllerLaunch,
        launch: crate::ControllerLaunch,
        token: String,
    },
    /// Release an input binding. The token is required unless `force`,
    /// which is accepted only while the bound controller process is gone.
    UnbindInput {
        agent: String,
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        force: bool,
    },
    /// A provider session came back as a new process and registered as a
    /// new record, while its thread's queue, binding and controller ledger
    /// sit on the record of the process that ended. The caller is the new
    /// record and names the prior one; the daemon checks it is the one
    /// record bound to the same thread, profile and checkout and that its
    /// processes are all gone, keeps it as the canonical identity with the
    /// caller's process, gives its binding the new generation and this
    /// launch descriptor, and retires the caller's id into an alias of it.
    /// Answers `input_resumed`.
    ResumeInput {
        agent: String,
        /// The prior record, named rather than searched for.
        predecessor: String,
        /// The new generation: the caller's own process, the same thread
        /// and profile.
        provider: crate::ProviderGeneration,
        launch: crate::ControllerLaunch,
    },
    /// A person's retry after the daemon gave up starting a bound
    /// controller: the restart episode starts over on the same binding,
    /// with the queue kept and the provider untouched. Refused while the
    /// bound or a launched controller is running.
    RetryController {
        agent: String,
    },
    /// Provider availability, separate from receiver readiness and receipts.
    ReportProvider {
        agent: String,
        process_started_at: chrono::DateTime<chrono::Utc>,
        observed_at: chrono::DateTime<chrono::Utc>,
        report: crate::ProviderReport,
    },
    /// Explicit user resumption after checking the provider. A stale action
    /// cannot clear a newer block, and consumed work is never replayed.
    ResumeProvider {
        agent: String,
        blocked_at: chrono::DateTime<chrono::Utc>,
    },
    /// Read the delivery queue only while provider availability permits it.
    /// Administrative Inbox reads remain available while delivery is blocked.
    DeliveryQueue {
        agent: String,
    },
    /// Ledger entries for a project: newest `limit`, oldest first.
    Changes {
        /// A project id (any unique prefix), or an absolute path inside it.
        project: String,
        #[serde(default)]
        since_seq: Option<u64>,
        /// A path (absolute, or relative to the checkout); a directory
        /// matches everything beneath it.
        #[serde(default)]
        path: Option<String>,
        /// Only changes attributed to this agent.
        #[serde(default)]
        agent: Option<String>,
        #[serde(default = "default_changes_limit")]
        limit: usize,
    },
    /// Ask the coordinator alone to exit. On an older daemon this also
    /// stopped supervised agents. Check FEATURE_PRESERVE_SESSIONS first.
    Shutdown,
    /// Drain mutations before the service manager stops this daemon.
    /// Only the person may explicitly end supervised sessions as well.
    PrepareDaemonStop {
        #[serde(default)]
        stop_agents: bool,
    },
    /// Release this preparation when stopping the service failed.
    CancelDaemonStop {
        ticket: String,
    },
    /// Request planned replacement. Currently returns Unavailable without
    /// changing the daemon or agents while safe live transfer is unfinished.
    Reload,

    /// Publish a message. `to` uses [`crate::Destination::parse`] shorthand.
    Send {
        from: String,
        to: String,
        kind: String,
        payload: Value,
        #[serde(default)]
        reply_to: Option<MessageId>,
        /// Typed references beside the text: at most sixteen, each with
        /// the shape its kind requires.
        #[serde(default)]
        links: Vec<crate::Link>,
        /// The sender's own token for this one send (a UUID, say): a
        /// repeat with the same key from the same sender is answered as
        /// the first was and queues nothing, for a day or until the
        /// ledger of 4,096 keyed sends turns over, or the daemon
        /// restarts. See [`crate::idempotency`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    /// Stream messages for `agent` and/or matching `topics` until the
    /// connection closes. Queued messages are replayed first and retained
    /// until explicit Inbox draining or AckInbox, including after disconnect.
    /// Then the kept messages of every topic the patterns match, past the
    /// agent's cursor on each (from the oldest kept, for a topic it has
    /// never acknowledged), or past `after_seq` when given; a subscriber
    /// without an agent and without `after_seq` gets topics live only.
    Subscribe {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        topics: Vec<String>,
        /// Replay kept topic messages after this topic-log sequence, in
        /// place of the agent's cursors (which it leaves as they are).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
    },
    /// Unacknowledged messages, including those offered to live subscribers.
    /// A blocked destructive read returns Conflict and retains every message.
    Inbox {
        agent: String,
        #[serde(default)]
        drain: bool,
    },

    /// Idempotently remove only messages that a consumer has delivered.
    /// A kept topic message's id moves the agent's cursor on that topic
    /// to it instead: that topic replays only what came after.
    AckInbox {
        agent: String,
        messages: Vec<MessageId>,
    },
    /// Look at an agent's queue without consuming it or counting as a
    /// delivery: for a person or the app, never for the session's own
    /// reader. Answers `messages` whoever consumes the queue, and records
    /// no offer, so a bound controller's reconciliation is not disturbed.
    PeekInput {
        agent: String,
    },

    /// The sole input controller of a managed Codex session acknowledges exact
    /// provider receipts, then reads the same durable queue used by human/peer
    /// Send. Legacy inbox consumers are refused for sessions using this mode.
    /// A provider block returns an empty Messages offer without draining the
    /// queue, preserving the reply contract of older owned controllers.
    ProviderInbox {
        agent: String,
        #[serde(default)]
        acknowledge: Vec<MessageId>,
        /// The bound controller's token, required while an input binding
        /// stands; a bound read answers `input_batch`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },

    /// Local-only volatile route; only an exact live managed Codex owner may open it.
    OpenSecretReview {
        agent: String,
        owner: crate::ProcessIdentity,
        recipient: String,
        request: crate::secret::SecretReviewSpec,
        token: crate::secret::SecretText,
    },
    /// Public metadata for the named human; no capability or answers.
    SecretReviews {
        recipient: String,
    },
    /// Complete mixed bundle, never an ordinary question answer or message.
    AnswerSecretReview {
        from: String,
        review: String,
        answers: crate::secret::SecretAnswers,
        retention_acknowledged: bool,
    },
    CancelSecretReview {
        from: String,
        review: String,
    },
    /// Pending polls renew a fifteen-second owner lease. An answer is taken
    /// before the reply is written; lost replies are never replayed.
    PollSecretReview {
        agent: String,
        owner: crate::ProcessIdentity,
        review: String,
        token: crate::secret::SecretText,
        close: bool,
    },

    /// Register the person at the keyboard as a persistent agent named
    /// `user`, or return the one already registered. Idempotent, and the
    /// record is never expired by liveness: there is no process to watch.
    Me {
        #[serde(default)]
        workdir: Option<std::path::PathBuf>,
    },
    /// Ask a question and wait for the answer on the same connection.
    /// Answers with `answer {…}`, or `error(timeout)` when nobody replies
    /// in time. The question is delivered as an ordinary `question`
    /// message, so an agent that is only watching still sees it.
    ///
    /// The typed part is optional and flattened: `kind`, `options`,
    /// `multi_select`, `allow_other`, `stale_after_secs` and `stale_action`
    /// (see `QuestionForm`); none of them changes a plain question.
    Ask {
        from: String,
        to: String,
        question: String,
        #[serde(default = "default_ask_timeout")]
        timeout_secs: u64,
        #[serde(flatten)]
        form: crate::QuestionForm,
    },
    /// Create the same durable question as Ask, returning its message ID
    /// immediately. Answers remain in the ordinary inbox until acknowledged.
    PostQuestion {
        from: String,
        to: String,
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        presentation: Option<crate::QuestionPresentation>,
        #[serde(default = "default_ask_timeout")]
        timeout_secs: u64,
        #[serde(flatten)]
        form: crate::QuestionForm,
    },
    /// The asker may close its question. Already closed IDs are a no-op;
    /// accepted answers and the original question message are retained.
    CancelQuestion {
        agent: String,
        message: MessageId,
    },
    /// Answer a question by its message id. The daemon knows who asked.
    /// `choices` name the options taken, each by label or 1-based number.
    /// `other` is the answerer's own words for the question's Other, taken
    /// as written: never read as a label or a number, and refused where
    /// the question takes no Other. With neither, `text` is the answer (one
    /// choice, for a question with options); beside either it is not read.
    /// `note` is the answerer's own words beside a choice.
    Answer {
        #[serde(default)]
        from: Option<String>,
        message: MessageId,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        other: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Questions still waiting for an answer, newest first; `agent`
    /// narrows them to the ones put to that agent.
    Questions {
        #[serde(default)]
        agent: Option<String>,
    },
    /// What each agent is doing: unknown, working, idle, blocked on a named
    /// resource held by named agents, starting, or finished. Derived
    /// from the working set, never from terminal output.
    Activity {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        project: Option<String>,
        /// Include agents that have finished.
        #[serde(default)]
        all: bool,
    },
    /// Who is waiting for what, oldest first.
    Waiting,
    /// Tell every agent in a project to hold: a `pause` message from
    /// `from` reaches each live agent there, the daemon refuses their new
    /// leases until the project is resumed, and the reason is what they
    /// read. A second pause replaces the reason. Answers `pause`.
    Pause {
        from: String,
        /// Project id, root or unique prefix; the caller's own when absent.
        #[serde(default)]
        project: Option<String>,
        reason: String,
    },
    /// Lift a pause: a `resume` message reaches the project's live agents
    /// and their leases are theirs to take again. Answers `ok`, and `ok`
    /// again for a project that is not paused.
    ResumeProject {
        from: String,
        #[serde(default)]
        project: Option<String>,
    },
    /// The projects that are paused, and why. Answers `pauses`.
    Pauses,
    /// File a card on a project's board. Answers `task`.
    TaskCreate {
        from: String,
        /// Project id, root or unique prefix; the caller's own when absent.
        #[serde(default)]
        project: Option<String>,
        title: String,
        #[serde(default)]
        acceptance: String,
        /// Backlog when absent.
        #[serde(default)]
        column: Option<crate::Column>,
        /// Typed references on the card: at most sixteen.
        #[serde(default)]
        links: Vec<crate::Link>,
        /// The board, by slug or name; the project's main board when
        /// absent.
        #[serde(default)]
        board: Option<String>,
        /// The lane, by slug, name or category (`review` is the first
        /// Review lane); `column`'s first lane, or the first lane, when
        /// absent.
        #[serde(default)]
        lane: Option<String>,
        #[serde(default)]
        description: String,
        #[serde(default)]
        priority: Option<crate::Priority>,
        #[serde(default)]
        size: Option<crate::Size>,
        #[serde(default)]
        due: Option<chrono::NaiveDate>,
        /// Something off the board it waits on.
        #[serde(default)]
        external_blocker: String,
        /// The card it is part of, by key, id or unique prefix.
        #[serde(default)]
        parent: Option<String>,
        /// Cards that must be done first, by key, id or unique prefix.
        #[serde(default)]
        blocked_by: Vec<String>,
        #[serde(default)]
        tags: Vec<String>,
        /// The plan it carries out, by id or title.
        #[serde(default)]
        plan: Option<String>,
    },
    /// File up to fifty cards at once, all or none: each may name the
    /// others it is part of or waits on by its `ref`. Answers `task_batch`
    /// with each ref's key, or `invalid` listing every problem.
    TaskCreateMany {
        from: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        board: Option<String>,
        /// The lane every card goes to unless it names its own.
        #[serde(default)]
        lane: Option<String>,
        /// Tags every card gets besides its own.
        #[serde(default)]
        tags: Vec<String>,
        cards: Vec<BatchCard>,
    },
    /// One card in full: its board's lanes, its comments, its history,
    /// the cards it waits on and the cards that are part of it. Answers
    /// `task_detail`.
    TaskGet {
        task: String,
    },
    /// An agent takes a Ready card nobody holds: it becomes theirs, in
    /// progress, held as the `task:<id>` lease. Answers `task`, or
    /// `conflict` when it is held or not ready, `paused` while its
    /// project is paused. A card whose holder's lease lapsed is not
    /// taken by a plain pull: `take_over_from` names the holder the
    /// caller expects to take it from (itself, for its own lapsed hold),
    /// and the pull is refused if the card names somebody else or that
    /// hold is live.
    ///
    /// With no `task` named, the pull takes the first card in the board's
    /// pull source that is free or already the caller's and waits on
    /// nothing open; when there is none it answers `nothing_ready`, which
    /// is not an error. A successful pull answers `task_detail`, with the
    /// lease it took.
    TaskPull {
        agent: String,
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        take_over_from: Option<String>,
        /// Where to pull from when no card is named: the caller's project
        /// and its main board by default.
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        board: Option<String>,
        /// What happened to end the named card's wait on something off the
        /// board: the wait is cleared and the card taken in one change,
        /// with these words and what it waited on kept on the card, in the
        /// journal and in `task_unblocked`. For a card nobody holds, by an
        /// agent of its project: no agent in particular, since the one
        /// that filed the card is a session that ends. `invalid` without
        /// words, for a card that waits on nothing, or with a take-over.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unblock: Option<String>,
    },
    /// Move a card: its assignee may, the person always may. Answers
    /// `task`, or `forbidden`. `to` names a lane by slug, name or
    /// category; `column`, the older form, names a category. `after` or
    /// `before` place it beside another card in that lane, and `comment`
    /// says why, on the card, in the same change.
    TaskMove {
        agent: String,
        task: String,
        #[serde(default)]
        column: Option<crate::Column>,
        #[serde(default)]
        to: Option<String>,
        #[serde(default)]
        after: Option<String>,
        #[serde(default)]
        before: Option<String>,
        #[serde(default)]
        comment: Option<String>,
    },
    /// Edit a card's words and fields, or (the person only) who holds it:
    /// `assignee: ""` takes it away. Each field left out stays; an empty
    /// `size`, `due` or `parent` clears it. Answers `task`.
    TaskUpdate {
        agent: String,
        task: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        acceptance: Option<String>,
        #[serde(default)]
        assignee: Option<String>,
        /// Replaces the card's links whole when given.
        #[serde(default)]
        links: Option<Vec<crate::Link>>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        priority: Option<crate::Priority>,
        #[serde(default)]
        size: Option<String>,
        #[serde(default)]
        due: Option<String>,
        #[serde(default)]
        external_blocker: Option<String>,
        #[serde(default)]
        parent: Option<String>,
        /// Replaces the cards it waits on whole when given.
        #[serde(default)]
        blocked_by: Option<Vec<String>>,
        /// Replaces its tags whole when given.
        #[serde(default)]
        tags: Option<Vec<String>>,
        /// The plan it carries out, by id or title; empty clears it.
        #[serde(default)]
        plan: Option<String>,
        /// The card's `updated_at` as the editor last read it: when the
        /// card has changed since, the edit is refused as a conflict
        /// rather than writing over the newer one.
        #[serde(default)]
        expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Off the board, kept for the record. Answers `ok`.
    TaskArchive {
        agent: String,
        task: String,
    },
    /// Back on the board where it was; the person's to do. Answers
    /// `task`.
    TaskUnarchive {
        agent: String,
        task: String,
    },
    /// Every card in one lane off the board at once; the person's to do.
    /// Answers `archived` with how many went.
    TaskArchiveLane {
        from: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        board: Option<String>,
        lane: String,
    },
    /// Say something on a card, or reply to a comment on it (one level).
    /// Answers `comment`.
    TaskComment {
        from: String,
        task: String,
        body: String,
        #[serde(default)]
        reply_to: Option<String>,
    },
    /// Its author rewrites a comment. Answers `comment`.
    TaskCommentEdit {
        from: String,
        comment: String,
        body: String,
    },
    /// Its author or the person deletes a comment; its place in the
    /// thread is kept. Answers `ok`.
    TaskCommentDelete {
        from: String,
        comment: String,
    },
    /// A project's boards: its main board, made from the classic lanes
    /// the first time it is asked for, and any others. Answers `boards`.
    Boards {
        #[serde(default)]
        project: Option<String>,
    },
    /// A new board from a template (`classic`, `agents`, `simple`); the
    /// person's to do. Answers `board`.
    BoardCreate {
        from: String,
        #[serde(default)]
        project: Option<String>,
        name: String,
        #[serde(default = "default_board_template")]
        template: String,
    },
    /// Rename a board, or reshape its lanes and which it pulls from and
    /// into; the person's to do. A card in a lane that goes sits in the
    /// first lane of its category. Answers `board`.
    BoardUpdate {
        from: String,
        #[serde(default)]
        project: Option<String>,
        board: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        lanes: Option<Vec<crate::Lane>>,
        #[serde(default)]
        pull_source: Option<String>,
        #[serde(default)]
        pull_target: Option<String>,
    },
    /// A board's rules, or every board's of the project. Answers `rules`.
    Rules {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        board: Option<String>,
    },
    /// A rule on a board: when a card comes into a lane, or has sat in
    /// one for some days, comment, move, archive or start an agent on it.
    /// The person's to do. Answers `rule`.
    RuleCreate {
        from: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        board: Option<String>,
        name: String,
        trigger: crate::Trigger,
        action: crate::RuleAction,
    },
    /// Change a rule, or turn it off or on. Answers `rule`.
    RuleUpdate {
        from: String,
        rule: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        trigger: Option<crate::Trigger>,
        #[serde(default)]
        action: Option<crate::RuleAction>,
        #[serde(default)]
        enabled: Option<bool>,
    },
    /// Delete a rule. Answers `ok`.
    RuleDelete {
        from: String,
        rule: String,
    },
    /// Start an agent of `runtime` on a card nobody holds: it is handed
    /// the card and told to work on it. The person's to do. Answers
    /// `agent`.
    TaskStart {
        from: String,
        task: String,
        runtime: String,
        #[serde(default)]
        args: Vec<String>,
        /// The checkout to start it in; one of the project's the daemon
        /// knows when absent.
        #[serde(default)]
        workdir: Option<std::path::PathBuf>,
        /// An Antigravity CLI session may run AgentDocker's own MCP tools
        /// without agy asking each time (`AgentSpec::allow_agentdocker_tools`):
        /// the person's opt-in for this start alone.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_agentdocker_tools: bool,
    },
    /// A project's tags. Answers `tags`.
    Tags {
        #[serde(default)]
        project: Option<String>,
    },
    /// Make a tag, or change one's colour or name (a rename follows it on
    /// every card). Answers `tag`.
    TagSave {
        from: String,
        #[serde(default)]
        project: Option<String>,
        name: String,
        #[serde(default)]
        color: Option<crate::TagColor>,
        #[serde(default)]
        rename: Option<String>,
    },
    /// Delete a tag, and take it off every card. The person's to do.
    /// Answers `ok`.
    TagDelete {
        from: String,
        #[serde(default)]
        project: Option<String>,
        name: String,
    },
    /// A project's roles: the five every project offers, as the person left
    /// them, then the person's own. Answers `role_catalog`.
    RoleCatalog {
        #[serde(default)]
        project: Option<String>,
    },
    /// Make a role, or rename, recolour or describe one, or name the MCP
    /// tools its holders are offered; its address never changes. The
    /// person's to do. Answers `role_def`.
    RoleSave {
        from: String,
        #[serde(default)]
        project: Option<String>,
        /// The role to change; absent, a new one is made from `name`.
        #[serde(default)]
        role: Option<String>,
        name: String,
        #[serde(default)]
        color: Option<crate::RoleColor>,
        #[serde(default)]
        description: Option<String>,
        /// The tools its holders are offered; an empty list lifts the
        /// limit, so they are offered every tool. Absent, unchanged.
        #[serde(default)]
        tools: Option<Vec<String>>,
    },
    /// Give an agent roles from its project's palette, or take some away.
    /// Any live agents named in `replace` give up the roles in `add` in the
    /// same commit. The person's to do. Answers `agent`.
    RoleAssign {
        from: String,
        agent: String,
        #[serde(default)]
        add: Vec<String>,
        #[serde(default)]
        remove: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        replace: Vec<AgentId>,
    },
    /// Take a role out of the project's palette. The person's to do.
    /// Answers `ok`.
    RoleDelete {
        from: String,
        #[serde(default)]
        project: Option<String>,
        role: String,
    },
    /// A project's team: its saved crew, or the one the daemon proposes
    /// from what is installed, or why it can propose none. Answers `crew`.
    Crew {
        #[serde(default)]
        project: Option<String>,
    },
    /// Save a project's crew as these members, made against revision
    /// `expect` (zero when none is saved). A member given with its id is
    /// kept as that member; one without is new. The person's to do.
    /// Answers `crew`.
    CrewSave {
        from: String,
        #[serde(default)]
        project: Option<String>,
        expect: u64,
        members: Vec<crate::crew::MemberInput>,
    },
    /// Save the proposed crew, named by the key it was shown under, as a
    /// project's first. The person's to do. Answers `crew`.
    CrewAccept {
        from: String,
        #[serde(default)]
        project: Option<String>,
        proposal: String,
    },
    /// Cards that answer some words, best first: a key exactly, else
    /// every word somewhere on the card, slips forgiven. Every project's
    /// when none is named; archived ones only when asked. Answers `tasks`.
    TaskSearch {
        query: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        archived: bool,
        #[serde(default = "default_search_limit")]
        limit: usize,
    },
    /// A project's plans, without their bodies. Answers `plans`.
    Plans {
        #[serde(default)]
        project: Option<String>,
        /// Archived plans too.
        #[serde(default)]
        archived: bool,
    },
    /// Keep a fact for a project's agents: a memory, by an agent or the
    /// person, in `project` or the author's own. `supersedes` names the
    /// memory it replaces; a `standing` one is said first in the profile;
    /// after `forget_after` it is no longer said; one naming `roles` is
    /// said only to their holders and the person. Answers `memory`.
    MemoryAdd {
        from: String,
        #[serde(default)]
        project: Option<String>,
        text: String,
        #[serde(default)]
        links: Vec<crate::Link>,
        #[serde(default)]
        supersedes: Option<String>,
        #[serde(default)]
        standing: bool,
        #[serde(default)]
        forget_after: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        roles: Vec<String>,
        /// When its fact became true, if before now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        valid_from: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// A project's current memories that answer `query`, the best first;
    /// `from` names the project when `project` does not; `as_of` reads
    /// them as they stood then. Answers `memories`, or with
    /// `include_superseded` `memory_history`, the superseded ones that
    /// answer too, each with what replaced it.
    MemorySearch {
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        query: String,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_superseded: bool,
        /// Only memories whose words score at least this (the sum of their
        /// inverse document frequencies); none below it is answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_score: Option<f64>,
    },
    /// What a project's agents should know first, within `max_chars`: its
    /// standing memories, the oldest first, then the others, newest first;
    /// `as_of` as they stood then. Answers `memories`, with `left_out`
    /// naming the standing memories that had no room.
    MemoryProfile {
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        max_chars: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Where the work stands in a project, from the daemon's own records
    /// ([`crate::brief`]): for an agent, in its own project (a `project`
    /// naming another is `forbidden`); for the person (`user`), in the
    /// project `project` names. Answers `brief`.
    Brief {
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// Forget a memory for good: its author's or the person's to do.
    /// Forgetting a retirement brings back the memory it retired, and is
    /// that memory's author's to do as well. Answers `ok`.
    MemoryForget {
        from: String,
        memory: String,
    },
    /// Retire a memory, with a reason: it is no longer said, stays in the
    /// history with who retired it and why, and comes back when the
    /// retirement is forgotten. Anybody working in the memory's project
    /// who can read it may, and the person. Answers `memory` with the
    /// retirement, a record of its own that is never said.
    MemoryRetire {
        from: String,
        memory: String,
        reason: String,
    },
    /// One plan in full, with the cards that carry it out. Answers
    /// `plan`.
    PlanGet {
        plan: String,
    },
    /// Write a plan: a new one when `plan` is absent, else a change to
    /// it. A change to an existing plan's body names the `revision` it
    /// was written from: without one it is refused, and written from an
    /// older one it is refused with what changed since, so no writer
    /// overwrites what another wrote meanwhile without being told.
    /// Answers `plan`.
    PlanSave {
        from: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        plan: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        status: Option<crate::PlanStatus>,
        /// The revision of the plan the body was written from
        /// ([`crate::Plan::revision`], as `plan_get` gave it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
    },
    /// A project's files, or one card's. Answers `files`.
    Files {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        task: Option<String>,
    },
    /// Keep a file in the project: `text`, or `base64` for other bytes
    /// (at most 4 MiB). A name the project has already is a new version
    /// of that file. `task` links it to a card. Answers `file`.
    FilePut {
        from: String,
        #[serde(default)]
        project: Option<String>,
        name: String,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        base64: Option<String>,
        #[serde(default)]
        task: Option<String>,
    },
    /// A file and its bytes: `text` when it reads as text, else
    /// `base64`. Answers `file_content`.
    FileGet {
        file: String,
    },
    /// Link a file to a card, or unlink it. Answers `file`.
    FileLink {
        from: String,
        file: String,
        task: String,
        #[serde(default)]
        unlink: bool,
    },
    /// Delete a file. Its uploader or the person. Answers `ok`.
    FileDelete {
        from: String,
        file: String,
    },
    /// One page of a project's cards, Backlog to Done, oldest first
    /// within a column; archived ones only when asked; from `offset`, at
    /// most `limit` (1–500, 100 by default) and within a page's byte
    /// budget, and `more` says whether the board goes on past them —
    /// the next page starts at `offset + tasks.len()`. Answers `tasks`.
    ///
    /// The filters narrow it: a board, a lane (slug, name or category),
    /// whose it is (`assignee`: an agent, `me` with `agent` naming the
    /// caller, `mine` — the person's and those of the agents they
    /// launched or started, or a calling agent's own — or `none`), only open cards,
    /// words in its key, title or description, a tag. Without a project,
    /// every project's cards.
    Tasks {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        column: Option<crate::Column>,
        #[serde(default)]
        archived: bool,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_tasks_limit")]
        limit: usize,
        #[serde(default)]
        board: Option<String>,
        #[serde(default)]
        lane: Option<String>,
        #[serde(default)]
        assignee: Option<String>,
        /// Who is asking, for `assignee: me` or `mine`.
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        open: bool,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        tag: Option<String>,
    },

    /// Announce a task several agents will attempt, with the measure
    /// that ranks them. The measure is fixed here and never changes.
    ContestOpen {
        agent: String,
        #[serde(default)]
        project: Option<String>,
        task: String,
        metric: crate::Metric,
        /// Entrants beyond the opener; more may join while it is open.
        #[serde(default)]
        entrants: Vec<String>,
        /// Open a channel for the entrants at the same time, which is
        /// where a tie is argued out.
        #[serde(default = "crate::protocol::yes")]
        channel: bool,
    },
    /// Join an open contest.
    ContestEnter {
        agent: String,
        contest: ContestId,
    },
    /// Submit an attempt: the validation that says it works, and the
    /// number it scored. A `validation_seconds` contest ignores `score`
    /// and takes the time from the evidence.
    ContestSubmit {
        agent: String,
        contest: ContestId,
        validation: String,
        #[serde(default)]
        score: Option<f64>,
    },
    /// Contests in a project; open ones unless `all`. One `contest` is
    /// a lookup by id and ignores every other filter.
    Contests {
        #[serde(default)]
        contest: Option<ContestId>,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        all: bool,
    },
    /// Declare the answer. Without `winner` the ranking decides, which
    /// only works when it is not a tie.
    ContestClose {
        agent: String,
        contest: ContestId,
        #[serde(default)]
        winner: Option<String>,
        #[serde(default)]
        resolution: Option<String>,
    },

    Claim {
        agent: String,
        resource: String,
        #[serde(default)]
        mode: LeaseMode,
        /// How much of a `quota:` resource to take. Ignored for every
        /// other kind, which have no quantity to spend.
        #[serde(default)]
        amount: Option<u64>,
        #[serde(default = "default_ttl")]
        ttl_secs: u64,
        #[serde(default)]
        note: Option<String>,
        /// Seconds to wait for a conflicting lease to clear before giving
        /// up; 0 reports the conflict immediately.
        #[serde(default)]
        wait_secs: u64,
        /// Where a wait stands in the queue: higher is served first,
        /// arrival decides among equals, and a ring of waits is broken at
        /// the lowest. From -9 to 9; anything else is refused (`invalid`).
        /// Only a claim that waits has a place for it to order.
        #[serde(default)]
        priority: crate::wait::Priority,
        /// Taken by an adapter on the agent's behalf for the edit in hand
        /// — the hooks adapter's per-file lease — rather than asked for.
        /// A turn's end releases these and only these; a lease the agent
        /// asked for holds until it releases it or the TTL runs out.
        #[serde(default)]
        automatic: bool,
        /// Who inside the agent's session takes it, where a session is
        /// several agents in one process (a Claude Code in-process
        /// teammate's id, from its hooks). Kept on the lease and named in
        /// a refusal; never an agent of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// Only a new lease will do: a lease the agent already holds that
        /// would stop another agent (the same resource, one over or under
        /// it, a conflicting mode) is in this claim's way too, and nothing
        /// is renewed. Answered `conflict` at once, with `details.own`,
        /// however long the claim would wait: the agent is not queued
        /// behind itself. For a resource one process at a time may use,
        /// whoever its workers claim as. A daemon that does not list
        /// [`FEATURE_FRESH_CLAIM`] in `pong.features` ignores this field
        /// and renews: ask before relying on it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fresh: bool,
    },
    Renew {
        agent: String,
        lease: LeaseId,
        #[serde(default = "default_ttl")]
        ttl_secs: u64,
    },
    Release {
        agent: String,
        lease: LeaseId,
        /// What changed and why, for the journal; synthesised from the
        /// ledger when absent.
        #[serde(default)]
        summary: Option<String>,
        /// `explicit` (the default) is journaled even when nothing was
        /// held; `transcript` only describes leases actually released.
        #[serde(default)]
        summary_source: SummarySource,
    },
    /// Release the leases an agent holds on exactly this resource, named
    /// as `claim` takes it (a `path:`, or a `file:` alias the daemon turns
    /// into the same physical path). A lease over or under the resource is
    /// another resource's and is left alone: which lease a name stands for
    /// is the daemon's to say, since only it knows a resource's own
    /// spelling. Answers `leases` with what was released, `not_found` when
    /// the agent holds none there.
    ReleaseResource {
        agent: String,
        resource: String,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        summary_source: SummarySource,
    },
    /// Release every lease an agent holds; the reply lists them.
    ReleaseAll {
        agent: String,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        summary_source: SummarySource,
        /// Only the leases an adapter took automatically; what the agent
        /// asked for stays held. The hooks adapter's turn-end release.
        #[serde(default)]
        only_automatic: bool,
        /// Whose turn ended inside the agent's session, where a session
        /// is several agents in one process (a Claude Code in-process
        /// teammate's id, from its hooks): only the leases that teammate
        /// owns are released. None, or one that names no teammate, is
        /// the session itself, and every lease of the agent is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },
    /// Ask whoever holds leases overlapping `resource` to let go of them:
    /// each holder gets a `release_request` message naming the resource,
    /// the leases and the reason, and the request is kept until it is
    /// answered or a day passes. A pending request from the same agent to
    /// the same holder for the same resource is answered again rather
    /// than sent twice. Answers `release_requests`, one per holder;
    /// `not_found` when nobody else holds it.
    RequestRelease {
        from: String,
        resource: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// The holder answers a release request by its message id. `accept`
    /// releases the request's leases the holder still has, on its behalf,
    /// journaled with `text` as the summary; a decline sends `text` as the
    /// reason. Either way the requester gets a `release_response` message
    /// in reply to its request. Answers `release_request`, with the
    /// answer filled in; `forbidden` for anyone but the holder.
    RespondRelease {
        from: String,
        request: MessageId,
        accept: bool,
        #[serde(default)]
        text: Option<String>,
    },
    /// Append a free-text note to the journal of the agent's project.
    JournalAdd {
        agent: String,
        summary: String,
    },
    /// Journal entries for a project: newest `limit` matching, oldest
    /// first. `project` is an id prefix or an absolute path inside it.
    Journal {
        project: String,
        #[serde(default)]
        since_seq: Option<u64>,
        #[serde(default)]
        until_seq: Option<u64>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        /// A path (absolute, or relative to the checkout); a directory
        /// matches entries touching anything beneath it.
        #[serde(default)]
        path: Option<String>,
        /// Full-text search over summaries.
        #[serde(default)]
        grep: Option<String>,
        #[serde(default = "default_changes_limit")]
        limit: usize,
        /// Render a digest for a reader instead of listing: what is after
        /// the reader's cursor (or `since_seq` when given), within a
        /// budget. Only the project and `since_seq` apply alongside it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<DigestRequest>,
    },
    /// Paths changed in more than one physical checkout of a project:
    /// what will collide when the branches meet. With `agent`, only the
    /// overlaps involving that agent's checkout; an empty `project` then
    /// means the agent's own.
    Overlap {
        project: String,
        #[serde(default)]
        since_seq: Option<u64>,
        #[serde(default)]
        agent: Option<String>,
    },
    /// What a reader can read: every conversation with its unread count,
    /// for a project (an id prefix or an absolute path inside it) or, when
    /// absent, everywhere. The reader is the person unless `reader` names
    /// an agent. Answers `conversations`.
    Conversations {
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        reader: Option<String>,
    },
    /// Where one of the person's messages stands with each agent it was
    /// queued for. Answers `delivery`; empty for anyone else's message.
    Delivery {
        message: crate::MessageId,
    },
    /// The newest `limit` archived messages of one conversation before
    /// `before_seq`, oldest first, each thread root with its reply count.
    /// Answers `history`.
    History {
        conversation: crate::ConversationId,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default = "default_history_limit")]
        limit: usize,
    },
    /// A thread: one root and the replies under it, in its conversation,
    /// after `after_seq`, at most `limit`; page by the last reply's seq.
    /// Answers `thread`.
    Thread {
        message: MessageId,
        #[serde(default)]
        after_seq: Option<u64>,
        #[serde(default = "default_history_limit")]
        limit: usize,
    },
    /// A reader has read a conversation through an archived seq: the
    /// cursor moves forward, never back, and only the reader's own queued
    /// rows in that conversation are acknowledged. Answers `ok`.
    MarkRead {
        conversation: crate::ConversationId,
        through: u64,
        #[serde(default)]
        reader: Option<String>,
    },
    /// Archived messages whose text matches, newest first, before
    /// `before_seq`, within a project's conversations when given.
    /// Answers `history`.
    SearchMessages {
        query: String,
        #[serde(default)]
        project: Option<String>,
        /// Whose search: the person unless an agent is named; only what
        /// that reader could list is searched.
        #[serde(default)]
        reader: Option<String>,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default = "default_history_limit")]
        limit: usize,
    },
    /// Channels of a project: the rooms agents share when they turn out to
    /// be on the same work. An empty `project` means the agent's own.
    Channels {
        #[serde(default)]
        project: String,
        /// Include closed channels that have not been pruned.
        #[serde(default)]
        all: bool,
        /// Only channels this agent is in.
        #[serde(default)]
        agent: Option<String>,
    },
    /// Open a channel deliberately, rather than wait for the ledger to
    /// show two checkouts on one path. Members default to every other live
    /// agent in the project.
    ChannelOpen {
        agent: String,
        task: String,
        #[serde(default)]
        members: Vec<String>,
        /// The `#name` people will use; made from the task when absent.
        #[serde(default)]
        name: Option<String>,
        /// The project the channel belongs to, for an opener that is in
        /// none or in another: a person opening a room from the app names
        /// the project they are looking at. An agent's own project when
        /// absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// A current member adds one live agent to an open named channel.
    /// Repeating an invitation for a member is a no-op.
    ChannelInvite {
        agent: String,
        channel: String,
        member: String,
    },
    /// The work is final: close the channel and tell its members. Closed
    /// channels are pruned by `channel_prune`.
    ChannelClose {
        agent: String,
        channel: String,
        #[serde(default)]
        resolution: Option<String>,
    },
    /// Drop closed channels that have been closed longer than this. An
    /// empty `project` prunes every project.
    ChannelPrune {
        #[serde(default)]
        project: String,
        #[serde(default = "default_channel_retention")]
        before_secs: u64,
    },
    /// Ask a channel's other members to review this agent's work.
    ReviewRequest {
        agent: String,
        channel: String,
        #[serde(default)]
        note: Option<String>,
    },
    /// Give a verdict on another member's work. `of` defaults to whoever
    /// asked the channel for review last.
    Review {
        agent: String,
        channel: String,
        #[serde(default)]
        of: Option<String>,
        /// `approve`, `changes`, or `comment`.
        verdict: String,
        #[serde(default)]
        note: Option<String>,
    },
    /// A reviewer's word on a branch at the commit it read: `pass`,
    /// `changes` or `none` (the older `approve` and `comment` are still
    /// read), with how many findings of each severity it raised
    /// (`important`, `nit`, `pre_existing`; none given means zero of
    /// each). Given by an agent holding a role in the project, or by the
    /// person. Answers `code_verdict`.
    CodeVerdict {
        agent: String,
        #[serde(default)]
        project: Option<String>,
        branch: String,
        /// The full id of the commit the reviewer read.
        head: String,
        /// The commit an earlier review read, when this one read only
        /// what came after it.
        #[serde(default)]
        from: Option<String>,
        verdict: String,
        #[serde(default)]
        findings: crate::gate::Findings,
        /// Whether `findings` was stated: a client that knows this always
        /// says (`true` with counts, `false` without); absent, from an
        /// older client, the verdict's counts are kept as `unknown`.
        #[serde(default)]
        findings_stated: Option<bool>,
        /// When the reviewer says its review started, for the window its
        /// model evidence is observed in; absent, the window is inferred.
        #[serde(default)]
        since: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Every retained verdict on a branch, in the order they were given
    /// (`seq`), with the marks that set any aside. A project keeps at most
    /// 2000 verdicts and forgets the oldest that stand for nobody, so an
    /// absent round proves nothing. Answers `verdicts`.
    Verdicts {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        project: Option<String>,
        branch: String,
    },
    /// The retained receipts of commits witnessed on a branch (by its name
    /// or full ref) in `agent`'s project, or `project`: oldest first by
    /// their place in the project's order, after `after`, at most `limit`
    /// (and never more than 200), with what they cannot establish. Answers
    /// `authorship`.
    Authorship {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        project: Option<String>,
        branch: String,
        #[serde(default)]
        after: Option<u64>,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Record a local gate run (`scripts/verify.sh check`, `quick` or
    /// `test`) as its runner reported it. `agent` is the caller the run
    /// was started for, when it was known: absent, the run's `by` is
    /// unstated, never the person. `runner` is the temporary agent the run
    /// registered to hold the build slot, kept apart from `agent`. The same
    /// `run_key` with the same report and requester answers the first
    /// record; with anything else, `conflict`. Answers `gate_run`.
    RecordGateRun {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        runner: Option<String>,
        run: crate::verification::GateRunReport,
    },
    /// The recorded local gate runs, newest first, of `agent`'s project (or
    /// `project`), for a branch or a head when given. Only the
    /// newest 500 of a project are kept, so absence proves nothing.
    /// Answers `gate_runs`.
    GateRuns {
        /// The caller, whose project is read when `project` is absent.
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        head: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Whether a branch at a commit may land: approved at exactly that
    /// commit by a holder of `role` (`reviewer` when absent) or the person,
    /// with nobody asking for changes. A departed reviewer's request for
    /// changes is set aside at the role's gate here, once a holder of the
    /// role or the person passed that commit or a later one after it, and
    /// the lift kept on the verdict. Answers `review_gate`.
    ReviewGate {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        project: Option<String>,
        branch: String,
        head: String,
        #[serde(default)]
        role: Option<String>,
    },
    /// The person sets a verdict aside, so that it counts at no gate:
    /// the way out when a reviewer asked for changes and is gone with no
    /// successor's pass to lift it. Answers `code_verdict` with the
    /// verdict as marked.
    SupersedeVerdict {
        agent: String,
        #[serde(default)]
        project: Option<String>,
        /// The verdict's id.
        verdict: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Attach a terminal to a managed agent that was given one. The reply
    /// is a stream of `output`; the client may then send `attach_input`
    /// and `attach_resize` on the same connection, and closing it detaches
    /// without disturbing the agent.
    Attach {
        agent: String,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    /// Keystrokes for an attached agent's terminal, base64 because they
    /// are bytes and not text.
    AttachInput {
        data: String,
    },
    /// The attached window changed size.
    AttachResize {
        cols: u16,
        rows: u16,
    },
    /// Drop journal entries of a project below `before_seq`, or older than
    /// `older_than_secs`; at least one is required.
    JournalPrune {
        project: String,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default)]
        older_than_secs: Option<u64>,
    },
    /// Delete checkpoints older than `older_than_secs` whose sessions have
    /// finished, with any handoff bundle carrying them. Live sessions'
    /// checkpoints are never touched.
    CheckpointPrune {
        #[serde(default)]
        agent: Option<String>,
        older_than_secs: u64,
    },
    /// Reclaim disk freed by pruning: SQLite `VACUUM` on the state database.
    /// The daemon answers nothing else while it runs, so it is refused while
    /// sessions are live unless `force` says their pause is acceptable.
    Vacuum {
        #[serde(default)]
        force: bool,
    },
    Leases {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        resource: Option<String>,
    },
    /// A webhook sink's delivery log: its newest `limit` attempts (see
    /// [`crate::webhook::log_limit`]), oldest first.
    WebhookDeliveries {
        webhook: String,
        #[serde(default)]
        limit: Option<usize>,
    },

    /// Replay the last `replay` stored events, then stream new ones until
    /// the connection closes.
    Events {
        #[serde(default)]
        replay: usize,
        /// Send EventsReady once subscribed, before replay or live events.
        #[serde(default)]
        ready: bool,
    },
    /// Subscribe at the current durable head, or resume after a complete cursor.
    /// Missing, changed or excessive history fails explicitly before readiness.
    ResumeEvents {
        #[serde(default)]
        after: Option<crate::EventCursor>,
    },
    /// Replay the last `tail` log lines of an agent, then keep streaming
    /// while `follow` and the agent is alive.
    Logs {
        agent: String,
        #[serde(default)]
        follow: bool,
        #[serde(default = "default_tail")]
        tail: usize,
    },
}

/// A board page: enough for a real board at once, and bounded in bytes
/// as well as cards so a page of long cards never fills a frame.
pub const TASKS_LIMIT: usize = 100;
pub const TASKS_LIMIT_MAX: usize = 500;
/// The serialised cards of one page stay under this many bytes; a page
/// holds at least one card whatever its size.
pub const TASKS_PAGE_BYTES: usize = 768 * 1024;

fn default_board_template() -> String {
    "classic".to_owned()
}

/// One card of a batch: what `TaskCreate` takes, and a `ref` the others
/// in the batch name it by.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchCard {
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub title: String,
    pub acceptance: String,
    pub description: String,
    pub lane: Option<String>,
    pub priority: Option<crate::Priority>,
    pub size: Option<crate::Size>,
    pub due: Option<chrono::NaiveDate>,
    pub external_blocker: String,
    /// A ref in the batch, or a card already on the board.
    pub parent: Option<String>,
    /// Refs in the batch, or cards already on the board.
    pub blocked_by: Vec<String>,
    pub tags: Vec<String>,
    pub links: Vec<crate::Link>,
    /// The plan it carries out, by id or title.
    pub plan: Option<String>,
}

fn default_tasks_limit() -> usize {
    TASKS_LIMIT
}

/// A search answers at most this many cards unless asked for fewer.
pub const SEARCH_LIMIT: usize = 20;

fn default_search_limit() -> usize {
    SEARCH_LIMIT
}

fn default_history_limit() -> usize {
    100
}

fn default_ttl() -> u64 {
    DEFAULT_LEASE_TTL_SECS
}

fn default_tail() -> usize {
    100
}

/// Terminal bytes as a protocol frame carries them. Base64 rather than a
/// string because a terminal emits escape sequences and partial UTF-8,
/// and rather than an array of numbers because that is four times the
/// size for the same bytes.
pub fn encode_bytes(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The other direction; malformed input decodes to nothing rather than
/// killing the stream.
pub fn decode_bytes(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// Closed channels older than this are pruned by default: a fortnight,
/// long enough to read back why something landed.
fn default_channel_retention() -> u64 {
    14 * 24 * 60 * 60
}

fn default_changes_limit() -> usize {
    50
}

/// Long enough for a person to notice a notification and type a reply,
/// short enough that a forgotten question does not pin a connection open
/// for the rest of the day.
fn default_ask_timeout() -> u64 {
    300
}

/// A contest wants a room by default: a tie has to be argued somewhere.
pub(crate) fn yes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    Ambiguous,
    Conflict,
    NameTaken,
    Forbidden,
    Invalid,
    Internal,
    StorageUnavailable,
    /// Event continuity cannot be proved. Never substitute a fresh subscription
    /// when pending work depends on the missing history.
    EventHistoryLost,
    /// Accepted work already fills a recipient's queue. Nothing was published;
    /// acknowledge existing messages before retrying this submission.
    Backpressure,
    EngineUnavailable,
    BuildFailed,
    /// A part of the daemon is off — the restricted container endpoint
    /// could not be served — so what needs it is refused, not broken.
    Unavailable,
    /// The caller waited as long as it asked to and the thing it waited
    /// for did not happen. Nothing failed; nobody answered yet.
    Timeout,
    /// The owner explicitly cancelled the pending operation.
    Cancelled,
    /// The daemon is handing coordination to a successor: this request
    /// was not applied. Retry it against the daemon that answers next;
    /// nothing from it was accepted, so nothing needs undoing.
    Transferring,
    /// Startup ended before this request was admitted. Safe to retry.
    StartupFailed,
    /// Waiting for this would close a cycle: every agent in it is
    /// waiting for something another member holds, so none could ever
    /// proceed. `details.cycle` says who and what.
    Deadlock,
    /// The project is paused: the person asked its agents to hold, so a
    /// new lease is refused until they lift it. `details.reason` is the
    /// person's words.
    Paused,
    /// The request acts as an agent, and the process that sent it runs
    /// inside another agent's session, or cannot be traced: an agent acts
    /// only as itself. A sender outside every agent's session (the app,
    /// the person's own terminal) acts as the person and is let through.
    /// `details` names the agent (`agent`, `name`). A `register` is refused
    /// it too when its `pid` names a process its sender may not name —
    /// neither the sender, one of its parents nor a process it started, or
    /// a process another agent holds — and the sender is not the person's;
    /// `details` then carries the `pid`, and the `agent` and `name` holding
    /// it when one does.
    IdentityMismatch,
    /// The command could not be started: its program is missing or not
    /// executable, or tmux itself could not be started to run it. Nothing
    /// runs; a record made for it is ended with the reason.
    LaunchFailed,
    /// The change may have been made but could not be confirmed (a merge
    /// whose new head could not be read; a launch whose command may have
    /// started before its session failed): look before retrying, as a retry
    /// could do it twice.
    Unconfirmed,
}

// A response is built once and serialised at once, so the size gap between
// `Agent` (a whole record) and `Ok` never matters; boxing would only add
// ceremony at every construction and match site.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// A short-lived admission hold for exactly this daemon generation.
    DaemonStopPrepared {
        ticket: String,
        running: usize,
        managed: usize,
    },
    /// Includes optional coverage.tracking byte capacity and refusal coverage;
    /// older reports omit it, which does not establish bounded tracking.
    Usage {
        #[serde(flatten)]
        report: crate::usage::report::Report,
    },
    ImageBuild {
        build: crate::ImageBuild,
    },
    ImageBuilds {
        builds: Vec<crate::ImageBuild>,
    },
    Worktree {
        path: std::path::PathBuf,
        branch: String,
        /// What became of each `seed_build` directory, in the order named.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        seeded: Vec<crate::seed::Seeded>,
        /// Why commits made there with git alone are not witnessed (no
        /// post-commit hook reports them); absent when they are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unwitnessed: Option<String>,
    },
    /// What became of a commit a worktree's post-commit hook reported:
    /// recorded as `agent`'s on `branch` (a full ref), or why not.
    CommitWitnessed {
        recorded: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Diff {
        text: String,
    },
    WorktreeRemoved {
        path: std::path::PathBuf,
        branch_removed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    RepoClean {
        report: crate::repo::RepoCleanReport,
    },
    CodeVerdict {
        verdict: crate::gate::CodeVerdict,
    },
    Verdicts {
        /// The project that answered, including an empty history. Older peers omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<crate::ProjectId>,
        verdicts: Vec<crate::gate::CodeVerdict>,
        /// How many verdicts a project keeps.
        retained: usize,
    },
    Authorship {
        project: crate::ProjectId,
        /// The full ref read, `refs/heads/<name>`.
        branch: String,
        receipts: Vec<crate::gate::AuthorshipReceipt>,
        /// Where the next page starts (`after`), when there is one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<u64>,
        coverage: crate::gate::AuthorshipCoverage,
    },
    GateRun {
        run: crate::verification::GateRun,
    },
    GateRuns {
        runs: Vec<crate::verification::GateRun>,
        /// How many runs a project keeps: older ones are gone.
        retained: usize,
    },
    ReviewGate {
        /// The project that answered, even when no verdict stands. Older peers omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<crate::ProjectId>,
        gate: crate::gate::Gate,
        /// The branch's verdicts that would count at this gate but are
        /// superseded there, each with its marks: who set it aside, why
        /// and for which role.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        superseded: Vec<crate::gate::CodeVerdict>,
    },
    BranchReview {
        review: crate::review::Review,
    },
    BranchMerged {
        target: String,
        commit: String,
    },
    Committed {
        /// The commit that was made.
        head: String,
        /// The branch it was made on, when the checkout is on one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// How many paths it carries.
        files: usize,
        /// Whether the branch was pushed, which only `push` asks for.
        pushed: bool,
    },
    Integration {
        source_head: String,
        applied: bool,
        clean: bool,
        text: String,
    },
    Access {
        grant: String,
        token: String,
        socket: std::path::PathBuf,
        expires_at: chrono::DateTime<chrono::Utc>,
    },

    Checkpoint {
        checkpoint: crate::Checkpoint,
    },
    Checkpoints {
        checkpoints: Vec<crate::Checkpoint>,
    },
    Handoff {
        bundle: HandoffBundle,
    },
    Handoffs {
        bundles: Vec<HandoffBundle>,
    },
    Recovery {
        recovery: crate::Recovery,
    },
    Validation {
        validation: crate::Validation,
        passed: bool,
    },
    Validations {
        validations: Vec<crate::Validation>,
    },

    Reads {
        reads: Vec<crate::ReadMark>,
    },
    Stale {
        stale: Vec<crate::StalePath>,
    },

    Pong {
        /// Only the host probes are available while owners are returning.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        starting: bool,
        version: String,
        uptime_secs: u64,
        /// The restricted container endpoint's socket while it is serving;
        /// absent when it is off or still starting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restricted: Option<std::path::PathBuf>,
        /// The serving daemon's process, and the executable it runs from:
        /// after a reload these say which release actually serves, which
        /// the version alone cannot when two releases share one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        executable: Option<std::path::PathBuf>,
        /// The experimental switches as this daemon applies them, from its
        /// `agentd.toml` and environment, so `daemon status` can say how
        /// each stands and a bridge or hook follows the daemon's word.
        /// Absent from a daemon older than the switches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        experimental: Option<crate::config::ExperimentalConfig>,
        /// How the opt-in judge stands (`[judge]` in `agentd.toml`): off,
        /// on with its calls in the last minute, or why it cannot run.
        /// Absent from a daemon older than the judge.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge: Option<crate::judgment::JudgeStatus>,
        /// What this daemon knows how to do beyond what every daemon does
        /// ([`FEATURES`]). A request field a daemon does not know is one it
        /// ignores without a word, so a client that depends on such a field
        /// being honoured asks here first: a name that is missing means the
        /// daemon would do the old thing. Empty from a daemon older than
        /// the list.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        /// This daemon's authority over coordination state. Absent from a
        /// daemon older than the word.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authority: Option<DaemonAuthority>,
    },
    DaemonProcess {
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<chrono::DateTime<chrono::Utc>>,
        /// The process a handover in flight names as the next daemon, and
        /// its birth as read when it was named.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        successor: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        successor_started_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    Agent {
        agent: AgentRecord,
    },
    /// How a standby ended (`standby`).
    Standby {
        ended: crate::agent::StandbyEnd,
        /// Set when a wait ran out with listening left: until when the
        /// session goes on standing by, which the hook carries on with a
        /// turn that asks nothing of the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listening_until: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The answer to `restarts`: for every agent asked about, live ones
    /// too, its restart view and the run it was read against, from one
    /// hold. A reader joins each to the record it shows by that run; an
    /// agent missing from it, a run that differs, or a daemon that does
    /// not know the request (and refuses it) is unknown.
    Restarts {
        outlooks: BTreeMap<AgentId, crate::restart::Outlook>,
    },
    Agents {
        agents: Vec<AgentRecord>,
        /// Exact former IDs for the returned records. Historical attribution
        /// remains unchanged; clients use these only for current navigation.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        aliases: BTreeMap<AgentId, AgentId>,
    },
    Processes {
        processes: Vec<DiscoveredProcess>,
    },
    Runtimes {
        runtimes: Vec<crate::RuntimeInfo>,
    },
    Changes {
        changes: Vec<Change>,
    },
    Overlap {
        overlaps: Vec<crate::Overlap>,
    },
    /// `subscribers` is how many live subscriptions were notified; queued
    /// inbox delivery is not counted.
    Sent {
        message: MessageId,
        subscribers: usize,
        /// Snapshot of the exact queued recipients, not a receipt or idle-wake proof.
        /// Older daemons omit it; clients must keep that state unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipient_readiness: Option<crate::SendReadiness>,
    },
    /// A `send`, `ask` or `post_question` the recipients' project holds for
    /// the person (inbound trust `hold`): `message` is the sender's
    /// message, kept whole and delivered to nobody yet; `question` is the
    /// card put to the person, whose answer `Release` delivers it as sent
    /// and `Drop` discards it. No answer comes back to an `ask` held this
    /// way: its question reaches its recipient as an ordinary message if
    /// released.
    Held {
        message: MessageId,
        question: MessageId,
    },
    Message {
        message: Envelope,
        /// A topic message's sequence in the topic log, for a later
        /// `subscribe {after_seq}`. Absent for every other message, and
        /// from older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
    Messages {
        messages: Vec<Envelope>,
    },
    /// A bound controller's read of the queue: every queued message, and
    /// which of them a legacy reader had already been offered before the
    /// binding, so the controller reconciles those against the provider
    /// before enqueueing them anywhere.
    InputBatch {
        agent: AgentId,
        messages: Vec<Envelope>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        uncertain: Vec<MessageId>,
        /// This daemon settles how an answer travels: an answer in
        /// `messages` that is not `uncertain` is for the queue; one a
        /// synchronous `ask` was handed appears only flagged `uncertain`,
        /// for the controller to settle against the provider's own record
        /// of the tool call, and never while the `ask` is still waiting.
        /// Absent from older daemons.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        answers_routed: bool,
    },
    /// A legacy consumer asked for input that belongs to someone else: the
    /// agent's queue is consumed by its bound controller or its managed
    /// bridge. Not an error; there is nothing for the caller to deliver.
    InputOwned {
        agent: AgentId,
        /// `controller` or `bridge`.
        owner: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controller: Option<crate::ProcessIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The outcome of `resume_input`: the prior record, canonical now for
    /// the retired caller's id too, with its binding on the new generation.
    InputResumed {
        agent: AgentId,
        retired: AgentId,
        binding: crate::InputBinding,
    },
    /// The outcome of `bind_input`.
    InputBound {
        agent: AgentId,
        binding: crate::InputBinding,
        /// A controller took over an existing binding with its token,
        /// rather than making a new one.
        resumed: bool,
    },
    InputWaiting {
        agent: AgentId,
        blocked_by: AgentId,
        availability: crate::ProviderAvailability,
        queued: usize,
    },
    /// The reply to an `ask`: what was said, and who said it. `from` is
    /// `agentd` and `default` true when nobody answered and the question's
    /// stale rule chose its default option.
    Answer {
        message: MessageId,
        from: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        other: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        default: bool,
    },
    Questions {
        questions: Vec<crate::Question>,
    },
    SecretReview {
        review: crate::secret::SecretReview,
    },
    SecretReviews {
        reviews: Vec<crate::secret::SecretReview>,
    },
    SecretReply {
        reply: crate::secret::SecretReply,
    },
    /// Each row can also carry held_cards (id, key, until). Omitted
    /// when no current hold can be shown for that agent.
    Activity {
        activity: Vec<crate::AgentActivity>,
    },
    Waiting {
        waiting: Vec<crate::Waiter>,
    },
    Task {
        task: crate::Task,
    },
    /// A card in full (`task_get`, a successful pull).
    TaskDetail {
        task: crate::Task,
        /// The board it is on.
        board: crate::Board,
        #[serde(default)]
        comments: Vec<crate::Comment>,
        /// Newest last, at most the last hundred.
        #[serde(default)]
        history: Vec<crate::TaskEntry>,
        /// The cards it waits on, as they are now.
        #[serde(default)]
        blockers: Vec<crate::Task>,
        /// The cards that are part of it.
        #[serde(default)]
        children: Vec<crate::Task>,
        /// The `task:<id>` lease a pull took.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<crate::Lease>,
        /// The plan it carries out, without its body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<crate::Plan>,
        /// The project's files linked to it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<crate::ProjectFile>,
        /// Its stays and time in each lane, from its whole history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        times: Option<crate::CardTimes>,
        /// What the card has cost to date: the retained usage recorded
        /// while an agent held it, as one usage row keyed by the card
        /// (tokens with coverage, the provider-reported estimated cost where it said one).
        /// Absent when no retained sample was made under the card.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<crate::usage::report::Row>,
    },
    /// A pull with no card named found none to take: what is in the pull
    /// source, how many are held by others and how many wait on
    /// something. Not an error.
    NothingReady {
        project: crate::ProjectId,
        board: String,
        source: String,
        total: usize,
        held: usize,
        blocked: usize,
    },
    /// A batch filed: the cards, and each ref's key.
    TaskBatch {
        tasks: Vec<crate::Task>,
        #[serde(default)]
        refs: std::collections::BTreeMap<String, String>,
    },
    Comment {
        comment: crate::Comment,
    },
    Boards {
        boards: Vec<crate::Board>,
    },
    Board {
        board: crate::Board,
    },
    /// Cards taken off the board at once.
    Archived {
        count: usize,
    },
    Rules {
        rules: Vec<crate::Rule>,
    },
    Rule {
        rule: crate::Rule,
    },
    Tags {
        tags: Vec<crate::Tag>,
    },
    Tag {
        tag: crate::Tag,
    },
    RoleCatalog {
        roles: Vec<crate::RoleDef>,
    },
    RoleDef {
        role: crate::RoleDef,
    },
    Crew {
        crew: crate::crew::CrewView,
    },
    Plans {
        plans: Vec<crate::Plan>,
    },
    Memory {
        memory: crate::memory::Memory,
        /// From `memory_add` when the judge's `memories` judgment is on: the
        /// current memories this one may replace, the likeliest first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        may_supersede: Vec<crate::memory::MaySupersede>,
        /// From `memory_add`: what came of asking, so a client can tell a
        /// suggestion nobody made from one nobody could make.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggestion: Option<crate::memory::Suggestion>,
        /// From `memory_add` of a standing memory that has no room in what
        /// a new session is told ([`crate::memory::SESSION_PROFILE_CHARS`]):
        /// how full that profile is, so the adder knows a session will meet
        /// this memory by its first words only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left_out: Option<crate::memory::NoRoom>,
    },
    /// From `brief`: what its reader is told, as [`crate::brief::render`]
    /// says it.
    Brief {
        brief: crate::brief::Brief,
    },
    Memories {
        memories: Vec<crate::memory::Memory>,
        /// From `memory_profile`: the standing memories that had no room
        /// in it, by their first words, the oldest first. A client says
        /// them after the profile so that none goes untold in silence.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        left_out: Vec<crate::memory::LeftOut>,
    },
    /// Memories with their history: `replaced` names, for each superseded
    /// one, what replaced it.
    MemoryHistory {
        memories: Vec<crate::memory::Memory>,
        replaced: std::collections::BTreeMap<String, crate::memory::Replaced>,
    },
    /// A plan in full, and the cards that carry it out.
    Plan {
        plan: crate::Plan,
        #[serde(default)]
        tasks: Vec<crate::Task>,
    },
    Files {
        files: Vec<crate::ProjectFile>,
    },
    File {
        file: crate::ProjectFile,
    },
    /// A file and its bytes: `text`, or `base64` when they are not text.
    FileContent {
        file: crate::ProjectFile,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base64: Option<String>,
    },
    Tasks {
        tasks: Vec<crate::Task>,
        /// The board goes on past this page: ask again from
        /// `offset + tasks.len()`.
        #[serde(default)]
        more: bool,
        /// Each card's time in its lanes (`timing::card_times`), by card;
        /// none from a search. A list summary can include the prior
        /// ordinary lane and the first open prerequisite with the
        /// number of further open ones, even outside this page.
        /// Optional work facts give the number of requests for changes,
        /// whether one stands and whether the holder has an edit lease.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        times: Vec<crate::CardTimes>,
    },
    Pause {
        pause: crate::Pause,
        /// Snapshot of the project's live recipients that need input attention
        /// for the `pause` notice; absent from older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        readiness: Option<crate::SendReadiness>,
    },
    Pauses {
        pauses: Vec<crate::Pause>,
    },
    Contest {
        contest: crate::Contest,
        standing: crate::Standing,
    },
    Contests {
        contests: Vec<crate::Contest>,
    },
    Lease {
        lease: Lease,
    },
    Leases {
        leases: Vec<Lease>,
    },
    /// The requests `request_release` made, one per holder.
    ReleaseRequests {
        requests: Vec<crate::ReleaseRequest>,
    },
    /// One release request, answered.
    ReleaseRequest {
        request: crate::ReleaseRequest,
    },
    WebhookDeliveries {
        webhook: String,
        attempts: Vec<crate::WebhookAttempt>,
    },
    Journal {
        project: crate::ProjectId,
        entries: Vec<JournalEntry>,
        /// Durable project head at the same snapshot, including pruned entries.
        /// Absent on older daemons; readers must not infer it from an empty list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_seq: Option<u64>,
    },
    JournalEntry {
        entry: JournalEntry,
    },
    Digest {
        project: crate::ProjectId,
        digest: Digest,
    },
    Channel {
        channel: crate::Channel,
    },
    /// Bytes an attached agent's terminal produced, base64 encoded.
    Output {
        data: String,
    },
    Channels {
        channels: Vec<crate::Channel>,
    },
    Conversations {
        conversations: Vec<crate::ConversationSummary>,
    },
    History {
        messages: Vec<crate::ArchivedMessage>,
    },
    Delivery {
        message: crate::MessageId,
        recipients: Vec<crate::delivery::Recipient>,
    },
    Thread {
        root: crate::ArchivedMessage,
        replies: Vec<crate::ArchivedMessage>,
    },
    Pruned {
        removed: usize,
    },
    /// The state database's size before and after `vacuum`.
    Vacuumed {
        before_bytes: u64,
        after_bytes: u64,
    },
    /// The requested events subscription is active; a snapshot can now begin.
    EventsReady,
    /// Subscription and history validation succeeded. Replay follows this cursor.
    EventsReadyAt {
        cursor: crate::EventCursor,
    },
    /// A contiguous event and its complete resumable position.
    EventAt {
        cursor: crate::EventCursor,
        event: Event,
    },
    /// The validated replay is complete through this cursor. Live events follow.
    EventsCaughtUp {
        cursor: crate::EventCursor,
    },
    Event {
        event: Event,
    },
    Log {
        line: String,
    },
    /// A live stream skipped messages; events can be recovered with replay.
    Lagged {
        skipped: u64,
        /// Not a live lag: a subscribe's bounded topic replay left out this
        /// many kept topic messages, the oldest, before the ones it replays.
        /// Absent (false) for a live lag, and from older daemons.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replay: bool,
    },
    Ok,
    /// Terminates a stream that finished on the daemon's side.
    End,
    Error {
        code: ErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
}

impl Response {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// An [`ErrorCode::Invalid`] refusal: the request itself is wrong.
    pub fn invalid(message: impl std::fmt::Display) -> Self {
        Self::error(ErrorCode::Invalid, message.to_string())
    }

    /// An [`ErrorCode::NotFound`] refusal: nothing is what the request names.
    pub fn not_found(message: impl std::fmt::Display) -> Self {
        Self::error(ErrorCode::NotFound, message.to_string())
    }

    /// An [`ErrorCode::Internal`] failure: the daemon's own side went wrong.
    pub fn internal(message: impl std::fmt::Display) -> Self {
        Self::error(ErrorCode::Internal, message.to_string())
    }

    /// An [`ErrorCode::Unavailable`] refusal: not now, for the reason given.
    pub fn unavailable(message: impl std::fmt::Display) -> Self {
        Self::error(ErrorCode::Unavailable, message.to_string())
    }
}

fn validation_timeout() -> u64 {
    300
}

fn access_ttl() -> u64 {
    3600
}

fn default_human() -> String {
    crate::HUMAN.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pong_says_its_authority_and_tolerates_none_or_a_newer_word() {
        for (authority, word) in [
            (DaemonAuthority::Serving, "serving"),
            (DaemonAuthority::Offering, "offering"),
            (DaemonAuthority::Candidate, "candidate"),
            (DaemonAuthority::Transferred, "transferred"),
            (DaemonAuthority::StorageFailed, "storage_failed"),
        ] {
            assert_eq!(serde_json::to_value(authority).unwrap(), word);
            assert_eq!(
                serde_json::from_value::<DaemonAuthority>(serde_json::json!(word)).unwrap(),
                authority
            );
        }
        let pong = |extra: &str| {
            serde_json::from_str::<Response>(&format!(
                r#"{{"type":"pong","version":"1","uptime_secs":2{extra}}}"#
            ))
            .unwrap()
        };
        assert!(matches!(
            pong(""),
            Response::Pong {
                authority: None,
                ..
            }
        ));
        assert!(matches!(
            pong(r#","authority":"candidate""#),
            Response::Pong {
                authority: Some(DaemonAuthority::Candidate),
                ..
            }
        ));
        assert!(matches!(
            pong(r#","authority":"a_later_word""#),
            Response::Pong {
                authority: Some(DaemonAuthority::Unknown),
                ..
            }
        ));
    }

    /// `worktree_create` names a path only when the caller wants one: a
    /// request without it reads, and one made without it sends none, so
    /// an older daemon refuses it as lacking a field instead of guessing.
    #[test]
    fn a_worktree_is_asked_for_with_or_without_a_path() {
        let asked =
            serde_json::json!({"op":"worktree_create","agent":"agent-1","branch":"agent/fix"});
        let request: Request = serde_json::from_value(asked.clone()).unwrap();
        assert!(
            matches!(&request, Request::WorktreeCreate { path: None, branch, .. } if branch == "agent/fix"),
            "{request:?}"
        );
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("path")
                .is_none(),
            "no path is sent when none was named"
        );
        let mut placed = asked;
        placed["path"] = "/work/fix".into();
        let request: Request = serde_json::from_value(placed.clone()).unwrap();
        assert!(
            matches!(&request, Request::WorktreeCreate { path: Some(path), .. } if path == "/work/fix"),
            "{request:?}"
        );
        assert_eq!(serde_json::to_value(&request).unwrap()["path"], "/work/fix");
    }

    #[test]
    fn old_send_responses_keep_readiness_unknown() {
        let legacy = serde_json::json!({"type":"sent", "message":"m1", "subscribers":5});
        let response: Response = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            response,
            Response::Sent {
                recipient_readiness: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(response).unwrap(), legacy);
    }

    #[test]
    fn pause_readiness_and_interrupt_turn_stay_compatible_with_older_peers() {
        let legacy_pause = serde_json::json!({
            "type": "pause",
            "pause": {
                "project": "6db5832c6f2848762c807a3800d85f65a9b37c31",
                "by": "user",
                "reason": "maintenance",
                "at": "2026-01-01T00:00:00Z"
            }
        });
        let decoded: Response = serde_json::from_value(legacy_pause.clone()).unwrap();
        assert!(matches!(
            decoded,
            Response::Pause {
                readiness: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&decoded).unwrap(), legacy_pause);

        // Simulate a pre-readiness client shape without `readiness` or `InterruptTurn`.
        #[derive(serde::Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OlderResponse {
            Pause { pause: crate::Pause },
        }
        #[derive(Debug, PartialEq, serde::Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum OlderFix {
            None,
            #[serde(other)]
            Other,
        }
        let with_readiness = Response::Pause {
            pause: crate::Pause {
                project: "6db5832c6f2848762c807a3800d85f65a9b37c31".into(),
                by: "user".into(),
                reason: "maintenance".into(),
                at: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            },
            readiness: Some(crate::SendReadiness {
                recipient_name: None,
                recipients: 1,
                needs_attention: 1,
                details: vec![crate::RecipientReadiness {
                    agent: "a1".into(),
                    name: "codex-1".into(),
                    runtime: "codex".into(),
                    issue: crate::SendIssue::NoReceiver,
                    resume_session: None,
                    fix: Some(crate::readiness::Fix::InterruptTurn {
                        key: "Esc".into(),
                        attach_command: Some("agentdocker attach codex-1".into()),
                    }),
                }],
            }),
        };
        let wire = serde_json::to_value(&with_readiness).unwrap();
        let OlderResponse::Pause { pause } = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(pause.reason, "maintenance");
        let older_fix: OlderFix =
            serde_json::from_value(wire["readiness"]["details"][0]["fix"].clone()).unwrap();
        assert_eq!(older_fix, OlderFix::Other);
    }

    #[test]
    fn handover_capability_is_optional_and_never_relabels_other_errors() {
        let request = Request::Ping;
        let encoded = request_json(&request).unwrap();
        // This is the parser used by pre-capability daemons.
        assert_eq!(serde_json::from_str::<Request>(&encoded).unwrap(), request);
        assert!(
            serde_json::from_str::<RequestFrame>(&encoded)
                .unwrap()
                .handover_retry
        );
        assert!(
            !serde_json::from_str::<RequestFrame>(r#"{"op":"ping"}"#)
                .unwrap()
                .handover_retry
        );
        let error = Response::error(ErrorCode::StorageUnavailable, "disk failed");
        assert_eq!(handover_response(error.clone(), false), error);
        assert!(
            serde_json::from_str::<Response>(
                r#"{"type":"error","code":"future_unknown_error","message":"not a handover"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn journal_snapshot_head_is_optional_for_older_daemons() {
        let legacy = serde_json::json!({"type":"journal", "project":"fixture", "entries":[]});
        let response: Response = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(response, Response::Journal { head_seq: None, .. }));
        assert_eq!(serde_json::to_value(response).unwrap(), legacy);
        let current = Response::Journal {
            project: "fixture".into(),
            entries: vec![],
            head_seq: Some(1000),
        };
        assert_eq!(
            serde_json::from_value::<Response>(serde_json::to_value(&current).unwrap()).unwrap(),
            current
        );
    }

    /// The delivery log is asked for by a sink's name, the limit left to
    /// the daemon when absent, and answered under its own type.
    #[test]
    fn webhook_deliveries_decode_with_an_optional_limit() {
        let request: Request =
            serde_json::from_str(r#"{"op":"webhook_deliveries","webhook":"team"}"#).unwrap();
        assert_eq!(
            request,
            Request::WebhookDeliveries {
                webhook: "team".into(),
                limit: None,
            }
        );
        let response = Response::WebhookDeliveries {
            webhook: "team".into(),
            attempts: Vec::new(),
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["type"], "webhook_deliveries");
        assert_eq!(serde_json::from_value::<Response>(json).unwrap(), response);
    }

    #[test]
    fn terminal_bytes_survive_a_round_trip() {
        let raw: Vec<u8> = vec![0x1b, b'[', b'2', b'J', 0xff, 0xfe, 0x00, b'h', b'i'];
        let encoded = encode_bytes(&raw);
        assert!(!encoded.contains('\n'), "one frame, one line");
        assert_eq!(decode_bytes(&encoded).as_deref(), Some(raw.as_slice()));
        assert_eq!(decode_bytes("not base64!!"), None);
        assert_eq!(decode_bytes(""), Some(Vec::new()));
    }

    #[test]
    fn requests_round_trip() {
        let json = r#"{"op":"claim","agent":"reviewer","resource":"path:/repo/src"}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert_eq!(
            req,
            Request::Claim {
                agent: "reviewer".into(),
                resource: "path:/repo/src".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: DEFAULT_LEASE_TTL_SECS,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            }
        );
        let back = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&back).unwrap(), req);
        let urgent: Request = serde_json::from_str(
            r#"{"op":"claim","agent":"a","resource":"task:x","wait_secs":30,"priority":-4}"#,
        )
        .unwrap();
        assert!(matches!(
            urgent,
            Request::Claim {
                wait_secs: 30,
                priority: -4,
                ..
            }
        ));
    }

    /// The two sides of a release negotiation on the wire: a request with
    /// its optional reason, an answer by message id with its optional text.
    #[test]
    fn release_negotiation_round_trips() {
        let ask: Request = serde_json::from_str(
            r#"{"op":"request_release","from":"asker","resource":"path:/repo/src/lib.rs"}"#,
        )
        .unwrap();
        assert_eq!(
            ask,
            Request::RequestRelease {
                from: "asker".into(),
                resource: "path:/repo/src/lib.rs".into(),
                reason: None,
            }
        );
        let answer = Request::RespondRelease {
            from: "holder".into(),
            request: MessageId::from("m1".to_owned()),
            accept: true,
            text: Some("renamed the module".into()),
        };
        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(json["op"], "respond_release");
        assert_eq!(json["accept"], true);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), answer);
        let declined: Request = serde_json::from_str(
            r#"{"op":"respond_release","from":"holder","request":"m1","accept":false}"#,
        )
        .unwrap();
        assert!(matches!(
            declined,
            Request::RespondRelease {
                accept: false,
                text: None,
                ..
            }
        ));
    }

    #[test]
    fn ping_is_just_an_op() {
        assert_eq!(
            serde_json::to_string(&Request::Ping).unwrap(),
            r#"{"op":"ping"}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::End).unwrap(),
            r#"{"type":"end"}"#
        );
    }

    #[test]
    fn struct_variants_accept_missing_defaults() {
        let req: Request = serde_json::from_str(r#"{"op":"events"}"#).unwrap();
        assert_eq!(
            req,
            Request::Events {
                replay: 0,
                ready: false
            }
        );
    }
    #[test]
    fn lease_acquisition_sequence_is_optional_on_wire_and_round_trips() {
        let value = serde_json::json!({"id":"lease", "resource":"task:test", "holder":"agent", "mode":"exclusive",
            "acquired_at":"2026-09-05T00:00:00Z", "expires_at":"2026-09-05T00:01:00Z"});
        let mut lease: Lease = serde_json::from_value(value).unwrap();
        assert_eq!(lease.change_seq, None);
        assert!(
            serde_json::to_value(&lease)
                .unwrap()
                .get("change_seq")
                .is_none()
        );
        lease.change_seq = Some(42);
        let response = Response::Lease { lease };
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["lease"]["change_seq"], 42);
        assert_eq!(serde_json::from_value::<Response>(wire).unwrap(), response);
    }
}
