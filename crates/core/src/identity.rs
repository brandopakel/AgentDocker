//! Durable identity redirects and the evidence required before reconciling them.
//! No name, idle state or empty inbox proves that two records are one session.

use std::collections::BTreeMap;

use crate::{AgentId, AgentRecord, HUMAN_RUNTIME, ProjectId, ProjectRef};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// An exact former ID remains addressable after a committed repair. Historical
/// events keep the ID they originally recorded; this supplies its current route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAlias {
    pub retired: AgentId,
    pub canonical: AgentId,
    /// Name at retirement. Older aliases did not retain it; do not guess it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_name: Option<String>,
    pub reconciled_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("invalid agent alias {retired}: {reason}")]
pub struct AliasError {
    pub retired: AgentId,
    pub reason: &'static str,
}

/// Registration identity: exact known process birth, runtime and project, and
/// then the provider session where both records name one, the physical
/// checkout where they do not.
///
/// Two records that name the same provider session in the same process are
/// that session wherever each said it was working. A session's shell moves:
/// Claude Code's hooks report as `cwd` wherever its Bash tool last changed
/// directory, so a registration's directory is a fact about a moment, not
/// about who registered. Requiring it to match made one session two agents
/// the first time a hook ran from a subdirectory. Without a session on both
/// sides the checkout still decides, because one process can host several
/// sessions in several worktrees of one project and a sessionless transport
/// would otherwise match all of them. An absent session ID can join one known
/// session, but callers must reject multiple candidates because this relation
/// is intentionally not transitive across a sessionless transport and two
/// named provider sessions.
pub fn same_registration(a: &AgentRecord, b: &AgentRecord) -> bool {
    b.pid.is_some()
        && b.process_started_at.is_some()
        && a.pid == b.pid
        && a.process_started_at == b.process_started_at
        && a.spec.runtime == b.spec.runtime
        && a.project.as_ref().map(ProjectRef::id) == b.project.as_ref().map(ProjectRef::id)
        && match (session_id(a), session_id(b)) {
            (Some(one), Some(other)) => one == other,
            _ => matches!(
                (&a.spec.workdir, &b.spec.workdir),
                (Some(one), Some(other)) if one == other
            ),
        }
}

/// Two live records that are one provider session twice over: both name the
/// same session and agree on process birth, runtime and project. What a
/// registration from a moved shell left behind before registrations stopped
/// comparing the directory between two named sessions. One of them stays
/// ([`keeper`]): it answers the session's registrations and is the one a
/// reader shows; the offline identity repair reconciles the others.
pub fn same_live_session(a: &AgentRecord, b: &AgentRecord) -> bool {
    a.id != b.id
        && a.status.is_live()
        && b.status.is_live()
        && session_id(a).is_some()
        && session_id(b).is_some()
        && same_registration(a, b)
}

/// Of records that are one session, the one that stays: one a live transport
/// holds (`held` — a subscriber, which only the daemon can see), then one an
/// input binding or a current receiver delivers through, then the first
/// registered, then the lower id, so the answer does not depend on order.
pub fn keeper<'a>(
    records: impl IntoIterator<Item = &'a AgentRecord>,
    held: impl Fn(&AgentRecord) -> bool,
) -> Option<&'a AgentRecord> {
    let rank = |record: &AgentRecord| {
        (
            !held(record),
            !receives_input(record),
            record.created_at,
            record.id.clone(),
        )
    };
    records.into_iter().min_by(|a, b| rank(a).cmp(&rank(b)))
}

/// An input binding, or a receiver reporting for the record's current
/// process.
fn receives_input(record: &AgentRecord) -> bool {
    record.input_binding.is_some()
        || record
            .input_delivery
            .as_ref()
            .is_some_and(|delivery| Some(delivery.process_started_at) == record.process_started_at)
}

fn session_id(record: &AgentRecord) -> Option<&str> {
    record
        .spec
        .labels
        .get("session_id")
        .map(String::as_str)
        .filter(|id| !id.is_empty())
}

/// The active provider session or conversation id a record represents:
/// the runtime's reported `conversation` when it switched after registration,
/// otherwise the `session_id` label recorded at registration.
pub fn resumed_session_id(record: &AgentRecord) -> Option<&str> {
    record
        .conversation
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| session_id(record))
}

/// Only an unambiguous pair of external local sessions is eligible for a
/// maintenance repair. The host must separately prove the daemon and provider
/// processes are quiescent, and the store must validate every affected object.
pub fn repair_pair<'a>(
    records: impl IntoIterator<Item = &'a AgentRecord>,
    kept: &AgentId,
    retired: &AgentId,
) -> Result<(), &'static str> {
    if kept == retired {
        return Err("choose two different records");
    }
    let records: Vec<_> = records.into_iter().collect();
    let a = records
        .iter()
        .copied()
        .find(|a| &a.id == kept)
        .ok_or("canonical record is missing")?;
    let b = records
        .iter()
        .copied()
        .find(|a| &a.id == retired)
        .ok_or("retired record is missing")?;
    if !same_registration(a, b) {
        return Err("process birth, runtime, session or physical checkout does not match");
    }
    if session_id(a).is_none() && session_id(b).is_none() {
        return Err("neither record identifies the provider session");
    }
    for record in [a, b] {
        if record
            .provider_availability
            .as_ref()
            .is_some_and(|p| p.issue.is_some())
        {
            return Err("resolve provider availability before reconciling these records");
        }
        if !record
            .pid
            .is_some_and(|pid| pid > 0 && pid <= i32::MAX as u32)
            || record.project.is_none()
            || !record
                .spec
                .workdir
                .as_ref()
                .is_some_and(|path| path.is_absolute())
        {
            return Err("physical process and checkout evidence is incomplete");
        }
        if record.host != "local"
            || record.managed
            || record.container.is_some()
            || record.spec.tty
            || record.spec.in_pane
            || record.spec.restore
            || !record.spec.restart.is_no()
            || record.process_group.is_some()
        {
            return Err("managed, remote or restorable ownership requires a separate transfer");
        }
        if !crate::runtime::vouches_session_identity(&record.spec.runtime) {
            return Err("this provider does not have established session identity evidence");
        }
    }
    // Check the complete stored set, including history. A missing session label
    // must never become a wildcard that absorbs one of several real sessions.
    if records.iter().any(|candidate| {
        candidate.id != *kept
            && candidate.id != *retired
            && (same_registration(a, candidate) || same_registration(b, candidate))
    }) {
        return Err("another stored session makes the identity ambiguous");
    }
    for (key, value) in &a.spec.labels {
        if let Some(other) = b.spec.labels.get(key) {
            // These adapters can independently register the same proven
            // session. Their provenance is retained in the repair archive;
            // it does not distinguish provider/process identity.
            let adapter_provenance = key == "via"
                && matches!(value.as_str(), "hook" | "mcp")
                && matches!(other.as_str(), "hook" | "mcp");
            if value != other
                && !adapter_provenance
                && !(key == "session_id" && (value.is_empty() || other.is_empty()))
            {
                return Err("the records carry conflicting identity labels");
            }
        }
    }
    Ok(())
}

/// The ended records a fresh registration is the return of, the one to
/// stay first: the same provider session (a non-empty `session_id`, which
/// only a vouching hooks or plugin adapter supplies), the same runtime,
/// project and physical checkout, ended rather than live, neither side managed,
/// remote, contained or in a pane — a supervised process is its
/// supervisor's to bring back — and not the fresh record itself. Names
/// prove nothing and are not consulted. A live namesake is not a
/// candidate: two live records for one session are the registration
/// rule's problem, not this one's. A session resumed before this rule
/// existed left an ended record each time, any of which may still hold
/// queued messages, so every one of them is returned, the one that ended
/// last first (`finished_at`, then the id, so the order does not depend on
/// iteration): that one stays canonical and the others are folded into
/// it with the fresh record. Whether a record's process (and any transient
/// Antigravity PTY controller binding on an ended record) is in fact gone
/// is the host's to check.
pub fn resumed_session<'a>(
    records: impl IntoIterator<Item = &'a AgentRecord>,
    fresh: &AgentRecord,
) -> Vec<&'a AgentRecord> {
    let Some(session) = session_id(fresh) else {
        return Vec::new();
    };
    if !resumable(fresh) || !crate::runtime::vouches_session_identity(&fresh.spec.runtime) {
        return Vec::new();
    }
    let Some(project) = fresh.project.as_ref().map(ProjectRef::id) else {
        return Vec::new();
    };
    let Some(checkout) = fresh
        .spec
        .workdir
        .as_ref()
        .filter(|path| path.is_absolute())
    else {
        return Vec::new();
    };
    let mut ended: Vec<&AgentRecord> = records
        .into_iter()
        .filter(|prior| prior.id != fresh.id && !prior.status.is_live())
        .filter(|prior| resumed_session_id(prior) == Some(session))
        .filter(|prior| prior.spec.runtime == fresh.spec.runtime)
        .filter(|prior| prior.project.as_ref().map(ProjectRef::id) == Some(project.clone()))
        .filter(|prior| prior.spec.workdir.as_ref() == Some(checkout))
        .filter(|prior| resumable_prior(prior))
        .collect();
    ended.sort_by(|a, b| {
        b.finished_at
            .cmp(&a.finished_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    ended
}

/// Whether a session id is plain enough to be put on a command line and
/// into a label: one to 128 characters of `A-Za-z0-9_-`, starting with a
/// letter or digit.
pub fn plain_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether a runtime supports `agentdocker reconnect` / **Reconnect here** on
/// a platform, or the user-facing refusal explaining what does work instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectSupport {
    Supported,
    Unsupported(String),
}

fn indefinite_article(label: &str) -> &'static str {
    match label.chars().next().map(|c| c.to_ascii_lowercase()) {
        Some('a' | 'e' | 'i' | 'o' | 'u') => "an",
        _ => "a",
    }
}

/// Whether `runtime` can be brought back through `agentdocker reconnect` on
/// this platform (`windows`), or the single user-facing refusal naming the
/// tool and what works instead. Every entry in [`crate::runtime::RUNTIMES`] is
/// classified explicitly so no runtime is silently left out.
pub fn reconnect_support_on(runtime: &str, windows: bool) -> ReconnectSupport {
    match runtime {
        "claude-code" | "codex" => ReconnectSupport::Supported,
        "antigravity" => {
            if windows {
                ReconnectSupport::Unsupported(
                    "Antigravity CLI reconnect is not supported on Windows.".to_owned(),
                )
            } else {
                ReconnectSupport::Supported
            }
        }
        HUMAN_RUNTIME => ReconnectSupport::Unsupported(
            "The person's own record cannot be reconnected.".to_owned(),
        ),
        "opencode" => ReconnectSupport::Unsupported(
            "AgentDocker cannot bring back an OpenCode session yet. Start a new one with `agentdocker start` (it can take the ended session's cards with `agentdocker task pull <card> --take-over-from <name>`), or resume it directly with `opencode --session <id>` in its project folder.".to_owned(),
        ),
        other => {
            if let Some(spec) = crate::runtime::spec(other) {
                ReconnectSupport::Unsupported(format!(
                    "AgentDocker cannot bring back {} {} session yet. Start a new one with `agentdocker start`; it can take the ended session's cards with `agentdocker task pull <card> --take-over-from <name>`.",
                    indefinite_article(spec.label),
                    spec.label,
                ))
            } else {
                ReconnectSupport::Unsupported(format!(
                    "AgentDocker cannot bring back a `{other}` session yet. Start a new one with `agentdocker start`; it can take the ended session's cards with `agentdocker task pull <card> --take-over-from <name>`."
                ))
            }
        }
    }
}

/// [`reconnect_support_on`] for the current platform.
pub fn reconnect_support(runtime: &str) -> ReconnectSupport {
    reconnect_support_on(runtime, cfg!(windows))
}

/// How an ended session is brought back for a given caller surface:
/// one rule shared by `agentdocker reconnect`, `agentdocker start`
/// ("Bring back"), and the desktop app (**Reconnect here**).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectMode {
    /// Foreground native live-channel launch in the person's terminal
    /// (`codex-native` or `agentdocker agy`), folding back into the same
    /// record, name, role, cards, and queue.
    ForegroundNative,
    /// Daemon-supervised `Request::ResumeSession`, followed immediately by
    /// `attach` in the same command (supervised records and Claude Code on an
    /// interactive terminal).
    SupervisedAttach,
    /// Daemon-supervised `Request::ResumeSession` only (desktop app, scripts /
    /// non-TTY callers, or explicit `--detach`).
    SupervisedDetached,
}

/// Choose the reconnect path for `record` given whether the caller is a
/// person's interactive terminal (`interactive_tty`) and whether `--detach`
/// was asked for.
pub fn reconnect_mode(record: &AgentRecord, interactive_tty: bool, detach: bool) -> ReconnectMode {
    if !interactive_tty || detach {
        return ReconnectMode::SupervisedDetached;
    }
    if !record.managed && matches!(record.spec.runtime.as_str(), "codex" | "antigravity") {
        ReconnectMode::ForegroundNative
    } else {
        ReconnectMode::SupervisedAttach
    }
}

/// Another live session in `agents` already holding `record`'s conversation
/// (`runtime`, `project`, and `resumed_session_id`), if any.
pub fn live_conversation_holder<'a>(
    record: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord>,
) -> Option<&'a AgentRecord> {
    let session = resumed_session_id(record).filter(|id| !id.is_empty())?;
    let project = record.project.as_ref().map(ProjectRef::id);
    agents.into_iter().find(|other| {
        other.id != record.id
            && other.status.is_live()
            && other.spec.runtime == record.spec.runtime
            && other.project.as_ref().map(ProjectRef::id) == project
            && resumed_session_id(other) == Some(session)
    })
}

/// Whether `command` is a valid managed Codex bridge relaunch for `session`:
/// `<agentdocker> codex-input --resume <session> -- <program> [options...]`.
pub fn is_codex_relaunch_command(command: &[String], session: &str) -> bool {
    matches!(
        command,
        [cli, sub, flag, id, sep, program, ..]
            if !cli.is_empty()
                && sub == "codex-input"
                && flag == "--resume"
                && id == session
                && sep == "--"
                && !program.is_empty()
    )
}

/// Whether `command` is a valid managed Antigravity PTY wrapper command:
/// `<agentdocker> agy ... --managed-program <agy> ... -- ...`.
pub fn is_managed_antigravity_wrapper(command: &[String]) -> bool {
    let [cli, sub, tail @ ..] = command else {
        return false;
    };
    if cli.is_empty() || sub != "agy" {
        return false;
    }
    let Some(sep) = tail.iter().position(|arg| arg == "--") else {
        return false;
    };
    tail[..sep]
        .windows(2)
        .any(|pair| pair[0] == "--managed-program" && !pair[1].is_empty())
}

/// Whether `command` is a valid Antigravity relaunch for `session`, either
/// through the managed PTY wrapper (`<agentdocker> agy --managed-program <agy>
/// ... -- ... --conversation <session>`) or direct `agy --conversation <session>`.
pub fn is_antigravity_relaunch_command(command: &[String], session: &str) -> bool {
    let args = if is_managed_antigravity_wrapper(command) {
        let Some(sep) = command.iter().position(|arg| arg == "--") else {
            return false;
        };
        &command[sep + 1..]
    } else if command.first().is_some_and(|p| !p.is_empty()) {
        &command[1..]
    } else {
        return false;
    };
    args.windows(2)
        .any(|pair| pair[0] == "--conversation" && pair[1] == session)
}

/// Why a record itself cannot be relaunched on this host, before checking the
/// incoming launch command or whether the tool is installed. Shared by
/// [`relaunch_check_on`], [`relaunches_here_on`], the CLI, and the desktop UI
/// so their eligibility and binding rules cannot drift.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelaunchBlocker {
    UnsupportedRuntime(String),
    NotLocal,
    InputBindingPresent,
    UncertainDelivery,
    MissingConversation,
    NonPlainConversation,
    InvalidCodexConversation,
    MissingWorkdir,
}

/// Check `record`'s own eligibility for relaunch on `windows` (runtime support,
/// host/container locality, stale input binding safety, plain conversation id,
/// Codex UUID format, and recorded checkout). Does not check `record.status`
/// (live vs ended) or live-conversation duplicates.
pub fn relaunch_record_blocker_on(record: &AgentRecord, windows: bool) -> Option<RelaunchBlocker> {
    if let ReconnectSupport::Unsupported(reason) =
        reconnect_support_on(&record.spec.runtime, windows)
    {
        return Some(RelaunchBlocker::UnsupportedRuntime(reason));
    }
    if record.host != "local" || record.container.is_some() {
        return Some(RelaunchBlocker::NotLocal);
    }
    match record.spec.runtime.as_str() {
        "claude-code" if record.input_binding.is_some() => {
            return Some(RelaunchBlocker::InputBindingPresent);
        }
        "antigravity"
            if record
                .input_binding
                .as_ref()
                .is_some_and(|binding| binding.launch.is_some()) =>
        {
            return Some(RelaunchBlocker::InputBindingPresent);
        }
        "codex"
            if record
                .input_binding
                .as_ref()
                .is_some_and(|binding| !binding.uncertain.is_empty()) =>
        {
            return Some(RelaunchBlocker::UncertainDelivery);
        }
        _ => {}
    }
    let Some(session) = resumed_session_id(record).filter(|id| !id.is_empty()) else {
        return Some(RelaunchBlocker::MissingConversation);
    };
    if !plain_session_id(session) {
        return Some(RelaunchBlocker::NonPlainConversation);
    }
    if record.spec.runtime == "codex" && uuid::Uuid::parse_str(session).is_err() {
        return Some(RelaunchBlocker::InvalidCodexConversation);
    }
    if record.spec.workdir.is_none() {
        return Some(RelaunchBlocker::MissingWorkdir);
    }
    None
}

/// [`relaunch_record_blocker_on`] for the current platform.
pub fn relaunch_record_blocker(record: &AgentRecord) -> Option<RelaunchBlocker> {
    relaunch_record_blocker_on(record, cfg!(windows))
}

/// Why `launch` cannot bring `ended` back as this daemon's own process,
/// or nothing when it can: the record must have ended on this host with a
/// plain conversation id (a valid UUID for Codex), the runtime must support
/// reconnect on `windows`, the launch must be the same runtime in the record's
/// own checkout resuming that exact conversation, not isolated, paned or
/// restored, and any stale input binding must be safe to clear (none for
/// Claude Code; transient `launch: None` for Antigravity; `uncertain` empty
/// for Codex, with host-side dead-process and ledger checks done by the
/// daemon).
pub fn relaunch_check_on(
    ended: &AgentRecord,
    launch: &crate::AgentSpec,
    windows: bool,
) -> Result<(), String> {
    if ended.status.is_live() {
        return Err("the session is still live; a live session is not relaunched".to_owned());
    }
    if let Some(blocker) = relaunch_record_blocker_on(ended, windows) {
        return Err(match blocker {
            RelaunchBlocker::UnsupportedRuntime(reason) => reason,
            RelaunchBlocker::NotLocal => {
                "only a session on this host, outside a container, is relaunched here".to_owned()
            }
            RelaunchBlocker::InputBindingPresent => {
                "the session still has an input binding; release it first".to_owned()
            }
            RelaunchBlocker::UncertainDelivery => {
                "the session has unconfirmed messages in its delivery queue; review its delivery before reconnecting it".to_owned()
            }
            RelaunchBlocker::MissingConversation => {
                "the session has no conversation id to resume".to_owned()
            }
            RelaunchBlocker::NonPlainConversation => {
                "the session's conversation id is not a plain identifier".to_owned()
            }
            RelaunchBlocker::InvalidCodexConversation => {
                "the Codex session's conversation id is not a valid UUID".to_owned()
            }
            RelaunchBlocker::MissingWorkdir => {
                "the session has no checkout to resume in".to_owned()
            }
        });
    }
    let session = resumed_session_id(ended).expect("checked by relaunch_record_blocker_on");
    if launch.runtime != ended.spec.runtime {
        return Err("the launch is for another runtime than the session's".to_owned());
    }
    if launch.in_pane || launch.isolate || launch.restore {
        return Err(
            "the launch must be a plain process, not paned, isolated or restored".to_owned(),
        );
    }
    match (&launch.workdir, &ended.spec.workdir) {
        (Some(new), Some(old)) if new == old => {}
        _ => return Err("the launch must run in the session's own checkout".to_owned()),
    }
    match ended.spec.runtime.as_str() {
        "claude-code" => {
            let resumes = launch
                .command
                .windows(2)
                .any(|pair| pair[0] == "--resume" && pair[1] == session);
            if !resumes {
                return Err(
                    "the launch must resume the session's own conversation (--resume <id>)"
                        .to_owned(),
                );
            }
        }
        "codex" => {
            if launch
                .env
                .get(crate::readiness::CODEX_INPUT_ENV)
                .map(String::as_str)
                != Some("1")
                || !is_codex_relaunch_command(&launch.command, session)
            {
                return Err(
                    "the launch must resume the Codex session through `agentdocker codex-input --resume <uuid> -- <codex>`"
                        .to_owned(),
                );
            }
        }
        "antigravity" if !is_antigravity_relaunch_command(&launch.command, session) => {
            return Err(
                "the launch must resume the Antigravity session's own conversation (--conversation <id>)"
                    .to_owned(),
            );
        }
        _ => {}
    }
    Ok(())
}

/// [`relaunch_check_on`] for the current platform.
pub fn relaunch_check(ended: &AgentRecord, launch: &crate::AgentSpec) -> Result<(), String> {
    relaunch_check_on(ended, launch, cfg!(windows))
}

/// Whether a terminal that resumes this record's conversation comes back
/// under it — by its hooks registration ([`resumed_session`]) or a keyed
/// contact — so that a plain `claude --resume` or `codex resume` takes
/// back its queue: it names a plain conversation id and works in an
/// absolute checkout of a project, and nobody else's process runs it (not
/// supervised, contained, paned, restored or bound). Anything else would
/// come back as a fresh record beside the one holding the queue.
pub fn resumes_from_a_terminal(record: &AgentRecord) -> bool {
    let eligible = if record.status.is_live() {
        resumable(record)
    } else {
        resumable_prior(record)
    };
    eligible
        && crate::runtime::vouches_session_identity(&record.spec.runtime)
        && resumed_session_id(record).is_some_and(plain_session_id)
        && record.project.is_some()
        && record
            .spec
            .workdir
            .as_ref()
            .is_some_and(|path| path.is_absolute())
}

/// Whether this record satisfies [`relaunch_check_on`]'s record-side
/// conditions once it has ended: local, outside a container, supported runtime
/// on `windows`, plain conversation id (UUID for Codex), checkout present, and
/// no blocking input binding.
pub fn relaunches_here_on(record: &AgentRecord, windows: bool) -> bool {
    relaunch_record_blocker_on(record, windows).is_none()
}

/// [`relaunches_here_on`] for the current platform.
pub fn relaunches_here(record: &AgentRecord) -> bool {
    relaunches_here_on(record, cfg!(windows))
}

/// Whether an ended `record` can be brought back right now given the full
/// `agents` list: it has ended, passes [`relaunches_here_on`], and no live
/// session already holds the same conversation.
pub fn can_bring_back_on<'a>(
    record: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord>,
    windows: bool,
) -> bool {
    !record.status.is_live()
        && relaunches_here_on(record, windows)
        && live_conversation_holder(record, agents).is_none()
}

/// [`can_bring_back_on`] for the current platform.
pub fn can_bring_back<'a>(
    record: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord>,
) -> bool {
    can_bring_back_on(record, agents, cfg!(windows))
}

/// Result of resolving a reconnect target (`agentdocker reconnect <ref>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectLookup<'a> {
    Found(&'a AgentRecord),
    NotFound,
    Ambiguous,
}

fn ended_recency_key(record: &AgentRecord) -> (DateTime<Utc>, DateTime<Utc>, &str) {
    (
        record.finished_at.unwrap_or(record.created_at),
        record.created_at,
        record.id.as_str(),
    )
}

/// Resolve `reference` (exact id/alias, name scoped to `project` first, or
/// unique id prefix) to the record `agentdocker reconnect` acts on:
/// - Exact id (following durable aliases) always wins.
/// - For a name: scoped to `project` when `project` is `Some` and contains a
///   matching record, else globally. A live match wins (so the caller reports
///   it is live / points to `attach`); otherwise the newest ended record that
///   can be brought back (`can_bring_back_on`), or if none can be brought
///   back, the newest ended record of that name (so the caller explains why).
/// - Otherwise unique id prefix across `agents`.
pub fn resolve_reconnect_target<'a>(
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    aliases: &BTreeMap<AgentId, AgentId>,
    reference: &str,
    project: Option<&ProjectId>,
    windows: bool,
) -> ReconnectLookup<'a> {
    if reference.is_empty() {
        return ReconnectLookup::NotFound;
    }
    let exact = AgentId::from(reference);
    let canonical = aliases.get(&exact).unwrap_or(&exact);
    if let Some(found) = agents.clone().into_iter().find(|a| a.id == *canonical) {
        return ReconnectLookup::Found(found);
    }

    let all_by_name: Vec<&'a AgentRecord> = agents
        .clone()
        .into_iter()
        .filter(|a| a.spec.name == reference)
        .collect();
    if !all_by_name.is_empty() {
        let scoped: Vec<&'a AgentRecord> = match project {
            Some(pid) => {
                let in_project: Vec<&'a AgentRecord> = all_by_name
                    .iter()
                    .copied()
                    .filter(|a| a.project.as_ref().map(ProjectRef::id).as_ref() == Some(pid))
                    .collect();
                if in_project.is_empty() {
                    all_by_name
                } else {
                    in_project
                }
            }
            None => all_by_name,
        };
        let live: Vec<&'a AgentRecord> = scoped
            .iter()
            .copied()
            .filter(|a| a.status.is_live())
            .collect();
        match live.as_slice() {
            [one] => return ReconnectLookup::Found(one),
            [] => {}
            _ => return ReconnectLookup::Ambiguous,
        }
        let mut bringable: Vec<&'a AgentRecord> = scoped
            .iter()
            .copied()
            .filter(|a| can_bring_back_on(a, agents.clone(), windows))
            .collect();
        if !bringable.is_empty() {
            bringable.sort_by(|a, b| ended_recency_key(b).cmp(&ended_recency_key(a)));
            return ReconnectLookup::Found(bringable[0]);
        }
        let mut ended = scoped;
        ended.sort_by(|a, b| ended_recency_key(b).cmp(&ended_recency_key(a)));
        return ReconnectLookup::Found(ended[0]);
    }

    let by_prefix: Vec<&'a AgentRecord> = agents
        .into_iter()
        .filter(|a| a.id.as_str().starts_with(reference))
        .collect();
    match by_prefix.as_slice() {
        [one] => ReconnectLookup::Found(one),
        [] => ReconnectLookup::NotFound,
        _ => ReconnectLookup::Ambiguous,
    }
}

/// Whether a reconnect by name selects this record from any project.
/// The name can itself be the short id, so comparing the printed words
/// cannot distinguish a safe name from a fallback.
pub(crate) fn reconnect_name_resolves<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    windows: bool,
) -> bool {
    let project = agent.project.as_ref().map(ProjectRef::id);
    plain_session_id(&agent.spec.name)
        && agents.clone().into_iter().all(|other| {
            other.spec.name != agent.spec.name
                || other.project.as_ref().map(ProjectRef::id) == project
        })
        && matches!(
            resolve_reconnect_target(agents, &BTreeMap::new(), &agent.spec.name, None, windows),
            ReconnectLookup::Found(found) if found.id == agent.id
        )
}

/// The target word shown in `agentdocker reconnect <ref>` for `agent` within
/// `agents`: its plain name only when `agents` is non-empty, every record of
/// that name belongs to `agent`'s project, and [`resolve_reconnect_target`] on
/// that name resolves back to `agent`; otherwise its 12-character short id (or
/// full id if two records share that short prefix). Falling back to the short
/// id when no record list is available guarantees no caller can emit an
/// unchecked bare name that resolves to a newer, live, or other-project record.
pub fn reconnect_reference<'a>(
    agent: &AgentRecord,
    agents: impl IntoIterator<Item = &'a AgentRecord> + Clone,
    windows: bool,
) -> String {
    if reconnect_name_resolves(agent, agents.clone(), windows) {
        return agent.spec.name.clone();
    }
    let short = agent.id.short();
    let short_collides = agents
        .into_iter()
        .any(|other| other.id != agent.id && other.id.as_str().starts_with(short));
    if short_collides {
        agent.id.as_str().to_owned()
    } else {
        short.to_owned()
    }
}

/// A record whose process is nobody else's to run, ignoring `input_binding`.
fn resumable_without_binding(record: &AgentRecord) -> bool {
    record.host == "local"
        && !record.managed
        && record.container.is_none()
        && !record.spec.tty
        && !record.spec.in_pane
        && !record.spec.restore
        && record.spec.restart.is_no()
}

/// A record whose process is nobody else's to run: not supervised,
/// restored, contained or paned, on this host, and not input-bound.
pub(crate) fn resumable(record: &AgentRecord) -> bool {
    resumable_without_binding(record) && record.input_binding.is_none()
}

/// An ended prior record that may be resumed: either [`resumable`], or an
/// Antigravity record carrying only a transient PTY channel binding
/// (`launch: None`), which the daemon verifies is dead and clears on fold.
fn resumable_prior(record: &AgentRecord) -> bool {
    resumable(record)
        || (record.spec.runtime == "antigravity"
            && resumable_without_binding(record)
            && record
                .input_binding
                .as_ref()
                .is_some_and(|binding| binding.launch.is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentSpec;

    fn record(id: &str, session: Option<&str>) -> AgentRecord {
        let checkout = if cfg!(windows) {
            r"C:\fixture\checkout"
        } else {
            "/fixture/checkout"
        };
        let now = DateTime::parse_from_rfc3339("2026-09-11T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut record = AgentRecord::new(
            AgentSpec {
                runtime: "claude-code".into(),
                workdir: Some(checkout.into()),
                ..Default::default()
            },
            false,
            now,
        );
        record.id = id.into();
        record.pid = Some(123);
        record.process_started_at = Some(now);
        record.project = Some(ProjectRef::directory(checkout));
        if let Some(session) = session {
            record
                .spec
                .labels
                .insert("session_id".into(), session.into());
        }
        record
    }

    #[test]
    fn repair_cannot_erase_an_unresolved_provider_limit() {
        let a = record("a", Some("session"));
        let mut b = record("b", Some("session"));
        b.provider_availability = Some(crate::ProviderAvailability::blocked(
            b.process_started_at.unwrap(),
            b.created_at,
            crate::ProviderIssue::local(crate::ProviderIssueKind::Usage),
            0,
        ));
        assert_eq!(
            repair_pair([&a, &b], &a.id, &b.id),
            Err("resolve provider availability before reconciling these records")
        );
    }

    #[test]
    fn repair_refuses_the_sessionless_bridge_between_distinct_sessions() {
        let a = record("a", Some("first"));
        let b = record("b", None);
        let c = record("c", Some("second"));
        assert!(same_registration(&a, &b) && same_registration(&b, &c));
        assert!(!same_registration(&a, &c));
        assert!(repair_pair([&a, &b], &a.id, &b.id).is_ok());
        for records in [[&a, &b, &c], [&c, &b, &a]] {
            assert!(
                repair_pair(records, &a.id, &b.id)
                    .unwrap_err()
                    .contains("ambiguous")
            );
        }
    }

    #[test]
    fn matching_names_never_replace_birth_checkout_or_ownership_evidence() {
        let a = record("a", Some("session"));
        let b = record("b", Some("session"));
        for changed in 0..6 {
            let mut b = b.clone();
            match changed {
                0 => b.process_started_at = None,
                1 => b.pid = Some(124),
                // Another checkout, and nothing on this side to say which
                // session it is: the checkout is all that tells them apart.
                // (Both naming the session is the moved-shell case below.)
                2 => {
                    b.spec.workdir = Some("/fixture/another-checkout".into());
                    b.spec.labels.remove("session_id");
                }
                3 => b.managed = true,
                4 => b.host = "another-host".into(),
                _ => {
                    b.spec
                        .labels
                        .insert("session_id".into(), "different".into());
                }
            }
            assert!(
                repair_pair([&a, &b], &a.id, &b.id).is_err(),
                "case {changed}"
            );
        }
    }

    /// One Claude Code process, one session: its MCP server registered from
    /// where the process was launched, and a hook ran after the session's
    /// Bash tool had `cd`'d into a subdirectory, reporting that as its `cwd`.
    /// Comparing the directory made the second registration a second agent
    /// for the same session (`claude-code-4321` and `claude-c960824c`, one
    /// pid). Both name the session, so the directory is not who they are.
    #[test]
    fn one_named_session_is_one_registration_wherever_its_shell_has_moved() {
        let mcp = record("mcp", Some("session"));
        let mut moved = record("hook", Some("session"));
        moved.spec.workdir = Some(
            mcp.spec
                .workdir
                .as_ref()
                .unwrap()
                .join("artifacts")
                .join("out"),
        );
        assert!(same_registration(&mcp, &moved) && same_registration(&moved, &mcp));
        assert!(same_live_session(&mcp, &moved));
        assert!(
            repair_pair([&mcp, &moved], &mcp.id, &moved.id).is_ok(),
            "the offline repair can reconcile what was left behind"
        );
        // Still not on the session alone: another birth, runtime or project,
        // or another session, is another agent.
        for changed in 0..4 {
            let mut other = moved.clone();
            match changed {
                0 => {
                    other.process_started_at = Some(other.created_at + chrono::Duration::seconds(1))
                }
                1 => other.spec.runtime = "codex".into(),
                2 => other.project = Some(ProjectRef::directory("/fixture/another-project")),
                _ => {
                    other
                        .spec
                        .labels
                        .insert("session_id".into(), "another".into());
                }
            }
            assert!(!same_registration(&mcp, &other), "case {changed}");
            assert!(!same_live_session(&mcp, &other), "case {changed}");
        }
        // A sessionless transport still needs the checkout: it may belong to
        // any session the process hosts.
        let mut sessionless = moved.clone();
        sessionless.spec.labels.remove("session_id");
        assert!(!same_registration(&mcp, &sessionless));
        assert!(!same_live_session(&mcp, &sessionless));
        // Ended records are history, not a live duplicate.
        let mut ended = moved.clone();
        ended.status = crate::AgentStatus::Exited { code: None };
        assert!(!same_live_session(&mcp, &ended));
    }

    /// Of one session's records the one a transport holds stays, then one
    /// input is delivered through, then the first registered; order of the
    /// list never picks it.
    #[test]
    fn the_keeper_is_what_delivers_input_or_registered_first() {
        let first = record("b-first", Some("session"));
        let mut second = record("a-second", Some("session"));
        second.created_at = first.created_at + chrono::Duration::minutes(35);
        let ids = |kept: Option<&AgentRecord>| kept.map(|r| r.id.to_string());
        for order in [[&first, &second], [&second, &first]] {
            assert_eq!(ids(keeper(order, |_| false)), Some("b-first".into()));
            assert_eq!(
                ids(keeper(order, |r| r.id.as_str() == "a-second")),
                Some("a-second".into()),
                "a held record stays"
            );
        }
        second.input_delivery = Some(crate::InputDelivery {
            retained: None,
            process_started_at: second.process_started_at.unwrap(),
            paused: false,
            pause_reason: None,
            reported_at: second.created_at,
            received: None,
            received_at: None,
            typing_until: None,
        });
        assert_eq!(
            ids(keeper([&first, &second], |_| false)),
            Some("a-second".into())
        );
        // A receiver report from an earlier process of the record does not
        // count: it delivers nothing now.
        second.input_delivery.as_mut().unwrap().process_started_at =
            second.created_at - chrono::Duration::days(1);
        assert_eq!(
            ids(keeper([&first, &second], |_| false)),
            Some("b-first".into())
        );
        assert!(keeper(std::iter::empty(), |_| false).is_none());
    }

    #[test]
    fn known_adapter_provenance_does_not_replace_or_conflict_with_identity_evidence() {
        let mut a = record("a", Some("session"));
        let mut b = record("b", None);
        a.spec.labels.insert("via".into(), "hook".into());
        b.spec.labels.insert("via".into(), "mcp".into());
        assert!(repair_pair([&a, &b], &a.id, &b.id).is_ok());
        assert!(repair_pair([&a, &b], &b.id, &a.id).is_ok());
        for (key, value) in [
            ("session_id", "other-session"),
            ("via", "unknown-adapter"),
            ("role", "writer"),
        ] {
            let mut altered = b.clone();
            altered.spec.labels.insert(key.into(), value.into());
            let mut a = a.clone();
            a.spec.labels.insert("role".into(), "reviewer".into());
            assert!(repair_pair([&a, &altered], &a.id, &altered.id).is_err());
        }
        b.process_started_at = None;
        assert!(repair_pair([&a, &b], &a.id, &b.id).is_err());
    }

    #[test]
    fn matching_relative_checkouts_are_not_physical_identity_evidence() {
        let mut a = record("a", Some("session"));
        let mut b = record("b", Some("session"));
        for record in [&mut a, &mut b] {
            record.spec.workdir = Some("relative/checkout".into());
            record.project = Some(ProjectRef::directory("relative/checkout"));
        }
        assert!(same_registration(&a, &b));
        assert_eq!(
            repair_pair([&a, &b], &a.id, &b.id),
            Err("physical process and checkout evidence is incomplete")
        );
    }

    /// A fresh registration of a session resumes the ended records that
    /// held it, the one that ended last first: same session, runtime,
    /// project and checkout, ended, nobody's to supervise. A live
    /// namesake, another session, another project or checkout, a managed
    /// record or a record with an input binding is not among them; the
    /// fresh record itself never is.
    #[test]
    fn a_fresh_registration_resumes_the_ended_record_of_its_session() {
        let ended = |id: &str, session: Option<&str>, minutes: i64| {
            let mut record = record(id, session);
            record.status = crate::AgentStatus::Exited { code: Some(0) };
            record.finished_at = Some(record.created_at + chrono::Duration::minutes(minutes));
            record
        };
        let mut fresh = record("fresh", Some("session"));
        fresh.pid = Some(456);
        let earlier = ended("earlier", Some("session"), 1);
        let later = ended("later", Some("session"), 2);
        let other = ended("other", Some("another"), 3);
        let unnamed = ended("unnamed", None, 3);
        let live = record("live", Some("session"));
        let mut managed = ended("managed", Some("session"), 4);
        managed.managed = true;
        let mut bound = ended("bound", Some("session"), 4);
        bound.input_binding = Some(crate::InputBinding {
            provider: crate::ProviderGeneration {
                process: crate::ProcessIdentity {
                    pid: 10,
                    started_at: bound.created_at,
                },
                session: "thread".into(),
                profile: "/profiles/default".into(),
            },
            controller: crate::ProcessIdentity {
                pid: 20,
                started_at: bound.created_at,
            },
            controller_since: bound.created_at,
            token_sha256: "digest".into(),
            bound_at: bound.created_at,
            controller_generations: 1,
            uncertain: Vec::new(),
            launch: None,
            restart: Default::default(),
        });
        let mut elsewhere = ended("elsewhere", Some("session"), 4);
        elsewhere.project = Some(ProjectRef::directory("/fixture/elsewhere"));
        let mut worktree = ended("worktree", Some("session"), 4);
        worktree.spec.workdir = Some("/fixture/worktree".into());
        let mut codex = ended("codex", Some("session"), 4);
        codex.spec.runtime = "codex".into();
        let all = [
            &fresh, &earlier, &later, &other, &unnamed, &live, &managed, &bound, &elsewhere,
            &worktree, &codex,
        ];
        fn ids(found: Vec<&AgentRecord>) -> Vec<String> {
            found.iter().map(|r| r.id.to_string()).collect()
        }
        assert_eq!(ids(resumed_session(all, &fresh)), ["later", "earlier"]);
        // Order of the records does not pick the answer.
        let mut reversed = all;
        reversed.reverse();
        assert_eq!(ids(resumed_session(reversed, &fresh)), ["later", "earlier"]);
        // Two that ended together are told apart by id.
        let mut twin = ended("aaa-twin", Some("session"), 2);
        twin.finished_at = later.finished_at;
        assert_eq!(
            ids(resumed_session([&later, &twin], &fresh)),
            ["later", "aaa-twin"]
        );
        assert_eq!(
            ids(resumed_session([&twin, &later], &fresh)),
            ["later", "aaa-twin"]
        );
        // Nothing to resume for a session nobody vouched for, a managed
        // newcomer, or a runtime without session evidence.
        let mut nameless = fresh.clone();
        nameless.spec.labels.remove("session_id");
        assert!(resumed_session(all, &nameless).is_empty());
        let mut supervised = fresh.clone();
        supervised.managed = true;
        assert!(resumed_session(all, &supervised).is_empty());
        let mut unknown = fresh.clone();
        unknown.spec.runtime = "gemini-cli".into();
        assert!(resumed_session(all, &unknown).is_empty());
    }

    /// A relaunch is the session's own tool resuming its own conversation
    /// on a terminal in its own checkout, of a session that has ended on
    /// this host with nothing bound to it; each departure from that is
    /// refused by name.
    #[test]
    fn a_relaunch_is_the_sessions_own_tool_in_its_own_checkout_with_its_conversation() {
        let mut ended = record("ended", Some("session-1"));
        ended.status = crate::AgentStatus::Exited { code: Some(0) };
        let launch = || AgentSpec {
            runtime: "claude-code".into(),
            command: vec!["claude".into(), "--resume".into(), "session-1".into()],
            workdir: ended.spec.workdir.clone(),
            tty: true,
            ..Default::default()
        };
        assert_eq!(relaunch_check(&ended, &launch()), Ok(()));
        let mut live = ended.clone();
        live.status = crate::AgentStatus::Running;
        assert!(
            relaunch_check(&live, &launch())
                .unwrap_err()
                .contains("live")
        );
        let mut bound = ended.clone();
        bound.input_binding = Some(crate::InputBinding {
            provider: crate::ProviderGeneration {
                process: crate::ProcessIdentity {
                    pid: 8,
                    started_at: ended.created_at,
                },
                session: "session-1".into(),
                profile: String::new(),
            },
            controller: crate::ProcessIdentity {
                pid: 9,
                started_at: ended.created_at,
            },
            controller_since: ended.created_at,
            token_sha256: String::new(),
            bound_at: ended.created_at,
            controller_generations: 1,
            uncertain: Vec::new(),
            launch: None,
            restart: Default::default(),
        });
        assert!(
            relaunch_check(&bound, &launch())
                .unwrap_err()
                .contains("binding")
        );
        let mut nameless = ended.clone();
        nameless.spec.labels.remove("session_id");
        assert!(
            relaunch_check(&nameless, &launch())
                .unwrap_err()
                .contains("no conversation")
        );
        let mut odd = ended.clone();
        odd.spec.labels.insert("session_id".into(), "$(id)".into());
        assert!(
            relaunch_check(&odd, &launch())
                .unwrap_err()
                .contains("plain")
        );
        let mut other = ended.clone();
        other.spec.runtime = "gemini-cli".into();
        assert!(
            relaunch_check(&other, &launch())
                .unwrap_err()
                .contains("cannot bring back")
        );
        let mut wrong_runtime = launch();
        wrong_runtime.runtime = "codex".into();
        assert!(
            relaunch_check(&ended, &wrong_runtime)
                .unwrap_err()
                .contains("another runtime")
        );
        let mut elsewhere = launch();
        elsewhere.workdir = Some("/elsewhere".into());
        assert!(
            relaunch_check(&ended, &elsewhere)
                .unwrap_err()
                .contains("own checkout")
        );
        let mut fresh_start = launch();
        fresh_start.command = vec!["claude".into()];
        assert!(
            relaunch_check(&ended, &fresh_start)
                .unwrap_err()
                .contains("--resume")
        );
        let mut another = launch();
        another.command = vec!["claude".into(), "--resume".into(), "session-2".into()];
        assert!(
            relaunch_check(&ended, &another)
                .unwrap_err()
                .contains("--resume")
        );
        let mut paned = launch();
        paned.in_pane = true;
        assert!(
            relaunch_check(&ended, &paned)
                .unwrap_err()
                .contains("plain process")
        );
        assert!(plain_session_id("5e55a0d1-7c3b-4f2e-9a61-0b4d2c8e7f13"));
        for bad in ["", "-x", "a b", "a;b", &"x".repeat(129)] {
            assert!(!plain_session_id(bad), "{bad:?}");
        }
        // What readiness offers follows these checks: the daemon relaunches
        // exactly the records `relaunch_check` accepts a launch for, managed
        // ones too, and a plain resumed terminal takes back only a record
        // nobody else's process runs.
        let mut supervised = ended.clone();
        supervised.managed = true;
        for (record, relaunches) in [
            (&ended, true),
            (&supervised, true),
            (&bound, false),
            (&nameless, false),
            (&odd, false),
            (&other, false),
        ] {
            assert_eq!(relaunches_here(record), relaunches, "{}", record.id);
            assert_eq!(
                relaunch_check(record, &launch()).is_ok(),
                relaunches,
                "{}",
                record.id
            );
        }
        assert!(resumes_from_a_terminal(&ended));
        for record in [&supervised, &bound, &nameless, &odd] {
            assert!(!resumes_from_a_terminal(record), "{}", record.id);
        }
        let mut codex = ended.clone();
        codex.spec.runtime = "codex".into();
        assert!(resumes_from_a_terminal(&codex), "a terminal Codex too");
        let mut placeless = ended.clone();
        placeless.project = None;
        assert!(!resumes_from_a_terminal(&placeless));
    }

    #[test]
    fn resumed_session_follows_runtime_vouching_conversation_and_transient_agy_binding() {
        let mut agy_prior = record("agy-old", Some("conv-1"));
        agy_prior.spec.runtime = "antigravity".into();
        agy_prior.status = crate::AgentStatus::Exited { code: Some(0) };
        agy_prior.conversation = Some("conv-2".into());

        let mut agy_fresh = record("agy-new", Some("conv-2"));
        agy_fresh.spec.runtime = "antigravity".into();
        assert_eq!(
            resumed_session([&agy_prior, &agy_fresh], &agy_fresh)
                .into_iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["agy-old"],
            "matches the switched conversation reported on the ended Antigravity record"
        );

        let mut agy_old_conv = record("agy-stale", Some("conv-1"));
        agy_old_conv.spec.runtime = "antigravity".into();
        assert!(
            resumed_session([&agy_prior, &agy_old_conv], &agy_old_conv).is_empty(),
            "does not match an superseded session_id once conversation moved on"
        );

        let mut transient_binding = crate::InputBinding {
            provider: crate::ProviderGeneration {
                process: crate::ProcessIdentity {
                    pid: 4243,
                    started_at: agy_prior.created_at,
                },
                session: "conv-2".into(),
                profile: String::new(),
            },
            controller: crate::ProcessIdentity {
                pid: 4242,
                started_at: agy_prior.created_at,
            },
            controller_since: agy_prior.created_at,
            token_sha256: String::new(),
            bound_at: agy_prior.created_at,
            controller_generations: 1,
            uncertain: Vec::new(),
            launch: None,
            restart: Default::default(),
        };
        agy_prior.input_binding = Some(transient_binding.clone());
        assert_eq!(
            resumed_session([&agy_prior, &agy_fresh], &agy_fresh).len(),
            1,
            "ended Antigravity record with transient launch: None binding stays eligible"
        );
        assert!(resumes_from_a_terminal(&agy_prior));

        let mut codex_prior = agy_prior.clone();
        codex_prior.spec.runtime = "codex".into();
        let mut codex_fresh = agy_fresh.clone();
        codex_fresh.spec.runtime = "codex".into();
        assert!(
            resumed_session([&codex_prior, &codex_fresh], &codex_fresh).is_empty(),
            "transient binding allowance is restricted to Antigravity"
        );

        transient_binding.launch = Some(crate::ControllerLaunch {
            executable: std::path::PathBuf::from("/usr/bin/agy"),
            args: Vec::new(),
            cwd: agy_prior.spec.workdir.clone().unwrap(),
            env: Default::default(),
        });
        agy_prior.input_binding = Some(transient_binding);
        assert!(
            resumed_session([&agy_prior, &agy_fresh], &agy_fresh).is_empty(),
            "non-transient Antigravity input binding is refused"
        );

        let mut oc_prior = record("oc-old", Some("ses-1"));
        oc_prior.spec.runtime = "opencode".into();
        oc_prior.status = crate::AgentStatus::Exited { code: Some(0) };
        let mut oc_fresh = record("oc-new", Some("ses-1"));
        oc_fresh.spec.runtime = "opencode".into();
        assert_eq!(resumed_session([&oc_prior, &oc_fresh], &oc_fresh).len(), 1);

        let mut gemini_prior = record("gem-old", Some("g-1"));
        gemini_prior.spec.runtime = "gemini-cli".into();
        gemini_prior.status = crate::AgentStatus::Exited { code: Some(0) };
        let mut gemini_fresh = record("gem-new", Some("g-1"));
        gemini_fresh.spec.runtime = "gemini-cli".into();
        assert!(
            resumed_session([&gemini_prior, &gemini_fresh], &gemini_fresh).is_empty(),
            "non-vouching MCP-only runtime is refused"
        );
    }

    #[test]
    fn every_runtime_in_catalog_has_reconnect_decision_without_card_keys() {
        for spec in crate::runtime::RUNTIMES {
            for windows in [false, true] {
                match reconnect_support_on(spec.name, windows) {
                    ReconnectSupport::Supported => {
                        assert!(
                            matches!(spec.name, "claude-code" | "codex")
                                || (spec.name == "antigravity" && !windows),
                            "unexpected supported runtime {} (windows={windows})",
                            spec.name
                        );
                    }
                    ReconnectSupport::Unsupported(reason) => {
                        assert!(
                            !reason.is_empty(),
                            "empty refusal for {} (windows={windows})",
                            spec.name
                        );
                        assert!(
                            !reason.contains("AD-"),
                            "refusal must not expose internal board card keys: {reason}"
                        );
                        if spec.name == "antigravity" && windows {
                            assert!(reason.contains("Windows"), "{reason}");
                        } else {
                            assert!(
                                reason.contains(spec.label)
                                    && reason.contains("agentdocker start")
                                    && reason.contains("--take-over-from"),
                                "refusal for {} must name tool and working alternative: {reason}",
                                spec.name
                            );
                        }
                    }
                }
            }
        }
        assert!(matches!(
            reconnect_support(HUMAN_RUNTIME),
            ReconnectSupport::Unsupported(_)
        ));
        match reconnect_support("mystery-agent") {
            ReconnectSupport::Unsupported(reason) => {
                assert!(reason.contains("mystery-agent") && !reason.contains("AD-"));
            }
            ReconnectSupport::Supported => panic!("unknown runtime must not be supported"),
        }
    }

    #[test]
    fn reconnect_mode_follows_record_ownership_and_caller() {
        for runtime in ["claude-code", "codex", "antigravity"] {
            let mut terminal = record("t", Some("12345678-1234-4123-8123-123456789abc"));
            terminal.spec.runtime = runtime.into();
            terminal.managed = false;
            let mut managed = terminal.clone();
            managed.managed = true;

            assert_eq!(
                reconnect_mode(&terminal, false, false),
                ReconnectMode::SupervisedDetached
            );
            assert_eq!(
                reconnect_mode(&terminal, true, true),
                ReconnectMode::SupervisedDetached
            );
            assert_eq!(
                reconnect_mode(&managed, true, false),
                ReconnectMode::SupervisedAttach
            );
            assert_eq!(
                reconnect_mode(&managed, false, false),
                ReconnectMode::SupervisedDetached
            );
            let expected_terminal = if runtime == "claude-code" {
                ReconnectMode::SupervisedAttach
            } else {
                ReconnectMode::ForegroundNative
            };
            assert_eq!(reconnect_mode(&terminal, true, false), expected_terminal);
        }
    }

    #[test]
    fn relaunch_check_supports_codex_and_antigravity_and_guards_bindings() {
        let uuid = "12345678-1234-4123-8123-123456789abc";
        let mut codex = record("codex-ended", Some(uuid));
        codex.spec.runtime = "codex".into();
        codex.status = crate::AgentStatus::Exited { code: Some(0) };
        let mut codex_launch = AgentSpec {
            runtime: "codex".into(),
            command: vec![
                "/bin/agentdocker".into(),
                "codex-input".into(),
                "--resume".into(),
                uuid.into(),
                "--".into(),
                "/bin/codex".into(),
                "-c".into(),
                "approval_policy=\"never\"".into(),
            ],
            workdir: codex.spec.workdir.clone(),
            tty: true,
            ..Default::default()
        };
        codex_launch
            .env
            .insert(crate::readiness::CODEX_INPUT_ENV.into(), "1".into());
        assert!(relaunches_here_on(&codex, false));
        assert_eq!(relaunch_check_on(&codex, &codex_launch, false), Ok(()));

        // Clean dead input_binding on Codex is permitted; uncertain messages fail closed.
        let mut binding = crate::InputBinding {
            provider: crate::ProviderGeneration {
                process: crate::ProcessIdentity {
                    pid: 8,
                    started_at: codex.created_at,
                },
                session: uuid.into(),
                profile: "/tmp/codex".into(),
            },
            controller: crate::ProcessIdentity {
                pid: 9,
                started_at: codex.created_at,
            },
            controller_since: codex.created_at,
            token_sha256: String::new(),
            bound_at: codex.created_at,
            controller_generations: 1,
            uncertain: Vec::new(),
            launch: None,
            restart: Default::default(),
        };
        codex.input_binding = Some(binding.clone());
        assert!(relaunches_here_on(&codex, false));
        assert_eq!(relaunch_check_on(&codex, &codex_launch, false), Ok(()));

        binding
            .uncertain
            .push(crate::MessageId::from("m-1".to_owned()));
        codex.input_binding = Some(binding);
        assert!(!relaunches_here_on(&codex, false));
        assert!(
            relaunch_check_on(&codex, &codex_launch, false)
                .unwrap_err()
                .contains("unconfirmed")
        );

        // Antigravity uses latest `conversation` after `/clear` and is refused on Windows.
        let mut agy = record("agy-ended", Some("conv-1"));
        agy.spec.runtime = "antigravity".into();
        agy.status = crate::AgentStatus::Exited { code: Some(0) };
        agy.conversation = Some("conv-2".into());
        let agy_launch = AgentSpec {
            runtime: "antigravity".into(),
            command: vec![
                "/bin/agentdocker".into(),
                "agy".into(),
                "--managed-program".into(),
                "/bin/agy".into(),
                "--".into(),
                "--conversation".into(),
                "conv-2".into(),
            ],
            workdir: agy.spec.workdir.clone(),
            tty: true,
            ..Default::default()
        };
        assert!(relaunches_here_on(&agy, false));
        assert!(!relaunches_here_on(&agy, true));
        assert_eq!(relaunch_check_on(&agy, &agy_launch, false), Ok(()));
        assert!(
            relaunch_check_on(&agy, &agy_launch, true)
                .unwrap_err()
                .contains("Windows")
        );
    }

    #[test]
    fn duplicate_name_rows_get_unambiguous_reconnect_references() {
        let mut older = record("aaaaaaaaaaaaaaaa1111111111111111", Some("conv-old"));
        older.spec.name = "reviewer".into();
        older.status = crate::AgentStatus::Exited { code: Some(0) };
        older.finished_at = Some(older.created_at + chrono::Duration::minutes(5));

        let mut newer = record("bbbbbbbbbbbbbbbb2222222222222222", Some("conv-new"));
        newer.spec.name = "reviewer".into();
        newer.status = crate::AgentStatus::Exited { code: Some(0) };
        newer.finished_at = Some(older.created_at + chrono::Duration::minutes(15));

        let project_a = older.project.as_ref().map(ProjectRef::id);
        let project_b = Some(ProjectRef::directory("/fixture/other").id());
        let project_c = Some(ProjectRef::directory("/fixture/unrelated").id());

        // 0. Without a record list to verify uniqueness, fall back safely to the short id.
        assert_eq!(
            reconnect_reference(&newer, std::iter::empty::<&AgentRecord>(), false),
            newer.id.short()
        );

        // 1. Same-project duplicate names (no namesake in another project):
        // newest wins by bare name, older gets its short id, and both resolve
        // back to their exact row from every caller project.
        let single_project_agents = vec![older.clone(), newer.clone()];
        let newer_ref = reconnect_reference(&newer, &single_project_agents, false);
        let older_ref = reconnect_reference(&older, &single_project_agents, false);
        assert_eq!(newer_ref, "reviewer");
        assert_eq!(older_ref, older.id.short());
        for caller in [
            project_a.as_ref(),
            project_b.as_ref(),
            project_c.as_ref(),
            None,
        ] {
            for (row, reference) in [(&newer, &newer_ref), (&older, &older_ref)] {
                assert_eq!(
                    resolve_reconnect_target(
                        &single_project_agents,
                        &BTreeMap::new(),
                        reference,
                        caller,
                        false,
                    ),
                    ReconnectLookup::Found(row),
                    "row reference `{reference}` must resolve to {} from caller {caller:?}",
                    row.id
                );
            }
        }

        // 2. Two projects sharing a name (`zindle` in project A and project B):
        // neither row may print bare `zindle` because running it from the other
        // project or an unrelated checkout would hit the wrong session. Both
        // emit their short id, which brings back that exact row everywhere.
        let mut zindle_a = record("cccccccccccccccc1111111111111111", Some("conv-a"));
        zindle_a.spec.name = "zindle".into();
        zindle_a.status = crate::AgentStatus::Exited { code: Some(0) };
        zindle_a.finished_at = Some(older.created_at + chrono::Duration::minutes(10));

        let mut zindle_b = record("dddddddddddddddd2222222222222222", Some("conv-b"));
        zindle_b.spec.name = "zindle".into();
        zindle_b.status = crate::AgentStatus::Exited { code: Some(0) };
        zindle_b.project = Some(ProjectRef::directory("/fixture/other"));
        zindle_b.spec.workdir = Some("/fixture/other".into());
        zindle_b.finished_at = Some(older.created_at + chrono::Duration::minutes(30));

        let two_project_agents = vec![zindle_a.clone(), zindle_b.clone()];
        let ref_a = reconnect_reference(&zindle_a, &two_project_agents, false);
        let ref_b = reconnect_reference(&zindle_b, &two_project_agents, false);
        assert_eq!(ref_a, zindle_a.id.short());
        assert_eq!(ref_b, zindle_b.id.short());
        for caller in [
            project_a.as_ref(),
            project_b.as_ref(),
            project_c.as_ref(),
            None,
        ] {
            for (row, reference) in [(&zindle_a, &ref_a), (&zindle_b, &ref_b)] {
                assert_eq!(
                    resolve_reconnect_target(
                        &two_project_agents,
                        &BTreeMap::new(),
                        reference,
                        caller,
                        false,
                    ),
                    ReconnectLookup::Found(row),
                    "two-project reference `{reference}` must resolve to {} from caller {caller:?}",
                    row.id
                );
            }
        }
    }
}
