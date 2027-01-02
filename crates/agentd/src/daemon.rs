//! Daemon state and request handling.
//!
//! Locking discipline: every method locks at most one mutex at a time, so
//! there is no lock ordering to get wrong. Locks are `std::sync::Mutex`
//! because no lock is ever held across an `.await`.
//!
//! Durability: the in-memory registry, lease table, and inboxes are the
//! source of truth for reads; every mutation is written through to the
//! [`Store`] so a restarted daemon rebuilds the same state.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use agentdocker_core::journal::{Reader, cursor_donor, digest as render_digest, initial_cursor};
use agentdocker_core::paths;
use agentdocker_core::session::{Transfer, TransferState, Unacknowledged};
use agentdocker_core::{
    AgentId, AgentRecord, AgentSpec, AgentStatus, Attribution, Change, ChangeKind, Claimed,
    Destination, DiscoveredProcess, Envelope, ErrorCode, Event, EventKind, JournalEntry,
    JournalKind, Lease, LeaseError, LeaseId, LeaseMode, LeaseTable, MessageId, ProjectId,
    ProjectRef, ProjectSource, Registry, RegistryError, Request, ResourceKey, Response, StopIntent,
    SummarySource, VcsState,
    channel::{Channel, ChannelId},
    journal::{cap_paths, synthesise_summary},
    topic_matches,
};
use agentdocker_core::{DigestBudget, DigestRequest};
use chrono::{DateTime, Duration, Utc};
#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
use nix::unistd::Pid;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tracing::{debug, error, info, warn};

use agentdocker_host::{multiplexer, procinfo, project, vcs};

use crate::store::{ChangesQuery, JournalQuery, Store};
use crate::supervisor;
mod access;
mod acting;
pub(crate) mod authorship;
mod binding;
pub(crate) mod brief;
mod channels;
mod checkouts;
mod closing;
// Codex's shared server listens on a Unix socket; Windows has none.
#[cfg(unix)]
pub(crate) mod codex_threads;
mod containers;
mod contests;
mod conversations;
mod discovery;
mod gate_runs;
mod handoff;
pub(crate) mod herdr;
pub mod humans;
mod images;
mod inbound;
mod inbox;
mod journal;
mod judge;
mod launch;
mod leases;
mod markers;
mod model_report;
pub(crate) mod otlp;
mod panes;
mod pause;
mod person;
pub mod policies;
mod provider;
mod read_content;
mod recovery;
mod relay;
mod release_requests;
pub mod reload;
mod repo_clean;
mod restarts;
mod restore;
mod retained;
mod retention;
mod review;
mod roles;
mod secret_reviews;
mod shutdown;
mod standby;
mod tasks;
mod teams;
mod topics;
mod transport;
mod usage;
mod waiting;
mod webhooks;
mod working;
mod worktrees;

/// Unacknowledged addressed messages per agent. Live streams do not consume them.
const INBOX_CAPACITY: usize = 1000;
const INBOX_BYTES: usize = 4 * 1024 * 1024;
/// How long the person's word to everyone in a project waits for a session
/// that opens there after it, and how many of their latest messages are
/// looked at.
const CATCH_UP_WINDOW: Duration = Duration::hours(1);
const CATCH_UP_MESSAGES: usize = 50;

fn message_bytes(message: &Envelope) -> usize {
    // Refuse admission if a future envelope representation cannot be encoded.
    serde_json::to_vec(message).map_or(usize::MAX, |bytes| bytes.len())
}
/// Leases longer than this are clamped; a TTL is a liveness bound, not a
/// reservation.
const MAX_LEASE_TTL_SECS: u64 = 24 * 60 * 60;
/// Stored event history is trimmed to this many entries.
const EVENT_HISTORY: usize = 10_000;
/// Change observations kept per project. The ledger answers "who touched
/// what lately" (`changes`, `blame`, stale reads), not history; a hundred
/// thousand rows a project was fifty megabytes of database on a busy
/// checkout, for a daemon meant to be light.
const CHANGE_HISTORY: usize = 20_000;
/// The daemon's own log is trimmed past this many bytes.
const DAEMON_LOG_CAP: u64 = 4 * 1024 * 1024;
/// Longest a `managed && Created` launch is treated as actively running when
/// checking for a live duplicate session, so even a stalled spawn cannot
/// refuse hand resumes indefinitely.
pub(super) const LAUNCH_GUARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Longest a claim may wait for a conflicting lease to clear.
const MAX_WAIT_SECS: u64 = 600;

/// `now - secs` when that is representable. An age beyond what the clock can
/// express is older than anything stored, so `None` means "nothing is that
/// old" rather than a panic.
fn cutoff_before(secs: u64) -> Option<DateTime<Utc>> {
    let age = Duration::try_seconds(i64::try_from(secs).ok()?)?;
    Utc::now().checked_sub_signed(age)
}
/// How long `git` may take to find a repository's root commit before the
/// project falls back to grouping by path for this daemon run.
const FINGERPRINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// How long `git log` may take to name a commit for a journal entry.
const SUBJECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Newest journal entries kept in memory per active project.
const JOURNAL_RING: usize = 256;
/// A project's ring is dropped this long after its last live agent left.
const RING_IDLE: std::time::Duration = std::time::Duration::from_secs(600);
/// How long a release waits for the watcher to flush pending observations.
const WATCHER_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
/// How long a registration waits for the watcher to cover its checkout.
const WATCHER_ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
/// How long a launch waits for it. Nothing has started yet, and a new
/// worktree on a busy machine (builds writing thousands of files in other
/// watched checkouts) can take seconds to cover: failing the launch over
/// it left the agent dead before it began.
const WATCHER_LAUNCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Ledger rows examined per released resource when building an entry.
const RELEASE_SCAN: usize = 10_000;
/// Entries after a cursor a digest reads from the store at most; older
/// ones beyond that are not counted.
const DIGEST_SCAN: usize = 1_000;
/// The human's cursor key: `journal --new` reads as this.
const USER_READER: &str = "user";
/// Ledger rows an overlap query reads at most, newest first.
const OVERLAP_SCAN: usize = 50_000;
/// Rows an overlap query reads per hold of the state lock.
const OVERLAP_PAGE: usize = 2_000;

/// Maximum foreground wait while failed-launch supervision stops its owned group.
const SUPERVISION_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Why a registration of Codex's detached app-server is refused.
const DETACHED_CODEX_HOST: &str = "this process is Codex's detached app-server, which hosts a \
     Codex session's MCP servers and is not a session; its tool calls act as the Codex \
     conversation that makes them";

/// A document written or removed in the same transaction as a message,
/// with the event that announces it: what must not exist without the
/// words that go with it.
pub(crate) struct DocumentTransition {
    pub kind: &'static str,
    pub id: String,
    /// The document to put, or none to delete it.
    pub value: Option<serde_json::Value>,
    pub event: EventKind,
    /// Leases released in the same transaction, each with its
    /// `lease_released`: an accepted release request lets go of them with
    /// its answer, or not at all.
    pub released: Vec<Lease>,
    /// The journal entry that records them; its sequence is given here.
    pub journal: Option<JournalEntry>,
    /// A question settled without an answer in the same commit — the card
    /// a held message rode on, once the message goes out — closed with
    /// `question_closed {answer: None, reason: released}`. Nothing is sent
    /// when that card is no longer open.
    pub closes: Option<MessageId>,
}

/// Whether `response` is the refusal `failure` names: an error of its code.
fn same_refusal(failure: &Response, response: &Response) -> bool {
    matches!(
        (failure, response),
        (Response::Error { code: a, .. }, Response::Error { code: b, .. }) if a == b
    )
}

/// One installation of a run's control and terminal in the daemon's maps: a
/// number never given twice, so what one supervision put there is told from
/// what a later one did under the same agent id, a later receiver for the
/// same run included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Install(u64);

/// Which run of an agent id a supervision is for: its owner and its child,
/// as the record carries them once the run is written there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunKey {
    pub owner: agentdocker_core::session::SessionOwner,
    pub pid: Option<u32>,
    pub started_at: Option<DateTime<Utc>>,
}

impl RunKey {
    /// The record still carries this run.
    pub(crate) fn is(&self, record: &AgentRecord) -> bool {
        record.owner.as_ref() == Some(&self.owner)
            && record.pid == self.pid
            && record.process_started_at == self.started_at
    }

    /// The record carries this run as far as it says: the same owner and
    /// child, and the same birth of the child where the record has one. A
    /// record can lack it (it could not be read when the run was written,
    /// or an older daemon wrote the row), and a run is not another run
    /// for that. Enough for a supervision whose own installation is still
    /// in place; with none in place the record must say all of it.
    fn fits(&self, record: &AgentRecord) -> bool {
        record.owner.as_ref() == Some(&self.owner)
            && record.pid == self.pid
            && record
                .process_started_at
                .is_none_or(|started_at| Some(started_at) == self.started_at)
    }
}

/// What the end of a run says of the owner that held it, and so whether
/// the owner is kept as still to be let go ([`Unacknowledged`]).
#[derive(Clone, Copy)]
enum Leaves<'a> {
    /// The owner of this run, which the supervision that ends it names.
    /// The record may not carry it yet (a launch that failed before its
    /// start was written).
    Owner(&'a RunKey),
    /// The owner the record carries, where it is a managed agent's and
    /// has one: an end nobody's supervision made.
    Recorded,
    /// Nobody: whoever ends the run found its owner gone, with nothing of
    /// its own at the address. Nothing is kept of it.
    Nobody,
}

/// What one supervision holds of its own, and names with everything it
/// asks of the daemon afterwards: the agent, the run, and its installation.
/// An agent id alone names whatever is there now, which a supervision that
/// was overtaken (a relaunch, a restart, another receiver) must not touch.
#[derive(Clone, Debug)]
pub(crate) struct Supervision {
    pub agent: AgentId,
    install: Install,
    run: RunKey,
}

/// What one installation put in place for the agent: the stop channel of
/// its run and, where the run has one, its terminal. They are one entry so
/// that whoever is asked to stop and whoever is attached to are the same
/// installation's, always.
struct Control {
    install: Install,
    sender: watch::Sender<Option<bool>>,
    /// The run's terminal, when it was given one. Cloned out under the
    /// state lock; what is done with it is done after the lock is let go.
    session: Option<supervisor::Session>,
    /// The run this installation is for is on the record. False from a
    /// launch's installation until its start is committed, and for good
    /// where that commit fails: such a start is on no record, and what
    /// the record carries is from before it.
    written: bool,
}

/// What became of a supervision's word that its run ended
/// ([`Daemon::end_supervised`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The end is the record's: written by this call, or found written.
    /// `finished_at` is the record's as it then stood, which tells this
    /// ending from a later run's, and `status` is the ending the record
    /// holds, which is not the caller's where the end was found written.
    Recorded {
        finished_at: Option<DateTime<Utc>>,
        status: AgentStatus,
    },
    /// Nothing was written: the store is unavailable or refused. Whatever
    /// evidence of the exit the caller holds is kept.
    NotWritten,
    /// Not this supervision's to end: another installation holds the
    /// agent's control, or the record carries another run. Nothing was
    /// changed. `same_run` says the record's live run is this
    /// supervision's own, held now by another receiver, whose business the
    /// run's end and its owner are.
    Superseded { same_run: bool },
}

/// What a scheduled restart was told when it asked to go on
/// ([`Daemon::admit_restart`]).
pub(crate) enum RestartAdmission {
    Admitted(InFlight),
    /// The record has another ending than the one the restart was
    /// scheduled for: nothing was moved.
    Superseded,
    Refused(Box<Response>),
}

/// A supervision at work, counted from its start to the last thing it
/// tidies ([`Daemon::supervising`]). The end of a run is recorded, and its
/// control taken out, before its owner is acknowledged and reaped and its
/// report and socket are removed: shutdown waits for these too before it
/// sweeps the session directory.
pub(crate) struct Supervising(Arc<Daemon>);

impl Drop for Supervising {
    fn drop(&mut self) {
        self.0
            .supervisions
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What became of one attempt to end a run ([`State::end_run`]).
#[must_use]
pub(super) enum RunEnded {
    /// This call wrote the end and published its `agent_exited`.
    Committed(AgentRecord),
    /// Nothing was written: the store is unavailable, failed on this
    /// write, or the write was fenced.
    NotWritten,
    /// The run had already ended (or there is no such record): it is as
    /// found, and this call wrote nothing.
    NotLive(Option<AgentRecord>),
}

/// What became of a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
enum Persisted {
    Committed,
    /// Fenced: nothing was written and nothing is wrong. Memory stays.
    Skipped,
    /// The store failed and the failure is latched.
    Failed,
}

/// One admitted mutation in progress; dropping it, however the request
/// ends, releases its place.
///
/// Dropping it takes the state lock, so it must never be dropped by a
/// holder of a state guard. It holds: the place lives in the `ADMISSION`
/// scope and goes with the handler's future, after every guard the
/// handler took; `done_writing` and `answer_settled` take it outside any
/// hold; and
/// `readmit_locked` hands a place out of the hold that made it, never
/// dropping one inside it.
pub(crate) struct InFlight(Arc<Daemon>);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}

tokio::task_local! {
    /// The admitted mutation's place, kept where its handler can give it
    /// up: a request that has written what it will write and now only
    /// waits (an `ask` for its answer, a `claim --wait` for its lease)
    /// must not hold an offer back for as long as it waits.
    static ADMISSION: std::cell::RefCell<Admission>;
}

/// What a request's handler can say about its admission while it runs.
struct Admission {
    /// Its place, while it holds one.
    place: Option<InFlight>,
    /// Its answer was settled by a write that landed ([`Daemon::answer_settled`]):
    /// a write the fence skips after it is not its failure.
    settled: bool,
}

/// A recovery write held back until this process is allowed to write.
/// A recovery write a fenced open held back for the acceptance. It takes
/// its event sequence numbers when it runs, from the number given, and
/// says how many it used: assigned at open they would sit below the
/// acceptance's, a hole in the durable head if anything stopped between.
type DeferredWrite = Box<dyn FnOnce(&Store, u64) -> anyhow::Result<u64> + Send>;

/// Who may write the database from this process.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Coordination {
    Serving,
    /// An offer is open; every write here is refused until it is settled.
    Quiescing {
        transfer: String,
        /// This process made the offer; otherwise it opened while another
        /// daemon's offer was open. Said in `ping`, and nothing else
        /// depends on it.
        offered: bool,
    },
    /// The successor accepted; this process is leaving without writing.
    Transferred {
        transfer: String,
    },
}

/// Whether a request would write coordination state. Reads are served
/// throughout a transfer from the projection this process still holds;
/// everything else answers `transferring` until a coordinator owns the
/// database again. `Shutdown` and `Reload` steer the daemon itself
/// rather than its data: neither is fenced, and neither counts as a
/// mutation in flight, or a reload would refuse itself. A journal digest
/// writes only when it advances the reader's cursor. Public because the
/// MCP server's tests check each tool's `readOnlyHint` against it.
pub fn mutates(request: &Request) -> bool {
    !matches!(
        request,
        Request::Shutdown
            | Request::PrepareDaemonStop { .. }
            | Request::CancelDaemonStop { .. }
            | Request::Reload
            | Request::Ping
            | Request::DaemonProcess
            | Request::Images
            | Request::Stale { .. }
            | Request::Reads { .. }
            | Request::Checkpoints { .. }
            | Request::Handoffs { .. }
            | Request::Validations { .. }
            | Request::WorktreeDiff { .. }
            | Request::ReviewBranch { .. }
            | Request::ReviewGate { .. }
            | Request::GateRuns { .. }
            | Request::Verdicts { .. }
            | Request::Authorship { .. }
            | Request::List { .. }
            | Request::Inspect { .. }
            | Request::Restarts { .. }
            | Request::Changes { .. }
            | Request::Overlap { .. }
            | Request::Questions { .. }
            | Request::Activity { .. }
            | Request::Waiting
            | Request::Pauses
            | Request::Contests { .. }
            | Request::Journal { digest: None, .. }
            | Request::Journal {
                digest: Some(DigestRequest { advance: false, .. }),
                ..
            }
            | Request::Channels { .. }
            | Request::Conversations { .. }
            | Request::History { .. }
            | Request::Delivery { .. }
            | Request::Thread { .. }
            | Request::SearchMessages { .. }
            | Request::Leases { .. }
            | Request::WebhookDeliveries { .. }
            | Request::Tasks { .. }
            | Request::TaskGet { .. }
            | Request::Boards { .. }
            | Request::Rules { .. }
            | Request::Tags { .. }
            | Request::RoleCatalog { .. }
            | Request::Crew { .. }
            | Request::TaskSearch { .. }
            | Request::Plans { .. }
            | Request::PlanGet { .. }
            | Request::MemorySearch { .. }
            | Request::MemoryProfile { .. }
            | Request::Brief { .. }
            | Request::Files { .. }
            | Request::FileGet { .. }
            | Request::Usage { .. }
            | Request::Events { .. }
            | Request::ResumeEvents { .. }
            | Request::Logs { .. }
            | Request::PeekInput { .. }
            | Request::Subscribe { .. }
            | Request::Attach { .. }
    )
}

pub struct Daemon {
    pub home: PathBuf,
    pub socket: PathBuf,
    started: Instant,
    state: Mutex<State>,
    shutdown: Notify,
    /// Asks the watcher to flush pending observations now; set once the
    /// watcher runs. Never held across an await.
    watcher_flush: Mutex<Option<mpsc::Sender<oneshot::Sender<()>>>>,
    container_backend: Arc<dyn agentdocker_host::containers::ContainerBackend>,
    container_slots: Arc<tokio::sync::Semaphore>,
    /// Asks the watcher to reconcile its watches now, so a checkout is
    /// covered from the moment its first agent is registered rather than
    /// from the next tick. Starts `Off`; the daemon's main says when a
    /// watcher is coming so registrations wait for it instead.
    watcher_attach: watch::Sender<WatcherLink>,
    /// The restricted container endpoint: where it serves, or why it does
    /// not. Grants need it; the host socket does not.
    restricted: Mutex<RestrictedEndpoint>,
    /// The next [`Install`], counted outside the state lock: a supervision
    /// is named before anything of it is installed.
    installs: std::sync::atomic::AtomicU64,
    /// Supervisions at work, their tidying after a recorded end included
    /// ([`Supervising`]).
    supervisions: std::sync::atomic::AtomicUsize,
    /// One scan at a time: the tick and an on-demand `discover` must not
    /// interleave scans. A flag and notification allow callers to join a
    /// pending scan without holding any lock across async work.
    scanning: std::sync::atomic::AtomicBool,
    /// A memory mirror run is under way; the next waits for the next tick.
    mirroring: std::sync::atomic::AtomicBool,
    /// The opt-in judge's screens, budget and status, off the state lock;
    /// never held across an await or with another lock.
    judge: Mutex<judge::Judge>,
    /// A judge pass is under way; the next waits for the next tick.
    judging: std::sync::atomic::AtomicBool,
    /// The judge's own read of the file and key is under way, apart from
    /// any pass, so a switch-off is seen while a pass waits on an answer.
    judge_watching: std::sync::atomic::AtomicBool,
    scan_finished: Notify,
    /// How session owners are run: as processes of the daemon binary, or
    /// in-process where no daemon binary is on hand (tests).
    owner_mode: supervisor::OwnerMode,
    /// The webhook sinks, run off the state lock; never held across an
    /// await.
    webhooks: Mutex<webhooks::Sinks>,
    /// The listener and daemon lock, kept here from serving onward so a
    /// handover can pass them to a successor. Never held across an await.
    held: Mutex<Option<reload::Held>>,
    /// Signalled once a successor is serving and this daemon may leave.
    transferred_exit: Notify,
    /// Signalled when an in-flight worktree creation on a repository finishes
    /// (reaching zero for that repository), waking a waiting `RepoClean`.
    repo_clean_notify: Notify,
    /// A test's hold inside `RepoClean` after entering `cleaning_repos` and
    /// draining in-flight creations, so a concurrent `worktree_create` can race
    /// against it. Taken once; never held across an await.
    #[cfg(test)]
    repo_clean_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// A test's hold inside `worktree_create` while holding a
    /// `CreatingWorktree` guard, so `RepoClean`'s bounded wait can be exercised.
    #[cfg(test)]
    worktree_create_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// A test's hold inside `worktree_create` right before `seed_build_dirs`
    /// (after releasing `ledger_lock` and `CreatingWorktree`), so concurrent
    /// worktree creations during seeding can be verified.
    #[cfg(test)]
    seed_build_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// A test's bound on how long `RepoClean` waits for in-flight worktree
    /// creations to drain before returning `Conflict`.
    #[cfg(test)]
    repo_clean_wait_limit: Mutex<Option<std::time::Duration>>,
    /// A test's hold on a relaunch between its checks and its commit, so
    /// the record can be changed underneath it. Taken once; never held
    /// across an await.
    #[cfg(test)]
    relaunch_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// The tasks a test has asked to fail where they stand (`fail_point`).
    #[cfg(test)]
    fail_points: Mutex<HashSet<&'static str>>,
    /// A test's pause in a registration, after its check and before the
    /// lock that commits it, met twice. Never held across an await.
    #[cfg(test)]
    register_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// A test's pause in a worktree's removal, after the step that found
    /// it idle and reserved it and before git is asked, met twice. Never
    /// held across an await.
    #[cfg(test)]
    removal_hold: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// A test's hold on one agent's claim at one point of its wait
    /// (`waiting::ClaimPoint`), so another claim can act in between. Taken
    /// once; never held across an await.
    #[cfg(test)]
    claim_hold: Mutex<Option<waiting::ClaimHold>>,
    /// Where a test's runtime inventory looks: a bare machine beneath the
    /// daemon's home unless the test lays out another, so no test reads
    /// the home, `PATH` or browsers of the machine it runs on. Never held
    /// across an await.
    #[cfg(test)]
    runtime_roots: Mutex<agentdocker_host::runtimes::Roots>,
    /// A test's bound on a brief's cold reads in place of
    /// `brief::COLD_READ`, so whether a test passes never rests on how
    /// fast the machine runs git. Never held across an await.
    #[cfg(test)]
    cold_read: Mutex<Option<std::time::Duration>>,
    /// What was found of the processes that asked to act as the person.
    /// Never held with the state lock.
    peers: Mutex<person::Peers>,
    /// Whether a request acting as the person is checked against the
    /// process that sent it (`AGENTDOCKER_PERSON_CHECK=off` at start, for a
    /// test harness's own daemon, turns it off).
    person_check: bool,
    /// Whether a request acting as an agent is checked against the process
    /// that sent it (`AGENTDOCKER_AGENT_CHECK=off` at start, for a test
    /// harness's own daemon, turns it off).
    agent_check: bool,
    /// The `agentdocker` command the post-commit hook of a worktree the
    /// daemon creates reports with: the CLI beside the daemon, when it is
    /// there. Never held across an await.
    witness_cli: Mutex<Option<PathBuf>>,
}

/// Release the scan slot and wake joiners on completion or cancellation.
struct ScanGuard<'a> {
    scanning: &'a std::sync::atomic::AtomicBool,
    finished: &'a Notify,
}

impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        self.scanning
            .store(false, std::sync::atomic::Ordering::Release);
        self.finished.notify_waiters();
    }
}

/// The last process scan.
#[derive(Default)]
struct Discovered {
    at: Option<Instant>,
    processes: Vec<DiscoveredProcess>,
    error: Option<String>,
}

/// A `discover` younger than this answers from the last scan.
const DISCOVERY_FRESH: std::time::Duration = std::time::Duration::from_secs(4);

/// The restricted endpoint's state, as `ping` and `grant-access` see it.
#[derive(Clone, Debug)]
pub enum RestrictedEndpoint {
    Starting,
    On(PathBuf),
    Off(String),
}

/// Whether registrations can ask the watcher to cover their checkout.
#[derive(Clone)]
enum WatcherLink {
    /// Explicitly embedded without a watcher (unit tests).
    Off,
    Unavailable(String),
    /// One is being spawned; wait for it rather than skip it.
    Starting,
    On(mpsc::Sender<WatcherAttachment>),
}

pub(crate) struct WatcherAttachment {
    pub checkout: PathBuf,
    pub ack: oneshot::Sender<Result<(), String>>,
}

/// One synchronous transition owns memory, persistence and publication.
/// Host I/O and waits are performed before or after this guard, never across await.
struct State {
    discovered: Discovered,
    store: Store,
    storage_error: Option<String>,
    /// Cards an agent is being started on, by the rule that asked (none
    /// for the person): not started on twice, and counted against the
    /// rule's limit until the agent has the card.
    starting_cards: BTreeMap<agentdocker_core::TaskId, Option<String>>,
    /// Watcher attachment/gap boundary for each checkout. An attachment and
    /// a flush acknowledgement do not prove OS event completeness; clearing a
    /// changed read additionally requires matching current content evidence.
    ledger_since: HashMap<PathBuf, DateTime<Utc>>,
    content_proofs: read_content::Proofs,
    /// Whether this process may write the database. Serving is the
    /// ordinary case. Offering a transfer stops every writer here,
    /// request or tick, until the successor accepts (this process exits
    /// without touching agents) or the offer is aborted (writing resumes).
    /// A process that opened the database while an offer was pending
    /// starts fenced and may write only after accepting as the successor.
    coordination: Coordination,
    /// The successor a handover in flight may let reach session owners, by
    /// pid and birth as read when it was named: held in memory only, and
    /// taken away the moment the attempt is given up, whatever the store
    /// manages to record.
    owner_successor: Option<(u32, DateTime<Utc>)>,
    /// Startup recovery writes held back by a fenced open; the successor
    /// runs them immediately after accepting, before serving anything.
    deferred_recovery: Vec<DeferredWrite>,
    /// Mutating requests admitted past the fence and still executing. An
    /// offer waits for this to reach zero so its final write follows every
    /// side effect it might otherwise race.
    in_flight: usize,
    prepared_stop: Option<shutdown::Preparation>,
    /// The last write was skipped by the fence. Every existing "did it
    /// land" check reads `write_failure()`, so a skip is reported there
    /// as `transferring` until a later write lands or the offer is
    /// aborted; unlike a storage failure it is not latched for good, and
    /// unlike one it never refuses a read.
    skipped_write: bool,
    registry: Registry,
    leases: LeaseTable,
    inboxes: HashMap<AgentId, VecDeque<Envelope>>,
    inbox_bytes: HashMap<AgentId, usize>,
    live_subscribers: HashMap<AgentId, usize>,
    /// Standbys at the end of a turn, in memory only (`standby`).
    standbys: standby::Standbys,
    /// Answers to keyed sends, in memory only: a restarted daemon takes a
    /// repeated key as new.
    keyed_sends: agentdocker_core::idempotency::IdempotencyLedger<Response>,
    supervised: HashMap<AgentId, Control>,
    /// Managed agents whose `launch()` task is currently running (between
    /// committing `Created` and transitioning to `Running` or exiting/failing),
    /// paired with when the launch began. In memory only.
    pub(super) launching: HashMap<AgentId, Instant>,
    /// The owners still to be let go, by the agent id their files are
    /// named by ([`Unacknowledged`]): written with the exit of the run
    /// they held, removed once they were acknowledged or are gone and
    /// nothing of that run is left at the address. As the store holds
    /// them, so that a daemon that reopens finds the ones the last left.
    unacknowledged: HashMap<AgentId, Unacknowledged>,
    /// Each scheduled restart's phase, in memory only: what a reader's
    /// restart view takes beside the record (`agentdocker_core::restart`).
    pending_restarts: HashMap<AgentId, agentdocker_core::restart::Phase>,
    /// Which ending each scheduled restart is for: the record's
    /// `finished_at` when it was scheduled. An agent id names every run
    /// there has been under it; a restart waits for one ending of one.
    restart_endings: HashMap<AgentId, Option<DateTime<Utc>>>,
    container_busy: HashSet<AgentId>,
    transports: HashMap<AgentId, transport::Transport>,
    projects: HashMap<PathBuf, Option<String>>,
    next_seq: u64,
    bus: broadcast::Sender<Posted>,
    events: broadcast::Sender<Event>,
    /// Next journal seq per project, loaded from the store on first use.
    journal_seq: HashMap<ProjectId, u64>,
    /// Newest entries per active project, so digests never touch SQLite.
    journal_rings: HashMap<ProjectId, JournalRing>,
    /// The last `agentd.toml` problem reported, so a broken file is logged
    /// once when it breaks and once when it is fixed, not every minute.
    config_notice: Option<String>,
    /// What the telemetry receiver is doing: off, listening on an address,
    /// or why it is not; the usage report says it.
    otlp_status: otlp::Status,
    /// The agent-retention notice, kept apart from `config_notice`: the
    /// journal-retention tick clears that one, and would otherwise re-warn
    /// here every minute for a problem that has not changed.
    agent_config_notice: Option<String>,
    /// The read-set capacity notice, kept apart for the same reason.
    read_set_notice: Option<String>,
    /// The topic-retention notice, said once while `[messages]` gives a
    /// topic value that cannot be read; the defaults hold meanwhile.
    topic_config_notice: Option<String>,
    /// The last HEAD a commit entry was written for, per checkout, so a
    /// move seen through several agents is journaled once.
    last_head: HashMap<PathBuf, String>,
    /// The branch each checkout was last seen on, beside `last_head`, so
    /// a move can be told from a branch switch for a checkout that has
    /// no agent record to remember it.
    last_branch: HashMap<PathBuf, Option<String>>,
    /// Who asked the daemon for each linked worktree it created, so a
    /// commit there is theirs without a lease to say so. In memory only:
    /// a daemon that restarts falls back to the leases.
    worktree_creators: HashMap<PathBuf, AgentId>,
    /// Every checkout of each project, by project id: the main one and
    /// its linked worktrees. Refreshed off the lock on the same tick as
    /// the VCS sweep, because enumerating them runs git.
    project_checkouts: HashMap<ProjectId, Vec<PathBuf>>,
    /// Claude Code's configuration directory by the daemon's own
    /// environment (`$CLAUDE_CONFIG_DIR`, else `~/.claude`), as read when
    /// the daemon started: where a session's team files are read from
    /// only when nothing says which directory the session itself uses.
    /// `None` where neither could be told.
    claude_config_dir: Option<PathBuf>,
    /// Each live Claude Code process's command line and configuration
    /// directory as last read, by pid and birth, so they are read from the
    /// process table and its environment once rather than on every tick.
    team_processes: teams::ProcessCache,
    /// The roster each live Claude Code record was placed by, as last read
    /// from that session's own configuration directory: who a lease's
    /// actor is, and how a refusal names it. Kept per record, so two
    /// directories with a team of one name never stand for each other. In
    /// memory only: read again on the next tick.
    team_rosters: HashMap<AgentId, agentdocker_core::Team>,
    /// Where each checkout stood when git was last asked, by path, with
    /// its project: read off the lock on the checkout tick, by a brief
    /// or by a board page that needs fresh evidence. In memory only: a
    /// restarted daemon reads them again.
    checkout_reads: HashMap<PathBuf, (ProjectId, agentdocker_core::brief::CheckoutRead)>,
    /// The projects whose checkouts are being read right now, so a tick
    /// and a reader can share a scan. Dropping the sender wakes readers.
    checkout_scans: HashMap<ProjectId, watch::Sender<()>>,
    /// Checkouts the daemon is committing in right now. The watcher polls
    /// on its own schedule and will see HEAD move part-way through, so
    /// without this it writes its own guessed-at entry for a commit the
    /// daemon is about to record properly.
    committing: std::collections::BTreeSet<PathBuf>,
    /// Linked worktrees being removed right now, each with the branch
    /// checked out in it. The step that found one idle put it here, and
    /// until its removal has ended, whichever way, nobody new comes to
    /// work in it and nothing in it, nor its branch, is claimed: git takes
    /// several commands to remove a worktree, and an agent let in between
    /// them would lose the checkout it was just told it had.
    removing: BTreeMap<PathBuf, Option<String>>,
    /// Canonical `common_git` directories currently being cleaned by `RepoClean`.
    /// Checked in the same single-mutex hold as `creating_worktrees` so
    /// concurrent worktree creations are refused while a clean runs.
    cleaning_repos: HashSet<PathBuf>,
    /// Count of in-flight worktree creations (`worktree_create`, `isolate`,
    /// `witness_worktree`) per canonical `common_git`. `RepoClean` waits with a
    /// bounded timeout for this count to reach 0 before touching repository files.
    creating_worktrees: HashMap<PathBuf, usize>,
    /// A shared installation pin per binding that has a launch descriptor,
    /// held for the binding's life so the release its controller runs
    /// from is not pruned while the controller is dead and waiting to be
    /// started again.
    controller_pins: HashMap<AgentId, agentdocker_host::lock::Lock>,
    /// Once per daemon and session. A path means that exact launch is
    /// still missing. None keeps the warning suppressed after recovery.
    controller_pin_warnings: HashMap<AgentId, Option<PathBuf>>,
    /// Questions whose synchronous `ask` is waiting on its connection now.
    /// An answer to one of these is held for that ask rather than shown to
    /// the asker's queue; the ask hands it over or, ending without it,
    /// releases it. In memory only: a daemon that restarts has no asks
    /// waiting, and everything held goes to the queue.
    question_waiters: HashSet<MessageId>,
    /// Answers held for a waiting ask, by answer id, with their question.
    held_answers: HashMap<MessageId, MessageId>,
    /// Stale notices waiting for the next tick, per reader: each path that
    /// changed after its observation, with the change that did it last. A
    /// branch switch touches hundreds of paths in a moment; the reader
    /// gets one message naming them, not one per change.
    pending_stale: HashMap<AgentId, BTreeMap<PathBuf, Change>>,
    /// The stale notice each reader was last sent, while it is still
    /// queued: nothing more is sent until that one has been consumed
    /// (acknowledged, so it left the queue); the paths that change in the
    /// meantime wait and the next notice names them all.
    stale_outstanding: HashMap<AgentId, MessageId>,
    /// Paths that widened a contested channel since the last tick, told
    /// to the channel as one message: the distinct paths, bounded, and
    /// how many widenings there were.
    pending_contested: HashMap<ChannelId, (std::collections::BTreeSet<PathBuf>, usize)>,
    /// Readers' journal cursors, loaded from the store on first use and
    /// written through when they move.
    journal_cursors: HashMap<(String, ProjectId), u64>,
    /// The rooms agents share, open and closed-but-unpruned, loaded whole
    /// at startup: message routing needs them under the state lock.
    channels: HashMap<ChannelId, Channel>,
    /// Which checkouts have changed each path, so the second one is a
    /// collision the daemon can act on without scanning the ledger.
    contested: HashMap<(ProjectId, PathBuf), HashSet<PathBuf>>,
    /// File changes waiting to be counted toward a contested room, by the
    /// checkout they were seen in: each differed from its checkout's HEAD
    /// when it was recorded, and counts only if it still does once git
    /// has finished with the checkout (`journal::settle_contest`). At most
    /// [`journal::CONTEST_WAITING`] per checkout.
    contest_waiting: HashMap<PathBuf, Vec<Change>>,
    /// Questions somebody is blocked on, by message id: an answer names
    /// one and only the question knows who is waiting for it.
    questions: HashMap<MessageId, agentdocker_core::Question>,
    /// Open questions whose stale default answer was refused (a full
    /// inbox, say) and is tried again on every sweep. Kept so the refusal
    /// is said once at warn, then at debug while it lasts, and once at
    /// info when it goes through or the question closes. In memory only:
    /// a daemon that restarts says it once more.
    blocked_defaults: HashSet<MessageId>,
    /// Remote senders' messages held for the person, by the id of the
    /// question that carries each; kept as `held_message` documents in
    /// the same transaction as their questions.
    held_messages: HashMap<MessageId, agentdocker_core::HeldMessage>,
    secret_reviews: HashMap<String, secret_reviews::Entry>,
    /// The projects told to hold, and why; kept as documents.
    pauses: HashMap<ProjectId, agentdocker_core::Pause>,
    /// Requests to let go of a resource that wait for the holder's answer,
    /// by the request message's id; kept as documents.
    release_requests: HashMap<MessageId, agentdocker_core::ReleaseRequest>,
    /// Claims waiting for a resource, in arrival order. Connection-scoped
    /// and never persisted: a restart drops every waiting client, which
    /// reconnects and takes a new place.
    waiting: agentdocker_core::WaitQueue,
    /// The three-part answer last announced for each agent
    /// (`agent_status_changed`), so a recomputation that leaves it as it
    /// was says nothing. Memory only: derived from the records, seeded
    /// from them at startup without an announcement.
    statuses: HashMap<AgentId, agentdocker_core::IdentityStatus>,
    /// A status refresh is announcing: its own announcements' commits do
    /// not start another.
    refreshing_statuses: bool,
    /// Where desktop notifications are handed off to be posted. `None`
    /// until the daemon starts its notifier, and in tests.
    notifier: Option<mpsc::Sender<humans::Notice>>,
    /// The machine owner's policy, and one per project that has a file.
    /// Empty means everything is allowed, which is what no file means.
    host_policy: policies::Loaded,
    project_policies: HashMap<PathBuf, policies::Loaded>,
    /// The screen judge's generation and how it stands, as this lock sees
    /// them. A judgment is recorded only under the generation in force
    /// here while the judge is on, and a stop clears every standing
    /// judgment in the same hold that records it, so nothing judged under
    /// an earlier setup is written after a stop has cleared; a change of
    /// how it stands is announced in that hold too (see `judge.rs`).
    judge_generation: u64,
    judge_status: agentdocker_core::judgment::JudgeState,
    judge_reason: Option<String>,
}

struct JournalRing {
    entries: VecDeque<JournalEntry>,
    touched: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    let started = state_timing_start();
    let guard = crate::sync::lock(mutex);
    state_timing_finish("lock_wait", started);
    guard
}

/// Opt-in diagnostics contain durations and static operation names only.
/// The first 256 slow samples bound logging even during a prolonged stall.
fn state_timing_start() -> Option<Instant> {
    tracing::enabled!(target: "agentd_state_timing", tracing::Level::DEBUG).then(Instant::now)
}

fn state_timing_finish(operation: &str, started: Option<Instant>) {
    use std::sync::atomic::AtomicUsize;
    static SAMPLES: AtomicUsize = AtomicUsize::new(0);
    let Some(elapsed) = started.map(|start| start.elapsed()) else {
        return;
    };
    if elapsed >= std::time::Duration::from_millis(250) && claim_state_timing_sample(&SAMPLES) {
        tracing::debug!(target: "agentd_state_timing", operation,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0, "slow daemon state operation");
    }
}

fn claim_state_timing_sample(samples: &std::sync::atomic::AtomicUsize) -> bool {
    use std::sync::atomic::Ordering;
    let mut count = samples.load(Ordering::Relaxed);
    while count < 256 {
        match samples.compare_exchange_weak(count, count + 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(observed) => count = observed,
        }
    }
    false
}

/// Whether a name can be the last component of `agent/<name>` as a git
/// branch and of a worktree path: a conservative subset of what git
/// accepts, so the answer never depends on git's own parsing.
fn isolate_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with(['-', '.'])
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.contains("..")
}

/// Whether the watcher would cover this agent's checkout at all.
fn watchable(record: &AgentRecord) -> bool {
    record
        .project
        .as_ref()
        .is_some_and(|p| matches!(p.source, ProjectSource::Git | ProjectSource::Agentfile))
}

/// A claim refused because the project is paused: the person's reason,
/// and enough to say who paused and when.
fn pause_refusal(pause: &agentdocker_core::Pause) -> Response {
    Response::Error {
        code: ErrorCode::Paused,
        message: format!(
            "the project is paused: {}; finish the step in hand and take nothing new until it is resumed",
            pause.reason
        ),
        details: Some(serde_json::json!({
            "project": pause.project,
            "reason": pause.reason,
            "by": pause.by,
            "at": pause.at,
        })),
    }
}

fn registry_error(err: RegistryError) -> Response {
    let code = match err {
        RegistryError::IdentityReserved(_) => ErrorCode::Conflict,
        RegistryError::NameTaken(_) => ErrorCode::NameTaken,
        RegistryError::NotFound(_) | RegistryError::RoleNotFound(_) => ErrorCode::NotFound,
        RegistryError::Ambiguous(_)
        | RegistryError::ProjectAmbiguous(_)
        | RegistryError::RoleAmbiguous(_)
        | RegistryError::RoleShadowed(_) => ErrorCode::Ambiguous,
        RegistryError::ProjectNotFound(_) => ErrorCode::NotFound,
    };
    Response::error(code, err.to_string())
}

fn lease_error(err: LeaseError) -> Response {
    let code = match err {
        LeaseError::Conflict { .. } => ErrorCode::Conflict,
        LeaseError::NotFound(_) => ErrorCode::NotFound,
        LeaseError::NotHolder { .. } => ErrorCode::Forbidden,
    };
    Response::error(code, err.to_string())
}

fn ttl(secs: u64) -> Duration {
    let secs = i64::try_from(secs.min(MAX_LEASE_TTL_SECS)).unwrap_or(i64::MAX);
    Duration::seconds(secs)
}

fn default_name(id: &AgentId) -> String {
    format!("agent-{}", &id.as_str()[..6])
}

/// Whether `pid` is still the process born at `born`: strictly, so a
/// process that is gone or whose birth cannot be read is not it.
#[cfg(unix)]
fn born_as(pid: u32, born: DateTime<Utc>) -> bool {
    procinfo::start_time(pid) == Some(born)
}

/// Where a stopped terminal program ran: its terminal, held open since
/// before the signal, and the shell that started it, by pid and birth.
#[cfg(unix)]
struct RanIn {
    terminal: agentdocker_host::terminal::Pinned,
    tty: String,
    shell: u32,
    shell_born: DateTime<Utc>,
}

/// Once the stopped terminal program `pid` has gone, give its terminal back
/// clean: the modes it set (mouse reporting above all) are turned off. Only
/// when the same shell (pid and birth) has its own job back in the
/// terminal's foreground: a job it started next keeps its modes, and a
/// terminal closed meanwhile has its device revoked, so nothing reaches
/// another window. Off the caller's thread; a program that outlives the
/// wait, or a shell that never takes the terminal back, is left alone.
#[cfg(unix)]
fn restore_terminal_after(pid: u32, started: DateTime<Utc>, mut ran: RanIn) {
    let _ = std::thread::Builder::new()
        .name("restore-terminal".into())
        .spawn(move || {
            let wait_until = |seconds: u64, done: &mut dyn FnMut() -> bool| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
                loop {
                    if done() {
                        return true;
                    }
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            };
            if !wait_until(10, &mut || {
                !(procinfo::alive(pid) && same_process(pid, Some(started)))
            }) {
                return;
            }
            let shell_is_back = wait_until(2, &mut || {
                born_as(ran.shell, ran.shell_born)
                    && agentdocker_host::terminal::foreground_of(ran.shell)
                        .is_some_and(|place| place.holds(&ran.tty))
            });
            if shell_is_back
                && born_as(ran.shell, ran.shell_born)
                && let Err(error) = ran.terminal.restore_modes()
            {
                debug!(%error, tty = ran.tty, "could not restore the stopped program's terminal");
            }
        });
}

/// The give-up an ending commits with it, when the record it commits has
/// used up its restart policy (a managed agent, not a container, ended,
/// its `on-failure` count spent): decided from that record, never from a
/// query or a later look.
pub(crate) fn restarts_exhausted(record: &AgentRecord) -> Option<EventKind> {
    matches!(
        agentdocker_core::restart::due(record),
        Some(agentdocker_core::restart::Due::GivenUp { .. })
    )
    .then(|| EventKind::AgentRestartsExhausted {
        agent: record.id.clone(),
        attempts: record.restarts,
        policy: record.spec.restart,
    })
}

/// A pid a signal could address: positive, and within the range the OS
/// uses (zero and out-of-range values would address process groups). Unix
/// keeps the typed pid; Windows only needs the check. Whether such a
/// process exists is `procinfo::alive`'s question.
#[cfg(unix)]
fn signal_pid(pid: u32) -> Option<Pid> {
    let raw = i32::try_from(pid).ok()?;
    (raw > 0).then(|| Pid::from_raw(raw))
}

#[cfg(windows)]
fn signal_pid(pid: u32) -> Option<u32> {
    i32::try_from(pid).ok().filter(|raw| *raw > 0).map(|_| pid)
}

/// Whether two records stand for the same agent.
///
/// One process is one agent, and this is what "one process" means. Each
/// clause is load-bearing.
///
/// The start time goes with the pid because pids are reused: an old
/// record and a new process that happens to land on its number are not
/// the same process, and folding them would hand a stranger somebody
/// else's identity. It must also be *known* — two unreadable start
/// times are not evidence of anything.
///
/// The runtime and the project go with them because sharing a process
/// is not the same as being the same agent: a host that runs several
/// kinds of session in one process would otherwise have them all
/// collapse into whichever registered first. Project rather than
/// workdir, because the two halves disagree about the workdir the
/// moment a session changes directory — the hooks adapter reports where
/// the session is now, the MCP server where it was launched — while
/// both still resolve to the same project.
///
/// And the session, where both sides name one. A provider host can
/// multiplex several sessions into one process, and those are several
/// agents however much the rest agrees. Only one half registers a
/// session id, so an absent one cannot be a mismatch: absent means "the
/// other half of a session I am already part of", while two *different*
/// ids mean two sessions that happen to share a process.
fn same_agent(a: &AgentRecord, b: &AgentRecord) -> bool {
    agentdocker_core::identity::same_registration(a, b)
}

/// What a stopped daemon leaves behind in its session directory, taken
/// away: the lock file of every owner nobody holds any more (an owner's
/// lock outlives its socket on purpose, so a late opener never locks a
/// dead inode), with that owner's socket if it was killed before it
/// could unlink it — never an exit report, which waits for a daemon to
/// record it, and never a lock somebody still holds. Then the directory
/// itself when nothing is left, and the short `/tmp` directory a long
/// home falls back to when it is empty too: a machine that runs test
/// daemons by the hundred, or one person's daemon for a year, keeps
/// nothing in `/tmp` for a daemon that is gone. Returns true while an owner
/// still holds its lock, so shutdown can wait for acknowledged owners to retire.
pub(crate) fn sweep_sessions(home: &std::path::Path) -> bool {
    let dir = agentdocker_core::session::sessions_dir(home);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    let mut held_owners = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "lock") {
            continue;
        }
        // Held by a living owner: theirs, left alone. Ours stays held
        // until both files are gone: an owner for the same id that opens
        // the lock file meanwhile finds it taken, not an inode about to be
        // unlinked from under a lock it just won.
        // Whatever its mode: an owner makes its lock at the daemon's
        // umask, and one made group-writable is still its lock.
        let _held = match agentdocker_host::lock::try_exclusive_present(&path) {
            Ok(Some(held)) => held,
            Ok(None) => {
                held_owners = true;
                continue;
            }
            Err(_) => continue,
        };
        let exit = path.with_extension("exit");
        if exit.exists() {
            // An unacknowledged exit report is a daemon's to read.
            continue;
        }
        let _ = std::fs::remove_file(path.with_extension("sock"));
        let _ = std::fs::remove_file(&path);
    }
    // Non-recursive on purpose: anything still inside keeps the directory.
    let _ = std::fs::remove_dir(&dir);
    let short = agentdocker_core::paths::short_socket_dir(home);
    if short != home && dir.starts_with(&short) {
        let _ = std::fs::remove_dir(&short);
    }
    held_owners
}

/// The agent a file under `logs/` belongs to: `<id>.log`, `<id>.log.1`
/// and `<id>.controller.log` (a relaunched input receiver's output) all
/// name `<id>`. Anything else is nobody's.
fn log_owner(name: &str) -> Option<&str> {
    let stem = name
        .strip_suffix(".log.1")
        .or_else(|| name.strip_suffix(".log"))?;
    Some(stem.strip_suffix(".controller").unwrap_or(stem))
}

/// Where a relaunched input receiver's output goes (see `binding.rs`).
fn controller_log(home: &Path, id: &AgentId) -> PathBuf {
    home.join("logs").join(format!("{id}.controller.log"))
}

/// Copy a log past `DAEMON_LOG_CAP` to `<name>.1` and truncate it in
/// place, for a file whose writers hold it in append mode.
fn trim_in_place(path: &Path, what: &str) {
    let Ok(mut file) = agentdocker_host::dirs::private_file(path, false, false) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if meta.len() <= DAEMON_LOG_CAP {
        return;
    }
    let rotated = paths::rotated_log(path);
    let copied =
        agentdocker_host::dirs::private_file(&rotated, true, false).and_then(|mut earlier| {
            earlier.set_len(0)?;
            std::io::copy(&mut file, &mut earlier).map(|_| ())
        });
    match copied.and_then(|()| file.set_len(0)) {
        Ok(()) => info!(bytes = meta.len(), path = %path.display(), "trimmed {what}"),
        Err(error) => warn!(%error, path = %path.display(), "could not trim {what}"),
    }
}

/// The physical form of a path, resolved off the runtime: as much of it
/// canonical as exists, the missing tail kept. A path the host cannot
/// resolve is an error, never a guess.
async fn physical(path: PathBuf) -> anyhow::Result<PathBuf> {
    tokio::task::spawn_blocking(move || project::try_canonical(&path))
        .await?
        .map_err(Into::into)
}

/// Whether `pid` is currently alive and strictly matches the known `recorded`
/// process birth time. Unlike [`same_process`], a missing or unreadable birth
/// time returns `false` so a live-session duplicate check never refuses on
/// unverified process identity.
pub(super) fn verified_live_process(pid: u32, recorded: Option<DateTime<Utc>>) -> bool {
    procinfo::alive(pid)
        && match (recorded, procinfo::start_time(pid)) {
            (Some(recorded), Some(current)) => current == recorded,
            _ => false,
        }
}

/// Does the pid still belong to the process that registered it? Compared by
/// exact start time. Liveness is lenient when either side
/// is unknown: a pid that exists but can't be inspected is assumed alive.
fn same_process(pid: u32, recorded: Option<DateTime<Utc>>) -> bool {
    match (recorded, procinfo::start_time(pid)) {
        (Some(recorded), Some(current)) => current == recorded,
        _ => true,
    }
}

/// Wait until a lease overlapping `resource` is released or expires, or the
/// deadline passes. `true` means a retry is worthwhile.
/// A cycle as a sentence: `a → task:x (b) → task:y (a)`.
fn describe(cycle: &[agentdocker_core::Blocked]) -> String {
    cycle
        .iter()
        .map(|step| {
            format!(
                "{} waits for {} held by {}",
                step.agent.short(),
                step.resource,
                step.held_by.short()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Sleep until something happens that could change this waiter's answer:
/// an overlapping lease clearing, or a waiter ahead of it leaving the
/// queue. The second matters as much as the first — the head of a queue
/// giving up makes the next one next, and nothing else would say so.
async fn wait_for_release(
    events: &mut broadcast::Receiver<Event>,
    resource: &ResourceKey,
    deadline: tokio::time::Instant,
) -> bool {
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(event)) => match &event.kind {
                EventKind::LeaseReleased { lease } | EventKind::LeaseExpired { lease }
                    if lease.resource.overlaps(resource) =>
                {
                    return true;
                }
                EventKind::LeaseWaitEnded {
                    resource: freed, ..
                } if freed.overlaps(resource) => return true,
                _ => {}
            },
            // Events were dropped; a retry costs nothing.
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => return true,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return false,
        }
    }
}

/// Resolve a logical file name only within its recorded holder checkout.
fn physical_file(key: &ResourceKey, project: Option<&ProjectRef>) -> Option<PathBuf> {
    let project = project?;
    let (id, relative) = key.value().split_once('/').unwrap_or((key.value(), ""));
    if id != project.id().as_str() {
        return None;
    }
    let relative = Path::new(relative);
    if relative.components().any(|c| {
        !matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        return None;
    }
    Some(project.dir().join(relative))
}

/// A directory the watcher keeps an eye on: the main root or a linked
/// worktree of a project some live agent works in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    pub dir: PathBuf,
    pub project: ProjectId,
    /// `Some(dir)` when this checkout is a linked worktree.
    pub worktree: Option<PathBuf>,
}

/// How many checkouts of one project the watcher will take on beyond
/// the ones agents are registered in.
///
/// Generous — a repository with more live worktrees than this is
/// unusual — and finite, because each one costs a recursive filesystem
/// watch and the operating system will not hand out unlimited numbers
/// of those.
const MAX_EXTRA_CHECKOUTS: usize = 32;

/// One file change the watcher saw, before attribution.
#[derive(Clone, Debug)]
pub struct Observed {
    pub checkout: Checkout,
    /// Relative to the checkout.
    pub path: PathBuf,
    pub kind: ChangeKind,
}

/// A send as the request spells it: who sends and to whom, the kind and
/// payload, the message it answers, the links beside it, and the sender's
/// key for this one send.
struct SendArgs {
    from: String,
    to: String,
    kind: String,
    payload: Value,
    reply_to: Option<MessageId>,
    links: Vec<agentdocker_core::Link>,
    idempotency_key: Option<String>,
}

// Project process evidence onto a reply, never onto the stored ending.
// The actual launch rechecks the process group under its own reservation.
fn refresh_lost_owner(record: &mut AgentRecord) {
    if let Some(agentdocker_core::RunEnd::OwnerLost { .. }) = record.ending {
        record.ending = Some(agentdocker_core::RunEnd::OwnerLost {
            process_live: record.process_group.is_some_and(supervisor::group_exists)
                || record
                    .pid
                    .is_some_and(|pid| verified_live_process(pid, record.process_started_at)),
        });
    }
}

impl Daemon {
    pub fn emit(&self, kind: EventKind) {
        lock(&self.state).emit(kind);
    }
    pub fn resolve(&self, reference: &str) -> Result<AgentId, Box<Response>> {
        lock(&self.state).resolve(reference)
    }
    pub fn is_live(&self, id: &AgentId) -> bool {
        lock(&self.state).is_live(id)
    }
    pub fn mark_exited(&self, id: &AgentId, status: AgentStatus) -> Option<AgentRecord> {
        lock(&self.state).mark_exited(id, status)
    }

    /// A supervision of its own for one run of `agent`: a new installation,
    /// which nothing holds until [`State::install`] puts its control and
    /// terminal in place.
    pub(crate) fn supervision(
        &self,
        agent: &AgentId,
        owner: &agentdocker_core::session::SessionOwner,
        pid: Option<u32>,
        started_at: Option<DateTime<Utc>>,
    ) -> Supervision {
        let install = self
            .installs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Supervision {
            agent: agent.clone(),
            install: Install(install),
            run: RunKey {
                owner: owner.clone(),
                pid,
                started_at,
            },
        }
    }

    /// Count a supervision as at work until what this returns is dropped.
    pub(crate) fn supervising(self: &Arc<Self>) -> Supervising {
        self.supervisions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Supervising(self.clone())
    }

    /// The supervision of what was just spawned or reattached.
    pub(crate) fn supervision_of(
        &self,
        agent: &AgentId,
        spawned: &supervisor::Spawned,
    ) -> Supervision {
        self.supervision(
            agent,
            &spawned.owner,
            Some(spawned.pid),
            Some(spawned.process_started_at),
        )
    }

    /// Record that a supervision's run ended, if the run is still its own
    /// to end, and say what became of that. A store that was already
    /// unavailable, or fails on this write, still retires the supervision
    /// in memory but answers [`Ended::NotWritten`], so the caller keeps
    /// whatever external evidence of the exit it holds. A supervision that
    /// was overtaken changes nothing.
    pub(crate) fn end_supervised(
        &self,
        supervision: &Supervision,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
    ) -> Ended {
        lock(&self.state).end_supervised(supervision, status, ending)
    }

    /// The owner of this supervision's run, where the run's exit is on the
    /// record and the owner has not been let go yet.
    pub(crate) fn unacknowledged_by(&self, supervision: &Supervision) -> Option<Unacknowledged> {
        lock(&self.state)
            .unacknowledged
            .get(&supervision.agent)
            .filter(|owed| owed.owner == supervision.run.owner)
            .cloned()
    }

    /// [`State::let_go`].
    pub(crate) fn let_go(&self, owed: &Unacknowledged) -> bool {
        lock(&self.state).let_go(owed)
    }

    /// Put a supervision's control and terminal in place of whatever the
    /// agent had ([`State::install`]).
    pub(crate) fn install(
        &self,
        supervision: &Supervision,
        sender: watch::Sender<Option<bool>>,
        session: Option<supervisor::Session>,
        written: bool,
    ) {
        lock(&self.state).install(supervision, sender, session, written);
    }

    /// Lift the transient provider blocks whose retry is due.
    pub fn retry_providers(&self) {
        lock(&self.state).retry_providers(Utc::now());
    }

    pub fn check_liveness(&self) {
        let candidates: Vec<_> = {
            let state = lock(&self.state);
            state
                .registry
                .live()
                .filter(|a| Self::liveness_candidate(&state, a))
                .cloned()
                .collect()
        };
        for candidate in candidates {
            self.check_candidate_liveness(candidate);
        }
    }

    /// Reap any exited live record that shares `record`'s name or session
    /// before committing a registration or launch: the periodic sweep runs once
    /// a second, so a session that restarts right after an abrupt exit would
    /// otherwise be refused for its predecessor's name or miss folding into it.
    pub(super) fn check_registration_liveness(&self, record: &AgentRecord) {
        let name = (!record.spec.name.is_empty()).then_some(record.spec.name.as_str());
        let session = record
            .spec
            .labels
            .get("session_id")
            .map(String::as_str)
            .filter(|id| !id.is_empty());
        if name.is_none() && session.is_none() {
            return;
        }
        let process = record
            .pid
            .zip(record.process_started_at)
            .map(|(pid, born)| (Some(pid), Some(born)));
        let candidates: Vec<_> = {
            let state = lock(&self.state);
            state
                .registry
                .live()
                .filter(|a| Self::liveness_candidate(&state, a))
                .filter(|a| {
                    process
                        .is_none_or(|(pid, born)| !(a.pid == pid && a.process_started_at == born))
                })
                .filter(|a| {
                    name.is_some_and(|n| a.spec.name == n)
                        || session.is_some_and(|s| {
                            a.spec.labels.get("session_id").map(String::as_str) == Some(s)
                        })
                })
                .cloned()
                .collect()
        };
        for candidate in candidates {
            self.check_candidate_liveness(candidate);
        }
    }

    fn liveness_candidate(state: &State, a: &AgentRecord) -> bool {
        a.container.is_none()
            && !state.supervised.contains_key(&a.id)
            && !(a.managed && a.status == AgentStatus::Created)
    }

    fn check_candidate_liveness(&self, candidate: AgentRecord) {
        let alive = match candidate.pid {
            Some(pid) => procinfo::alive(pid) && same_process(pid, candidate.process_started_at),
            None => !candidate.managed,
        };
        if alive {
            return;
        }
        let group_alive = candidate
            .process_group
            .is_some_and(supervisor::group_exists);
        // Looked for before the lock, as the process was: an owner
        // that is gone too leaves nobody to let go.
        let owner_gone = candidate
            .owner
            .as_ref()
            .is_none_or(|owner| !supervisor::owner_alive(owner));
        let mut state = lock(&self.state);
        if !state.supervised.contains_key(&candidate.id)
            && state.registry.get(&candidate.id).is_some_and(|a| {
                a.status.is_live()
                    && a.pid == candidate.pid
                    && a.process_started_at == candidate.process_started_at
            })
        {
            if group_alive {
                if candidate.status != AgentStatus::Stopping {
                    // Disk first, memory on commit: a fenced or failed
                    // write leaves the record live, so the next look
                    // (this daemon's after an abort, or the successor's)
                    // finds it again.
                    let mut agent = candidate.clone();
                    // Published as `agent_stopping`, so marked as a
                    // stop on its run the way a requested one is: what
                    // the events say and what the record says agree.
                    agent.mark_stopping();
                    if state.persist("agent", |store| store.upsert_agent(&agent))
                        == Persisted::Committed
                    {
                        state
                            .registry
                            .set_status(&candidate.id, AgentStatus::Stopping, Utc::now());
                        if let Some(stored) = state.registry.get_mut(&candidate.id) {
                            stored.mark_stopping();
                        }
                        state.emit(EventKind::AgentStopping {
                            agent: candidate.id,
                            force: false,
                        });
                    }
                }
            } else {
                // Its process and group are gone, and nothing saw them
                // end: found gone, cause unknown.
                state.found_gone(&candidate.id, owner_gone);
            }
        }
    }

    /// Legacy shutdown behaviour and clean-shutdown snapshot fixtures.
    #[cfg(any(test, not(unix)))]
    pub async fn stop_all(self: &Arc<Self>) {
        self.stop_all_within(std::time::Duration::from_secs(8))
            .await;
    }

    /// [`Daemon::stop_all`], waiting at most `budget` for supervised runs
    /// to end and for what follows their ends to be tidied.
    #[cfg(any(test, not(unix)))]
    pub(crate) async fn stop_all_within(self: &Arc<Self>, budget: std::time::Duration) {
        self.stop_supervised_within(budget, Stopper::Shutdown).await;
    }

    async fn stop_supervised_within(self: &Arc<Self>, budget: std::time::Duration, by: Stopper) {
        // An explicit --stop-agents is final. It must not manufacture a
        // restore point and bring the sessions straight back on next start.
        #[cfg(any(test, not(unix)))]
        if matches!(by, Stopper::Shutdown) {
            self.save_restore_points();
        }
        let managed: Vec<_> = lock(&self.state)
            .registry
            .live()
            .filter(|a| a.managed)
            .map(|a| a.id.clone())
            .collect();
        for id in managed {
            if by == Stopper::Asked && (!self.clear_restore(&id) || !self.clear_restart(&id)) {
                warn!(agent = %id, "could not clear restart intent. Leaving the session running");
                continue;
            }
            if self.container_record(&id).is_some() {
                if let Err(error) = self.request_container_stop(&id, false) {
                    warn!(agent = %id, %error, "container shutdown intent could not be persisted");
                }
                continue;
            }
            // Explicit stops remain owed if a session outlives this process.
            if let response @ Response::Error { .. } = self.stop_for(id.as_str(), false, by) {
                warn!(agent = %id, ?response, "managed agent did not stop during shutdown");
            }
        }
        self.reconcile_containers();
        // Keep supervision alive during shutdown so owned children are reaped
        // and their groups stop before durable protection is released.
        let deadline = tokio::time::Instant::now() + budget;
        while {
            let state = lock(&self.state);
            !state.supervised.is_empty() || state.registry.live().any(|a| a.container.is_some())
        } {
            if tokio::time::Instant::now() >= deadline {
                warn!("managed groups did not finish shutdown; durable protection retained");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        // Neither an ordinary daemon exit nor a handover runs this sweep.
        // Recording an exit removes its supervision entry before the owner
        // receives the acknowledgement and releases its lock, and before
        // the supervision, once the owner has gone, removes the exit
        // report it acknowledged. Wait within the same shutdown budget for
        // both: supervisions still tidying first (a sweep that ran ahead of
        // one would find its report there, take it for unacknowledged and
        // leave it with its lock and the directory), then owners still
        // holding their locks. Held locks and unacknowledged exit reports
        // remain protected.
        loop {
            let tidying = self.supervisions.load(std::sync::atomic::Ordering::SeqCst) > 0;
            if !tidying && !sweep_sessions(&self.home) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!("session owners did not finish retirement; held files retained");
                // The sweep runs once whatever is still at work: what it
                // must leave (a held lock, a report) it leaves by itself,
                // and every other ended session's files go.
                if tidying {
                    sweep_sessions(&self.home);
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Stop an agent because a person or an agent asked: the stop is
    /// owed to its run until it is delivered, by this daemon or the next.
    fn stop(&self, reference: &str, force: bool) -> Response {
        self.stop_for(reference, force, Stopper::Asked)
    }

    fn stop_for(&self, reference: &str, force: bool, by: Stopper) -> Response {
        let record = {
            let mut state = lock(&self.state);
            if let Some(error) = state.storage_failure().or_else(|| state.transferring()) {
                return error;
            }
            let id = match state.registry.resolve(reference) {
                Ok(id) => id,
                Err(e) => return registry_error(e),
            };
            let record = state.registry.get(&id).unwrap().clone();
            if !record.status.is_live() {
                return Response::error(ErrorCode::Invalid, "agent has already finished");
            }
            if let Some(control) = state.control(&id) {
                // Save the intent and event before the supervisor can signal the child.
                let agent = match state.commit_stop(record, force, by) {
                    Ok(agent) => agent,
                    Err(error) => return *error,
                };
                // What is sent is what the record now holds: the strongest
                // request made of this run, whichever receiver heard the
                // earlier ones.
                let force = stop_force(&agent, force);
                control.send_modify(|pending| *pending = Some(force || pending.unwrap_or(false)));
                return Response::Agent { agent };
            }
            if record.pid.is_none() {
                if record.managed {
                    return Response::error(ErrorCode::Invalid, "agent is still starting");
                }
                // Nothing of its own to end: taken off the register.
                return match state.mark_ended(
                    &id,
                    AgentStatus::Exited { code: None },
                    Some(agentdocker_core::RunEnd::Deregistered),
                ) {
                    Some(agent) => Response::Agent { agent },
                    None => Response::error(ErrorCode::NotFound, "agent vanished"),
                };
            }
            record
        };
        let pid = record.pid.unwrap();
        let Some(target) = signal_pid(pid) else {
            return Response::error(ErrorCode::Invalid, "invalid signal target");
        };
        // Host inspection and signaling never hold the global coordination guard.
        let alive = procinfo::alive(pid);
        let current_started_at = procinfo::start_time(pid);
        let group_alive = record.process_group.is_some_and(supervisor::group_exists);
        if !alive && group_alive {
            return Response::error(
                ErrorCode::Forbidden,
                "managed descendants remain but the leader identity is unavailable; leases retained until group exit",
            );
        }
        if alive {
            let Some(started) = record.process_started_at else {
                return Response::error(
                    ErrorCode::Forbidden,
                    "cannot verify process identity before signaling",
                );
            };
            if current_started_at != Some(started) {
                return Response::error(
                    ErrorCode::Forbidden,
                    "process identity changed or is unavailable",
                );
            }
            let agent = {
                let mut state = lock(&self.state);
                let Some(current) = state.registry.get(&record.id) else {
                    return Response::error(ErrorCode::NotFound, "agent vanished");
                };
                if current.pid != record.pid
                    || current.process_started_at != record.process_started_at
                {
                    return Response::error(
                        ErrorCode::Conflict,
                        "agent identity changed during stop",
                    );
                }
                if !current.status.is_live() {
                    return Response::Agent {
                        agent: current.clone(),
                    };
                }
                let current = current.clone();
                match state.commit_stop(current, force, by) {
                    Ok(agent) => agent,
                    Err(error) => return *error,
                }
            };
            // A gentler request after a kill is still a kill: the record
            // holds the strongest one made of this run.
            let force = stop_force(&agent, force);
            // The identity checked above is the identity ended: on Unix a
            // signal to the pid (or the managed process group it leads);
            // on Windows the host crate terminates the process through a
            // handle whose birth it compares first, so a recycled pid is
            // never ended by mistake.
            #[cfg(unix)]
            {
                // A terminal program AgentDocker did not start ends without
                // undoing its terminal modes; read where it runs first.
                let restore = (!record.managed)
                    .then(|| {
                        let tty = record
                            .terminal
                            .as_ref()
                            .and_then(|host| host.tty.clone())
                            .or_else(|| agentdocker_host::terminal::device_of(pid))?;
                        let shell = procinfo::inspect(pid)?.ppid;
                        let shell_born = procinfo::start_time(shell)?;
                        let terminal = agentdocker_host::terminal::pin(&tty).ok()?;
                        Some(RanIn {
                            terminal,
                            tty,
                            shell,
                            shell_born,
                        })
                    })
                    .flatten();
                let target = if record.managed && record.process_group == Some(pid) {
                    Pid::from_raw(-target.as_raw())
                } else {
                    target
                };
                if let Err(err) = kill(
                    target,
                    if force {
                        Signal::SIGKILL
                    } else {
                        Signal::SIGTERM
                    },
                ) {
                    if err != Errno::ESRCH {
                        return Response::error(
                            ErrorCode::Forbidden,
                            format!("cannot signal pid {pid}: {err}"),
                        );
                    }
                }
                if let Some(ran) = restore {
                    restore_terminal_after(pid, started, ran);
                }
            }
            #[cfg(windows)]
            {
                let _ = target;
                if let Err(err) = procinfo::end(pid, started, force)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    return Response::error(
                        ErrorCode::Forbidden,
                        format!("cannot end pid {pid}: {err}"),
                    );
                }
            }
            return Response::Agent { agent };
        }
        let mut state = lock(&self.state);
        let Some(current) = state.registry.get(&record.id) else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        if current.pid != record.pid || current.process_started_at != record.process_started_at {
            return Response::error(ErrorCode::Conflict, "agent identity changed during stop");
        }
        if !current.status.is_live() {
            return Response::Agent {
                agent: current.clone(),
            };
        }
        // Its process and group were already gone: the stop did not end
        // it, and nothing saw how it ended.
        match state.mark_ended(
            &record.id,
            AgentStatus::Exited { code: None },
            Some(agentdocker_core::RunEnd::FoundGone),
        ) {
            Some(agent) => Response::Agent { agent },
            None => state
                .write_failure()
                .unwrap_or_else(|| Response::error(ErrorCode::NotFound, "agent vanished")),
        }
    }
    pub fn expire_leases(&self) {
        let mut state = lock(&self.state);
        state.expire_leases();
        state.expire_questions(Utc::now());
        state.expire_release_requests(Utc::now());
        state.expire_secret_reviews();
        // A word that expired changes an agent's answer with no event of
        // its own; the tick is where that is noticed.
        state.refresh_statuses(Utc::now());
    }
    /// Send the stale and contested notices that accumulated since the
    /// last tick, one message per reader and per channel.
    pub fn flush_notices(&self) {
        lock(&self.state).flush_notices();
    }
    pub fn prune_events(&self) {
        lock(&self.state).prune_events();
    }
    fn apply_vcs(&self, id: &AgentId, vcs: VcsState) {
        lock(&self.state).apply_vcs(id, vcs);
    }
    fn unsubscribe(&self, id: &AgentId) {
        lock(&self.state).unsubscribe(id);
    }

    /// Open (or create) the state database under `home` and restore state.
    pub fn open(home: PathBuf, socket: PathBuf) -> anyhow::Result<Self> {
        crate::startup_checkpoint("home_security_started");
        Self::secure_home(&home)?;
        crate::startup_checkpoint("home_security_ready");
        let store = Store::open(&home.join("state.db"))?;
        Self::with_store(home, socket, store)
    }

    /// Open the store as a successor that has not accepted yet: the
    /// schema is brought forward but its recorded version is not, so an
    /// aborted takeover leaves a database the predecessor still opens.
    pub fn open_pending(home: PathBuf, socket: PathBuf) -> anyhow::Result<Self> {
        crate::startup_checkpoint("home_security_started");
        Self::secure_home(&home)?;
        crate::startup_checkpoint("home_security_ready");
        let store = Store::open_pending(&home.join("state.db"))?;
        Self::with_store(home, socket, store)
    }

    fn secure_home(home: &Path) -> anyhow::Result<()> {
        agentdocker_host::dirs::secure_state_dir(home)?;
        let logs = home.join("logs");
        agentdocker_host::dirs::secure_state_dir(&logs)?;
        for entry in std::fs::read_dir(&logs)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "log") {
                agentdocker_host::dirs::private_file(&path, false, false)?;
            }
        }
        let daemon_log = paths::daemon_log(home);
        if std::fs::symlink_metadata(&daemon_log).is_ok() {
            agentdocker_host::dirs::private_file(&daemon_log, false, false)?;
        }
        Ok(())
    }

    pub fn with_store(home: PathBuf, socket: PathBuf, store: Store) -> anyhow::Result<Self> {
        crate::startup_checkpoint("state_restore_started");
        let now = Utc::now();
        // Before any recovery write: is coordination already offered to
        // someone? Then this process may not write until it has accepted
        // that offer as the named successor. Recovery still corrects memory
        // so the projection is right; the writes wait in `deferred` and land
        // as the successor's first act after acceptance. A stranger never
        // gets to run them at all.
        let pending_transfer = store
            .transfer()?
            .filter(|transfer| transfer.state == TransferState::Offered);
        let fenced = pending_transfer.is_some();
        let mut deferred: Vec<DeferredWrite> = Vec::new();
        let records = store.load_agents()?;
        // A shared name does not prove a shared identity. Refuse before any
        // recovery writes: retiring either record can strand its inbox and
        // release protection still held by a running process. Reconciliation
        // needs a durable alias migration, not a choice based on load order.
        let mut live_names = HashMap::new();
        for record in records.iter().filter(|record| record.status.is_live()) {
            if let Some(previous) = live_names.insert(&record.spec.name, &record.id) {
                anyhow::bail!(
                    "duplicate live agent name {} in stored records {previous} and {}; \
                     refusing recovery to preserve both identities and their protection",
                    record.spec.name,
                    record.id,
                );
            }
        }
        let mut registry = Registry::new();
        // No hook's held `standby` survives a restart: a standby a record
        // says is in progress is not, and a hook still waiting asks again.
        let mut records = records;
        for record in &mut records {
            if let Some(standby) = record.standby.as_mut() {
                standby.standing_by = None;
            }
        }
        // Validate every durable route before recovery can write any events,
        // statuses, leases or questions. A malformed alias is never ignored.
        for record in &records {
            registry.insert(record.clone())?;
        }
        registry.restore_aliases(&store.identity_aliases()?)?;
        let high_water = store.max_event_seq()?;
        anyhow::ensure!(
            high_water < i64::MAX as u64,
            "durable event sequence exhausted"
        );
        let mut next_seq = high_water + 1;
        for mut record in records {
            if record.managed
                && record.container.is_none()
                && record.status == AgentStatus::Created
                && !(record.spec.restore
                    && store
                        .document::<restore::RestorePoint>("restore_point", record.id.as_str())?
                        .is_some())
            {
                // The previous daemon stopped between creating the record and
                // spawning the process, so nothing is running for it.
                warn!(agent = %record.id.short(), name = %record.spec.name, "agent never started; recording failure");
                record.end_run(
                    AgentStatus::Failed {
                        reason: "daemon restarted before the process was spawned".to_owned(),
                    },
                    None,
                );
                record.finished_at = Some(now);
                let mut event = Event::new(
                    EventKind::AgentExited {
                        agent: record.id.clone(),
                        status: record.status.clone(),
                        ending: None,
                    },
                    now,
                );
                if fenced {
                    let record = record.clone();
                    deferred.push(Box::new(move |store, seq| {
                        event.seq = seq;
                        store.agent_transition(&record, &event)?;
                        Ok(1)
                    }));
                } else {
                    event.seq = next_seq;
                    store.agent_transition(&record, &event)?;
                    next_seq += 1;
                }
            }
            // A record written before `first_hand_at` was kept: a judgment
            // its stored first-hand report superseded comes off now, said
            // and written as that report would have taken it off.
            if record.status.is_live() && agentdocker_core::judgment::settle_loaded(&mut record) {
                let mut event = Event::new(
                    EventKind::AgentJudgmentCleared {
                        agent: record.id.clone(),
                        reason: agentdocker_core::judgment::ClearReason::Superseded
                            .as_str()
                            .to_owned(),
                    },
                    now,
                );
                if fenced {
                    let record = record.clone();
                    deferred.push(Box::new(move |store, seq| {
                        event.seq = seq;
                        store.agent_transition(&record, &event)?;
                        Ok(1)
                    }));
                } else {
                    event.seq = next_seq;
                    store.agent_transition(&record, &event)?;
                    next_seq += 1;
                }
            }
            let stored = registry.get_mut(&record.id).expect("record was validated");
            *stored = record;
        }
        let channels: HashMap<ChannelId, Channel> = store
            .documents::<Channel>("channel", None)
            .unwrap_or_default()
            .into_iter()
            .map(|channel| (channel.id.clone(), channel))
            .collect();
        let mut leases = LeaseTable::new();
        for mut lease in store.load_leases()? {
            if lease.is_expired(now)
                || !registry
                    .get(&lease.holder)
                    .is_some_and(|a| a.status.is_live())
            {
                let kind = if lease.is_expired(now) {
                    EventKind::LeaseExpired {
                        lease: lease.clone(),
                    }
                } else {
                    EventKind::LeaseReleased {
                        lease: lease.clone(),
                    }
                };
                let mut event = Event::new(kind, now);
                if fenced {
                    let id = lease.id.clone();
                    deferred.push(Box::new(move |store, seq| {
                        event.seq = seq;
                        store.delete_lease_with_event(&id, &event)?;
                        Ok(1)
                    }));
                } else {
                    event.seq = next_seq;
                    store.delete_lease_with_event(&lease.id, &event)?;
                    next_seq += 1;
                }
                continue;
            }
            if lease.resource.kind() == "file" {
                let path = physical_file(
                    &lease.resource,
                    registry.get(&lease.holder).and_then(|a| a.project.as_ref()),
                )
                .ok_or_else(|| {
                    anyhow::anyhow!("cannot migrate lease {} without its checkout", lease.id)
                })?;
                lease.resource =
                    ResourceKey::new(format!("path:{}", project::try_canonical(&path)?.display()));
                if fenced {
                    let lease = lease.clone();
                    deferred.push(Box::new(move |store, _| {
                        store.upsert_lease(&lease)?;
                        Ok(0)
                    }));
                } else {
                    store.upsert_lease(&lease)?;
                }
            }
            if leases.holders_of(&lease.resource).iter().any(|held| {
                held.holder != lease.holder
                    && (held.mode == LeaseMode::Exclusive || lease.mode == LeaseMode::Exclusive)
            }) {
                anyhow::bail!(
                    "stored lease {} overlaps another live holder after physical migration; stop the holders and retry",
                    lease.id
                );
            }
            leases.restore(lease);
        }
        let inboxes = store.load_inboxes()?;
        let inbox_bytes = inboxes
            .iter()
            .map(|(agent, messages)| {
                (
                    agent.clone(),
                    messages.iter().fold(0usize, |size, message| {
                        size.saturating_add(message_bytes(message))
                    }),
                )
            })
            .collect();
        let projects: HashMap<PathBuf, Option<String>> = store
            .load_projects()?
            .into_iter()
            .map(|(root, fingerprint)| (root, Some(fingerprint)))
            .collect();
        info!(
            agents = registry.len(),
            leases = leases.len(),
            inboxes = inboxes.len(),
            "state restored"
        );

        let unacknowledged: HashMap<AgentId, Unacknowledged> = store
            .documents::<Unacknowledged>(crate::store::UNACKNOWLEDGED_EXIT, None)?
            .into_iter()
            .map(|owed| (owed.agent.clone(), owed))
            .collect();
        let pauses: HashMap<ProjectId, agentdocker_core::Pause> = store
            .documents::<agentdocker_core::Pause>("pause", None)?
            .into_iter()
            .map(|pause| (pause.project.clone(), pause))
            .collect();
        let release_requests: HashMap<MessageId, agentdocker_core::ReleaseRequest> = store
            .documents::<agentdocker_core::ReleaseRequest>("release_request", None)?
            .into_iter()
            .map(|request| (request.message.clone(), request))
            .collect();
        let mut questions: HashMap<_, _> = store
            .documents::<agentdocker_core::Question>("question", None)?
            .into_iter()
            .map(|question| (question.id.clone(), question))
            .collect();
        let mut held_messages: HashMap<MessageId, agentdocker_core::HeldMessage> = store
            .documents::<agentdocker_core::HeldMessage>(inbound::DOCUMENT, None)?
            .into_iter()
            .map(|held| (held.question.clone(), held))
            .collect();
        // What a start finds ended. A question whose time ran out closes as
        // the tick closes it, with the held message it carries. A held
        // message whose question was already gone (an older daemon's reply
        // to its card could leave one) is dropped, attributed to recovery:
        // nothing says how its question ended, so none is closed for it.
        // Serving, that is one commit here. Fenced, nothing is written or
        // forgotten here: each stays in memory beside what it rides on,
        // the tick closes the expired after acceptance as it would any
        // other, and acceptance drops the orphans as its first act.
        if !fenced {
            let mut expired: Vec<_> = questions
                .values()
                .filter(|question| question.expired(now))
                .map(|question| question.id.clone())
                .collect();
            expired.sort();
            let mut orphans: Vec<_> = held_messages
                .values()
                .filter(|held| !questions.contains_key(&held.question))
                .collect();
            orphans.sort_by(|a, b| a.question.cmp(&b.question));
            let mut ended = closing::Closing::default();
            for held in orphans {
                ended.orphan(held);
            }
            for question in &expired {
                ended.end(
                    question,
                    held_messages.get(question),
                    closing::Ending::Closed(agentdocker_core::CloseReason::Expired),
                    inbound::EXPIRY,
                );
            }
            if !ended.is_empty() {
                let mut events = ended.events(Vec::new(), now);
                for (index, event) in events.iter_mut().enumerate() {
                    event.seq = next_seq + index as u64;
                }
                next_seq += events.len() as u64;
                store.documents_change(&[], &ended.deletes(), &events)?;
                ended.apply(&mut questions, &mut held_messages, &mut HashSet::new());
            }
        }
        anyhow::ensure!(
            questions
                .values()
                .filter(|question| !question.expired(now))
                .count()
                <= humans::MAX_QUESTIONS,
            "too many stored pending questions"
        );

        let (bus, _) = broadcast::channel(1024);
        let (events, _) = broadcast::channel(1024);
        #[cfg(test)]
        let runtime_roots = agentdocker_host::runtimes::Roots::bare(&home.join("machine"));
        Ok(Self {
            home,
            socket,
            started: Instant::now(),
            state: Mutex::new(
                State {
                    discovered: Discovered::default(),
                    store,
                    storage_error: None,
                    starting_cards: BTreeMap::new(),
                    ledger_since: HashMap::new(),
                    content_proofs: read_content::Proofs::default(),
                    coordination: match pending_transfer {
                        Some(transfer) => Coordination::Quiescing {
                            transfer: transfer.id,
                            offered: false,
                        },
                        None => Coordination::Serving,
                    },
                    owner_successor: None,
                    deferred_recovery: deferred,
                    in_flight: 0,
                    prepared_stop: None,
                    skipped_write: false,
                    registry,
                    leases,
                    inboxes,
                    inbox_bytes,
                    live_subscribers: HashMap::new(),
                    standbys: Default::default(),
                    keyed_sends: agentdocker_core::idempotency::IdempotencyLedger::default(),
                    supervised: HashMap::new(),
                    launching: HashMap::new(),
                    unacknowledged,
                    pending_restarts: HashMap::new(),
                    restart_endings: HashMap::new(),
                    container_busy: HashSet::new(),
                    transports: HashMap::new(),
                    projects,
                    next_seq,
                    bus,
                    events,
                    journal_seq: HashMap::new(),
                    journal_rings: HashMap::new(),
                    config_notice: None,
                    otlp_status: otlp::Status::default(),
                    agent_config_notice: None,
                    read_set_notice: None,
                    topic_config_notice: None,
                    last_head: HashMap::new(),
                    last_branch: HashMap::new(),
                    worktree_creators: HashMap::new(),
                    project_checkouts: HashMap::new(),
                    claude_config_dir: agentdocker_host::teams::claude_config_dir(),
                    team_processes: HashMap::new(),
                    team_rosters: HashMap::new(),
                    checkout_reads: HashMap::new(),
                    checkout_scans: HashMap::new(),
                    committing: std::collections::BTreeSet::new(),
                    removing: BTreeMap::new(),
                    cleaning_repos: HashSet::new(),
                    creating_worktrees: HashMap::new(),
                    controller_pins: HashMap::new(),
                    controller_pin_warnings: HashMap::new(),
                    question_waiters: HashSet::new(),
                    held_answers: HashMap::new(),
                    pending_stale: HashMap::new(),
                    stale_outstanding: HashMap::new(),
                    pending_contested: HashMap::new(),
                    journal_cursors: HashMap::new(),
                    channels,
                    contested: HashMap::new(),
                    contest_waiting: HashMap::new(),
                    questions,
                    blocked_defaults: HashSet::new(),
                    held_messages,
                    secret_reviews: HashMap::new(),
                    pauses,
                    release_requests,
                    waiting: agentdocker_core::WaitQueue::new(),
                    notifier: None,
                    host_policy: policies::Loaded::default(),
                    project_policies: HashMap::new(),
                    statuses: HashMap::new(),
                    refreshing_statuses: false,
                    judge_generation: 0,
                    judge_status: agentdocker_core::judgment::JudgeState::Off,
                    judge_reason: None,
                }
                .seeded(now),
            ),
            shutdown: Notify::new(),
            watcher_flush: Mutex::new(None),
            scanning: std::sync::atomic::AtomicBool::new(false),
            mirroring: std::sync::atomic::AtomicBool::new(false),
            judge: Mutex::new(judge::Judge::default()),
            judging: std::sync::atomic::AtomicBool::new(false),
            judge_watching: std::sync::atomic::AtomicBool::new(false),
            owner_mode: supervisor::OwnerMode::detect(),
            webhooks: Mutex::new(webhooks::Sinks::default()),
            held: Mutex::new(None),
            transferred_exit: Notify::new(),
            repo_clean_notify: Notify::new(),
            #[cfg(test)]
            repo_clean_hold: Mutex::new(None),
            #[cfg(test)]
            worktree_create_hold: Mutex::new(None),
            #[cfg(test)]
            seed_build_hold: Mutex::new(None),
            #[cfg(test)]
            repo_clean_wait_limit: Mutex::new(None),
            #[cfg(test)]
            relaunch_hold: Mutex::new(None),
            #[cfg(test)]
            fail_points: Mutex::new(HashSet::new()),
            #[cfg(test)]
            register_hold: Mutex::new(None),
            #[cfg(test)]
            removal_hold: Mutex::new(None),
            #[cfg(test)]
            claim_hold: Mutex::new(None),
            #[cfg(test)]
            runtime_roots: Mutex::new(runtime_roots),
            #[cfg(test)]
            cold_read: Mutex::new(None),
            peers: Mutex::new(person::Peers::default()),
            person_check: std::env::var_os("AGENTDOCKER_PERSON_CHECK").is_none_or(|v| v != "off"),
            agent_check: std::env::var_os("AGENTDOCKER_AGENT_CHECK").is_none_or(|v| v != "off"),
            witness_cli: Mutex::new(person::companion_cli().filter(|cli| cli.is_file())),
            scan_finished: Notify::new(),
            container_backend: Arc::new(agentdocker_host::containers::CliContainers),
            container_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            watcher_attach: watch::channel(WatcherLink::Off).0,
            restricted: Mutex::new(RestrictedEndpoint::Starting),
            installs: std::sync::atomic::AtomicU64::new(1),
            supervisions: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Start posting desktop notifications for messages that reach a
    /// person. Separate from `open` so tests, which have no desktop and
    /// want no side effects, simply never call it.
    pub fn notify_desktop(self: &Arc<Self>) {
        if std::env::var_os("AGENTDOCKER_NO_NOTIFICATIONS")
            .is_some_and(|value| !value.is_empty() && value != "0")
        {
            return;
        }
        let (tx, rx) = mpsc::channel(64);
        lock(&self.state).notifier = Some(tx);
        tokio::spawn(humans::notifier(rx, self.home.clone(), self.socket.clone()));
    }

    pub fn log_path(&self, id: &AgentId) -> PathBuf {
        self.home.join("logs").join(format!("{id}.log"))
    }

    /// Forget a record and, with it, the output captured for it: a
    /// forgotten agent's log is nobody's to read, its rotated half too.
    fn remove(&self, reference: &str) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        let response = lock(&self.state).remove(&id.to_string());
        if matches!(response, Response::Ok) {
            self.forget_logs(&id);
        }
        response
    }

    /// The logs of a record that is gone: its own and its controller's.
    fn forget_logs(&self, id: &AgentId) {
        let log = self.log_path(id);
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(paths::rotated_log(&log));
        let controller = controller_log(&self.home, id);
        let _ = std::fs::remove_file(&controller);
        let _ = std::fs::remove_file(paths::rotated_log(&controller));
    }

    /// Apply `[agents] retention` from `agentd.toml`, thirty days unless
    /// the file says otherwise: the records of agents that ended before
    /// the window and hold nothing — no lease, no open question, no input
    /// binding, no restart or restore policy, no provider limit — are
    /// forgotten the way `rm` forgets one, a bounded batch per tick, each
    /// said as `agent_removed` and the batch as `agents_pruned`. Every
    /// record is loaded at startup and looked at on every tick, so a
    /// daemon that kept them all would slow down for as long as it was
    /// used; the journal and the ledger keep a forgotten agent's id.
    pub fn apply_agent_retention(&self) {
        use agentdocker_core::config::{AGENT_RETENTION_BATCH, FILE_NAME};
        let path = self.home.join(FILE_NAME);
        let read = crate::config::read(&self.home).and_then(|config| {
            config
                .agents_retention()
                .map_err(|error| format!("{}: {error}", path.display()))
        });
        let removed = {
            let mut state = lock(&self.state);
            let window = match read {
                Ok(window) => {
                    state.agent_config_notice = None;
                    window
                }
                Err(notice) => {
                    if state.agent_config_notice.as_ref() != Some(&notice) {
                        warn!(%notice, "agent retention not applied");
                        state.agent_config_notice = Some(notice);
                    }
                    return;
                }
            };
            let Some(cutoff) = window.and_then(|window| Utc::now().checked_sub_signed(window))
            else {
                return;
            };
            let mut removed = Vec::new();
            for id in state.retirable_agents(cutoff, AGENT_RETENTION_BATCH) {
                // A refusal is a write that failed or was fenced: nothing
                // more lands this tick either.
                if !matches!(state.remove(id.as_str()), Response::Ok) {
                    break;
                }
                removed.push(id);
            }
            if !removed.is_empty() {
                info!(
                    count = removed.len(),
                    "forgot the records of agents that ended before the retention window"
                );
                state.emit(EventKind::AgentsPruned {
                    removed: removed.len(),
                });
            }
            removed
        };
        for id in &removed {
            self.forget_logs(id);
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        lock(&self.state).events.subscribe()
    }

    /// Whether the periodic process scan has anyone to tell: the app, an
    /// `events` stream, a webhook sink. Its findings are events and a
    /// cache; with nobody subscribed, `discover` scans when it is asked,
    /// and the daemon forks no `ps` every five seconds for nobody.
    pub fn discovery_watched(&self) -> bool {
        lock(&self.state).events.receiver_count() > 0
    }

    /// A daemon-configuration problem, said once per distinct notice
    /// and cleared when the file reads again.
    pub(crate) fn config_notice(&self, notice: String) {
        let mut state = lock(&self.state);
        if state.config_notice.as_ref() != Some(&notice) {
            warn!(%notice, "daemon configuration ignored");
            state.config_notice = Some(notice);
        }
    }

    /// Whether a synchronous `ask` is waiting on its connection for this
    /// question right now.
    #[cfg(test)]
    pub(crate) fn question_waiting(&self, question: &MessageId) -> bool {
        lock(&self.state).question_waiters.contains(question)
    }

    /// A record put straight into the registry and the store, for a test
    /// outside this module that needs one in a given state.
    #[cfg(test)]
    pub(crate) fn insert_record_for_test(&self, record: AgentRecord) -> Response {
        lock(&self.state).insert_record(record)
    }

    /// Every later store write fails, for a test outside this module.
    #[cfg(test)]
    pub(crate) fn reject_writes_for_test(&self) {
        lock(&self.state).store.reject_writes_for_test();
    }

    /// The agent records as the store holds them, for a test outside this
    /// module.
    #[cfg(test)]
    pub(crate) fn stored_agents_for_test(&self) -> Vec<AgentRecord> {
        lock(&self.state).store.load_agents().unwrap()
    }

    /// Subscribe and validate durable history in the same state snapshot.
    pub(crate) fn resume_events(
        &self,
        after: Option<&agentdocker_core::EventCursor>,
    ) -> Result<(broadcast::Receiver<Event>, crate::store::EventReplay), Box<Response>> {
        let state = lock(&self.state);
        if let Some(error) = state.storage_failure() {
            return Err(Box::new(error));
        }
        let receiver = state.events.subscribe();
        let replay = state
            .store
            .event_replay(after)
            .map_err(|error| {
                Box::new(Response::error(
                    ErrorCode::StorageUnavailable,
                    format!("cannot read durable event history: {error}"),
                ))
            })?
            .map_err(|error| Box::new(Response::error(ErrorCode::EventHistoryLost, error)))?;
        Ok((receiver, replay))
    }

    /// Resolves once a client has asked the daemon to exit.
    pub async fn shutdown_requested(&self) {
        self.shutdown.notified().await;
    }

    /// The last `limit` stored events, oldest first.
    pub fn recent_events(&self, limit: usize) -> Vec<Event> {
        if limit == 0 {
            return Vec::new();
        }
        lock(&self.state)
            .store
            .recent_events(limit)
            .unwrap_or_else(|err| {
                error!(%err, "failed to load event history");
                Vec::new()
            })
    }

    /// Handle every non-streaming request.
    pub async fn handle(self: &Arc<Self>, request: Request) -> Response {
        self.handle_authorized(request, None).await
    }

    /// [`Daemon::handle`], with what the socket's registration check let a
    /// `register` through on ([`Daemon::authorize_registration`]), which
    /// the registration holds to when it commits. `None` for anything the
    /// check did not look at: the daemon's own callers, a request that
    /// names no process, or the check switched off.
    pub(crate) async fn handle_authorized(
        self: &Arc<Self>,
        request: Request,
        authorized: Option<acting::Authorized>,
    ) -> Response {
        // A failed write makes the in-memory projection unsafe to serve. Keep
        // the daemon unavailable until restart reloads durable state; never
        // acknowledge a mutation or grant new protection from that projection.
        if matches!(request, Request::Shutdown) {
            self.shutdown.notify_one();
            return Response::Ok;
        }
        if let Some(error) = lock(&self.state).storage_refusal(matches!(request, Request::Ping)) {
            return error;
        }
        // Admission and the in-flight count move together under the lock:
        // an offer that finds the count at zero knows no admitted mutation
        // is still executing, so its final write follows every side effect.
        let admitted = mutates(&request);
        let in_flight = if admitted {
            let mut state = lock(&self.state);
            if let Some(refusal) = state.admission_refusal() {
                return refusal;
            }
            state.in_flight += 1;
            // Released on every exit, including a future dropped because
            // the client hung up mid-request; a leaked count would refuse
            // offers for the rest of this daemon's life.
            Some(InFlight(self.clone()))
        } else {
            None
        };
        // Boxed: `handle_healthy`'s future holds the route it awaits, and
        // left inline it lands on the caller's stack, which every caller
        // that awaits a `handle` inside its own async fn pays for again.
        // On the heap it costs one allocation per request, and the route
        // it sends the request to one more.
        let control = !admitted;
        let (response, settled) = ADMISSION
            .scope(
                std::cell::RefCell::new(Admission {
                    place: in_flight,
                    settled: false,
                }),
                Box::pin(async {
                    let response = self.handle_healthy(request, authorized).await;
                    let settled = ADMISSION.with(|admission| admission.borrow().settled);
                    (response, settled)
                }),
            )
            .await;
        if control || settled {
            // Reads and control requests answer for themselves, and so does
            // a request whose answer a landed write settled: a write the
            // fence skipped meanwhile is not their failure.
            return response;
        }
        match lock(&self.state).write_failure() {
            // The answer already is that refusal, with what the request
            // adds to it (a launch's evidence and next step): kept.
            Some(failure) if same_refusal(&failure, &response) => response,
            Some(failure) => failure,
            None => response,
        }
    }

    /// This request has written what it will write and is about to wait.
    /// Give its in-flight place up, so an offer need not wait with it;
    /// anything it writes after this is fenced like a tick writer's.
    fn done_writing(&self) {
        let _ = ADMISSION.try_with(|admission| admission.borrow_mut().place.take());
    }

    /// This request's answer is what it has written, which landed, and
    /// what it does from here is advisory (a memory add asking the judge).
    /// Give its place up as [`Self::done_writing`] does, and keep the
    /// answer: a write of the advisory part that the fence skips, or a
    /// failure latched after it, must not turn it into a refusal its
    /// client would send again, making the write twice.
    fn answer_settled(&self) {
        let _ = ADMISSION.try_with(|admission| {
            let mut admission = admission.borrow_mut();
            admission.settled = true;
            admission.place.take()
        });
    }

    /// Keep background host work ahead of any transfer offer, just like an
    /// admitted request. The guard covers its asynchronous host side effects.
    pub(crate) fn admit_background(self: &Arc<Self>) -> Result<InFlight, Box<Response>> {
        let mut state = lock(&self.state);
        if let Some(error) = state
            .storage_failure()
            .or_else(|| state.admission_refusal())
        {
            return Err(Box::new(error));
        }
        state.in_flight += 1;
        Ok(InFlight(self.clone()))
    }

    /// [`Daemon::admit_background`] for a scheduled restart, which also
    /// moves its scheduler entry in the same hold that decides: admitted,
    /// it is starting; refused by a transfer, it waits to retry. The hold
    /// that admits replaces any earlier refusal, so an old refusal is never
    /// said of an attempt under way. A restart with no entry (one started
    /// directly) is admitted the same way and moves nothing.
    pub(crate) fn admit_restart(
        self: &Arc<Self>,
        id: &AgentId,
        ending: Option<DateTime<Utc>>,
    ) -> RestartAdmission {
        use agentdocker_core::restart::Phase;
        let mut state = lock(&self.state);
        if let Some(error) = state.storage_failure() {
            return RestartAdmission::Refused(Box::new(error));
        }
        // Compared in the hold that admits, before any phase moves: a
        // record at another ending than the one this restart was scheduled
        // for is not this attempt's to start, nor is the marker there
        // (its own or a later ending's) its to call starting or refused.
        if state
            .registry
            .get(id)
            .is_some_and(|record| record.finished_at != ending)
        {
            return RestartAdmission::Superseded;
        }
        // The marker there is this attempt's only while it is for the
        // ending this restart was scheduled for.
        let own = state
            .restart_endings
            .get(id)
            .is_none_or(|scheduled| *scheduled == ending);
        if let Some(error) = state.admission_refusal() {
            if let Some(phase) = state.pending_restarts.get_mut(id).filter(|_| own) {
                *phase = Phase::Refused {
                    attempt: phase.attempt(),
                    at: Utc::now(),
                };
                state.publish_restart(id);
            }
            return RestartAdmission::Refused(Box::new(error));
        }
        state.in_flight += 1;
        if let Some(phase) = state.pending_restarts.get_mut(id).filter(|_| own) {
            *phase = Phase::Starting {
                attempt: phase.attempt(),
            };
            state.publish_restart(id);
        }
        RestartAdmission::Admitted(InFlight(self.clone()))
    }

    /// The wait is over and the request will write again: take a place
    /// back first, under the hold the caller already has, so going on is
    /// decided in the same hold as every other way the wait could end.
    /// Refused, with nothing applied, once coordination has been offered
    /// meanwhile. Keep the place with [`Self::resume_writing`] once the
    /// hold is over: it gives itself back under the state lock.
    fn readmit_locked(self: &Arc<Self>, state: &mut State) -> Result<InFlight, Box<Response>> {
        if let Some(refusal) = state.admission_refusal() {
            return Err(Box::new(refusal));
        }
        state.in_flight += 1;
        Ok(InFlight(self.clone()))
    }

    /// Keep a place [`Self::readmit_locked`] took where the request's
    /// handler gives it up. Outside a request (a direct call in a test)
    /// the place goes straight back with the guard.
    fn resume_writing(place: InFlight) {
        let _ = ADMISSION.try_with(|admission| admission.borrow_mut().place = Some(place));
    }

    /// Answer a request on a healthy daemon. The arms over every request
    /// are cut into routes of a few dozen each, and this match, which names
    /// every variant (so one with no route fails to compile), sends each to
    /// its own, boxed: a debug build gives an async function's frame a slot
    /// for each of its arms' values at once, and one match over all of them
    /// made a frame of over a megabyte that every request, the deepest
    /// included, ran inside.
    async fn handle_healthy(
        self: &Arc<Self>,
        request: Request,
        authorized: Option<acting::Authorized>,
    ) -> Response {
        let mut authorized = authorized;
        match request {
            request @ (Request::RecordEmission { .. }
            | Request::BuildImage { .. }
            | Request::Images
            | Request::Observe { .. }
            | Request::Stale { .. }
            | Request::Reads { .. }
            | Request::Checkpoint { .. }
            | Request::Resume { .. }
            | Request::Checkpoints { .. }
            | Request::Handoff { .. }
            | Request::Handoffs { .. }
            | Request::Import { .. }
            | Request::Validate { .. }
            | Request::Validations { .. }
            | Request::WorktreeCreate { .. }
            | Request::WorktreeDiff { .. }
            | Request::WorktreeRemove { .. }
            | Request::WorktreeRemoveNamed { .. }
            | Request::RepoClean { .. }
            | Request::ReviewBranch { .. }
            | Request::MergeBranch { .. }
            | Request::Commit { .. }
            | Request::ReportCommit { .. }
            | Request::Integrate { .. }
            | Request::Authenticate { .. }
            | Request::GrantAccess { .. }
            | Request::RevokeAccess { .. }
            | Request::Usage { .. }
            | Request::Ping
            | Request::DaemonProcess
            | Request::Run { .. }) => routed(|| self.route_1(request, &mut authorized)).await,
            request @ (Request::RunContainer { .. }
            | Request::RestartContainer { .. }
            | Request::Register { .. }
            | Request::SessionAttach { .. }
            | Request::ResumeSession { .. }
            | Request::ResumeTerminal { .. }
            | Request::Deregister { .. }
            | Request::Discover
            | Request::Runtimes
            | Request::Adopt { .. }
            | Request::Stop { .. }
            | Request::Remove { .. }
            | Request::List { .. }
            | Request::Inspect { .. }
            | Request::Restarts { .. }
            | Request::Heartbeat { .. }
            | Request::Report { .. }
            | Request::ReportActivity { .. }
            | Request::ReportModel { .. }
            | Request::ReportConversation { .. }
            | Request::StandbySet { .. }
            | Request::StandbyLaunch { .. }
            | Request::PrepareLaunch { .. }
            | Request::Standby { .. }
            | Request::StandbyEnd { .. }
            | Request::StandbyTold { .. }
            | Request::StandbyTurn { .. }
            | Request::Role { .. }
            | Request::RoleAssign { .. }
            | Request::Rename { .. }
            | Request::ReportAdapter { .. }
            | Request::ReportInput { .. }
            | Request::ReportPtyChannel { .. }
            | Request::ReportProvider { .. }
            | Request::ResumeProvider { .. }
            | Request::BindInput { .. }
            | Request::UpgradeController { .. }
            | Request::UnbindInput { .. }
            | Request::RetryController { .. }) => {
                routed(|| self.route_2(request, &mut authorized)).await
            }
            request @ (Request::ResumeInput { .. }
            | Request::DeliveryQueue { .. }
            | Request::Changes { .. }
            | Request::Overlap { .. }
            | Request::PrepareDaemonStop { .. }
            | Request::CancelDaemonStop { .. }
            | Request::Shutdown
            | Request::Reload
            | Request::Send { .. }
            | Request::Me { .. }
            | Request::OpenSecretReview { .. }
            | Request::SecretReviews { .. }
            | Request::AnswerSecretReview { .. }
            | Request::CancelSecretReview { .. }
            | Request::PollSecretReview { .. }
            | Request::Ask { .. }
            | Request::PostQuestion { .. }
            | Request::CancelQuestion { .. }
            | Request::Answer { .. }
            | Request::Questions { .. }
            | Request::Activity { .. }
            | Request::Waiting) => routed(|| self.route_3(request)).await,
            request @ (Request::TaskCreate { .. }
            | Request::TaskCreateMany { .. }
            | Request::TaskGet { .. }
            | Request::TaskPull { .. }
            | Request::TaskMove { .. }
            | Request::TaskUpdate { .. }
            | Request::TaskArchive { .. }
            | Request::Rules { .. }) => routed(|| self.route_4(request)).await,
            request @ (Request::RuleCreate { .. }
            | Request::RuleUpdate { .. }
            | Request::RuleDelete { .. }
            | Request::TaskStart { .. }
            | Request::Tags { .. }
            | Request::TagSave { .. }
            | Request::TagDelete { .. }
            | Request::RoleCatalog { .. }
            | Request::RoleSave { .. }
            | Request::RoleDelete { .. }
            | Request::Crew { .. }
            | Request::CrewSave { .. }
            | Request::CrewAccept { .. }
            | Request::TaskSearch { .. }
            | Request::Plans { .. }
            | Request::PlanGet { .. }
            | Request::PlanSave { .. }
            | Request::MemoryAdd { .. }
            | Request::MemorySearch { .. }
            | Request::MemoryProfile { .. }) => routed(|| self.route_5(request)).await,
            request @ (Request::Brief { .. }
            | Request::MemoryForget { .. }
            | Request::MemoryRetire { .. }
            | Request::Files { .. }
            | Request::FilePut { .. }
            | Request::FileGet { .. }
            | Request::FileLink { .. }
            | Request::FileDelete { .. }
            | Request::TaskUnarchive { .. }
            | Request::TaskArchiveLane { .. }
            | Request::TaskComment { .. }
            | Request::TaskCommentEdit { .. }
            | Request::TaskCommentDelete { .. }
            | Request::Boards { .. }
            | Request::BoardCreate { .. }
            | Request::BoardUpdate { .. }
            | Request::Tasks { .. }
            | Request::Pause { .. }
            | Request::ResumeProject { .. }
            | Request::Pauses
            | Request::ContestOpen { .. }
            | Request::ContestEnter { .. }
            | Request::ContestSubmit { .. }) => routed(|| self.route_6(request)).await,
            request @ (Request::Contests { .. }
            | Request::ContestClose { .. }
            | Request::Inbox { .. }
            | Request::PeekInput { .. }
            | Request::AckInbox { .. }
            | Request::ProviderInbox { .. }) => routed(|| self.route_7(request)).await,
            request @ (Request::Claim { .. }
            | Request::Renew { .. }
            | Request::Release { .. }
            | Request::ReleaseResource { .. }
            | Request::ReleaseAll { .. }
            | Request::RequestRelease { .. }
            | Request::RespondRelease { .. }
            | Request::JournalAdd { .. }
            | Request::Journal { .. }
            | Request::Channels { .. }
            | Request::Conversations { .. }
            | Request::History { .. }
            | Request::Delivery { .. }
            | Request::Thread { .. }
            | Request::MarkRead { .. }) => routed(|| self.route_8(request)).await,
            request @ (Request::SearchMessages { .. }
            | Request::ChannelOpen { .. }
            | Request::ChannelInvite { .. }
            | Request::ChannelClose { .. }
            | Request::ChannelPrune { .. }
            | Request::ReviewRequest { .. }
            | Request::Review { .. }
            | Request::CodeVerdict { .. }
            | Request::ReviewGate { .. }
            | Request::SupersedeVerdict { .. }
            | Request::Verdicts { .. }
            | Request::Authorship { .. }
            | Request::RecordGateRun { .. }
            | Request::GateRuns { .. }
            | Request::JournalPrune { .. }
            | Request::CheckpointPrune { .. }
            | Request::Vacuum { .. }
            | Request::Leases { .. }
            | Request::WebhookDeliveries { .. }
            | Request::Subscribe { .. }
            | Request::Events { .. }
            | Request::ResumeEvents { .. }
            | Request::Logs { .. }
            | Request::Attach { .. }
            | Request::AttachInput { .. }
            | Request::AttachResize { .. }) => routed(|| self.route_9(request)).await,
        }
    }

    /// The requests of route 1 ([`Self::handle_healthy`]).
    async fn route_1(
        self: &Arc<Self>,
        request: Request,
        authorized: &mut Option<acting::Authorized>,
    ) -> Response {
        match request {
            Request::RecordEmission { agent, emission } => self.record_emission(&agent, emission),
            Request::BuildImage { spec } => self.build_image(spec).await,
            Request::Images => self.images(),
            Request::Observe { agent, paths } => self.observe(&agent, paths).await,
            Request::Stale { agent, paths } => self.stale(&agent, paths).await,
            Request::Reads { agent } => self.reads(&agent),
            Request::Checkpoint {
                agent,
                key,
                task,
                assumptions,
                next_steps,
                links,
                release_leases,
            } => {
                self.checkpoint(
                    &agent,
                    recovery::CheckpointArgs {
                        key,
                        task,
                        assumptions,
                        next_steps,
                        links,
                        release: release_leases,
                    },
                )
                .await
            }
            Request::Resume {
                agent,
                checkpoint,
                acknowledge,
            } => self.resume(&agent, &checkpoint, acknowledge).await,
            Request::Checkpoints { agent } => self.checkpoints(agent.as_deref()),
            Request::Handoff {
                agent,
                to,
                task,
                note,
                links,
                transfer_leases,
                key,
            } => {
                self.handoff(
                    &agent,
                    handoff::HandoffArgs {
                        to,
                        task,
                        note,
                        links,
                        transfer_leases,
                        key,
                    },
                )
                .await
            }
            Request::Handoffs { agent } => self.handoffs(agent.as_deref()),
            Request::Import { agent, bundle } => self.import(&agent, *bundle).await,
            Request::Validate {
                agent,
                command,
                timeout_secs,
            } => self.validate(&agent, command, timeout_secs).await,
            Request::Validations { agent } => self.validations(&agent),
            Request::WorktreeCreate {
                agent,
                path,
                branch,
                from,
                seed_build,
            } => {
                self.worktree_create(&agent, path, branch, from, seed_build)
                    .await
            }
            Request::WorktreeDiff { agent } => self.worktree_diff(&agent).await,
            Request::WorktreeRemove { agent } => self.worktree_remove(&agent).await,
            Request::WorktreeRemoveNamed {
                agent,
                path,
                branch,
            } => self.worktree_remove_named(&agent, path, branch).await,
            Request::RepoClean {
                from,
                path,
                preview,
                plan_id,
            } => self.repo_clean(&from, path, preview, plan_id).await,
            Request::ReviewBranch { agent } => self.review_branch(&agent).await,
            Request::MergeBranch { from, agent, head } => {
                self.merge_branch(&from, &agent, &head).await
            }
            Request::Commit {
                agent,
                message,
                all,
                push,
            } => self.commit(&agent, message, all, push).await,
            Request::ReportCommit {
                checkout,
                token,
                head,
                branch,
                agent,
            } => {
                // The owner the socket authenticated the report for, beside
                // the request; an in-process caller has none.
                let session = match authorized.take() {
                    Some(acting::Authorized::ReportOwner(owner)) => Some(owner),
                    _ => None,
                };
                self.report_commit(checkout, token, head, branch, agent, session)
                    .await
            }
            Request::Integrate {
                agent,
                source,
                validation,
                apply,
            } => self.integrate(&agent, source, validation, apply).await,
            Request::Authenticate { .. } => Response::error(
                ErrorCode::Forbidden,
                "authenticate only on the restricted endpoint",
            ),
            Request::GrantAccess {
                agent,
                container_root,
                ttl_secs,
            } => self.grant_access(&agent, container_root, ttl_secs),
            Request::RevokeAccess { grant } => self.revoke_access(&grant),
            Request::Usage {
                project,
                agent,
                since,
                until,
                by,
            } => {
                self.usage(agentdocker_core::usage::report::Query {
                    project,
                    agent,
                    since,
                    until,
                    by,
                })
                .await
            }
            Request::Ping => self.ping(),
            Request::DaemonProcess => {
                let state = lock(&self.state);
                let successor = match &state.coordination {
                    Coordination::Quiescing { .. } | Coordination::Transferred { .. } => {
                        state.owner_successor
                    }
                    Coordination::Serving => None,
                };
                Response::DaemonProcess {
                    pid: std::process::id(),
                    started_at: agentdocker_host::procinfo::start_time(std::process::id()),
                    successor: successor.map(|(pid, _)| pid),
                    successor_started_at: successor.map(|(_, born)| born),
                }
            }
            Request::Run { spec } => self.run(spec).await,
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 2 ([`Self::handle_healthy`]).
    async fn route_2(
        self: &Arc<Self>,
        request: Request,
        authorized: &mut Option<acting::Authorized>,
    ) -> Response {
        match request {
            Request::RunContainer {
                spec,
                build,
                options,
            } => {
                if spec.in_pane {
                    // A container has its own lifecycle and its own
                    // terminal; a tmux pane would own neither.
                    Response::error(
                        ErrorCode::Invalid,
                        "in_pane is for a process on this host; a container is started by the \
                         engine, so there is nothing for tmux to own",
                    )
                } else {
                    self.run_container(spec, build, options).await
                }
            }
            Request::RestartContainer { agent } => self.restart_container(&agent).await,
            Request::Register { spec, pid, session } => {
                let registered = self.register(spec, pid, session, authorized.take()).await;
                self.trace_starter(&registered);
                self.note_team(&registered).await;
                registered
            }
            Request::SessionAttach {
                runtime,
                profile,
                session,
                workdir,
                adapter,
            } => {
                let attached = self
                    .session_attach(runtime, profile, session, workdir, adapter)
                    .await;
                self.trace_starter(&attached);
                attached
            }
            Request::ResumeSession { agent, spec } => self.resume_session(&agent, spec, None).await,
            Request::ResumeTerminal {
                agent,
                spec,
                launcher,
            } => {
                self.resume_session(agent.as_str(), spec, Some(launcher))
                    .await
            }
            Request::Deregister { agent } => lock(&self.state).deregister(&agent),
            Request::Discover => self.discover().await,
            Request::Runtimes => self.runtimes().await,
            Request::Adopt { pid, name, runtime } => {
                let adopted = self.adopt(pid, name, runtime, authorized.take()).await;
                self.trace_starter(&adopted);
                self.note_team(&adopted).await;
                adopted
            }
            Request::Stop { agent, force } => self.stop_agent(&agent, force).await,
            Request::Remove { agent } => self.remove(&agent),
            Request::List {
                all,
                project,
                labels,
            } => self.list(all, project, labels).await,
            Request::Inspect { agent } => {
                let mut response = lock(&self.state).inspect(&agent);
                if let Response::Agent { agent } = &mut response {
                    refresh_lost_owner(agent);
                }
                response
            }
            Request::Restarts { agent } => lock(&self.state).restarts(agent.as_deref()),
            Request::Heartbeat { agent } => match self.resolve(&agent) {
                Ok(id) => {
                    lock(&self.state).touch(&id);
                    Response::Ok
                }
                Err(response) => *response,
            },
            Request::Report { agent, vcs } => lock(&self.state).report(&agent, vcs),
            Request::ReportActivity { agent, observation } => {
                lock(&self.state).report_activity(&agent, observation, Utc::now())
            }
            Request::ReportModel {
                agent,
                session,
                process_started_at,
                turn,
                model,
                observed_at,
            } => {
                // The agent the socket authenticated the report for, beside
                // the request; an in-process caller has none.
                let reporter = match authorized.take() {
                    Some(acting::Authorized::ModelReporter(agent)) => Some(agent),
                    _ => None,
                };
                self.report_model(
                    &agent,
                    session,
                    process_started_at,
                    turn,
                    model,
                    observed_at,
                    reporter,
                )
            }
            Request::ReportConversation {
                agent,
                conversation,
            } => lock(&self.state).report_conversation(&agent, &conversation),
            Request::StandbySet {
                agent,
                target,
                bound_secs,
            } => lock(&self.state).standby_set(&agent, &target, bound_secs),
            Request::StandbyLaunch {
                agent,
                pid,
                born,
                bound_secs,
            } => lock(&self.state).standby_launch(&agent, pid, born, bound_secs),
            Request::PrepareLaunch {
                from,
                project,
                pid,
                born,
                role,
                name,
                standby_secs,
                command,
                allow_agentdocker_tools,
            } => {
                let project_id = if project.is_some() || role.is_some() {
                    match self.named_project(project.as_deref(), None).await {
                        Ok(id) => Some(id),
                        Err(response) => return *response,
                    }
                } else {
                    None
                };
                lock(&self.state).prepare_launch(
                    &from,
                    project_id,
                    pid,
                    born,
                    role,
                    name,
                    standby_secs,
                    command,
                    allow_agentdocker_tools,
                )
            }
            Request::Standby {
                agent,
                until,
                pid,
                born,
            } => self.standby(&agent, until, pid, born).await,
            Request::StandbyEnd { agent, reason } => {
                let mut state = lock(&self.state);
                match state.resolve(&agent) {
                    Ok(id) => {
                        state.end_standby(&id, None, reason);
                        // With no wait in progress there is still a
                        // listening to end, and a record to say so.
                        if reason == agentdocker_core::agent::StandbyEnd::Stopped {
                            state.standby_stopped(&id);
                        }
                        if matches!(
                            reason,
                            agentdocker_core::agent::StandbyEnd::Stopped
                                | agentdocker_core::agent::StandbyEnd::Closed
                        ) {
                            state.settle_unanswered_wake(&id);
                        }
                        state.write_failure().unwrap_or(Response::Ok)
                    }
                    Err(error) => *error,
                }
            }
            Request::StandbyTold { agent, messages } => {
                lock(&self.state).standby_told(&agent, messages)
            }
            Request::StandbyTurn {
                agent,
                continuation,
            } => lock(&self.state).standby_turn(&agent, continuation),
            Request::Role { agent, role } => lock(&self.state).set_role(&agent, role, Utc::now()),
            Request::RoleAssign {
                from,
                agent,
                add,
                remove,
                replace,
            } => lock(&self.state).role_assign(&from, &agent, &add, &remove, &replace),
            Request::Rename { agent, name } => lock(&self.state).rename(&agent, name, Utc::now()),
            Request::ReportAdapter {
                agent,
                adapter,
                contact,
            } => lock(&self.state).report_adapter(&agent, adapter, contact, Utc::now()),
            Request::ReportInput {
                agent,
                process_started_at,
                observed_at,
                report,
                token,
            } => lock(&self.state).report_input(
                &agent,
                process_started_at,
                observed_at,
                report,
                token.as_deref(),
                Utc::now(),
            ),
            Request::ReportPtyChannel {
                agent,
                process_started_at,
                observed_at,
                report,
                token,
            } => lock(&self.state).report_pty_channel(
                &agent,
                process_started_at,
                observed_at,
                report,
                token.as_deref(),
                Utc::now(),
            ),
            Request::ReportProvider {
                agent,
                process_started_at,
                observed_at,
                report,
            } => lock(&self.state).report_provider(
                &agent,
                process_started_at,
                observed_at,
                report,
                Utc::now(),
            ),
            Request::ResumeProvider { agent, blocked_at } => {
                lock(&self.state).resume_provider(&agent, blocked_at, Utc::now())
            }
            Request::BindInput {
                agent,
                provider,
                controller,
                token,
                launch,
            } => lock(&self.state).bind_input(&agent, provider, controller, &token, launch, self),
            Request::UpgradeController {
                agent,
                provider,
                controller,
                previous,
                launch,
                token,
            } => lock(&self.state).upgrade_controller(
                &agent,
                (provider, controller, previous),
                launch,
                &token,
                Utc::now(),
            ),
            Request::UnbindInput {
                agent,
                token,
                force,
            } => lock(&self.state).unbind_input(&agent, token.as_deref(), force, Utc::now()),
            Request::RetryController { agent } => {
                lock(&self.state).retry_controller(&agent, Utc::now())
            }
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 3 ([`Self::handle_healthy`]).
    async fn route_3(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::ResumeInput {
                agent,
                predecessor,
                provider,
                launch,
            } => lock(&self.state).resume_input(&agent, &predecessor, provider, launch, Utc::now()),
            Request::DeliveryQueue { agent } => {
                let mut state = lock(&self.state);
                match state.input_consumer(&agent, false) {
                    Ok(()) => {
                        let response = state.delivery_queue(&agent);
                        state.offered_to_legacy(&agent, &response);
                        response
                    }
                    Err(error) => *error,
                }
            }
            Request::Changes {
                project,
                since_seq,
                path,
                agent,
                limit,
            } => self.changes(&project, since_seq, path, agent, limit).await,
            Request::Overlap {
                project,
                since_seq,
                agent,
            } => self.overlap(&project, since_seq, agent).await,
            Request::Shutdown => {
                info!("shutdown requested by a client");
                self.shutdown.notify_one();
                Response::Ok
            }
            Request::PrepareDaemonStop { stop_agents } => self.prepare_stop(stop_agents).await,
            Request::CancelDaemonStop { ticket } => lock(&self.state).cancel_stop(&ticket),
            Request::Reload => self.hand_over().await,
            Request::Send {
                from,
                to,
                kind,
                payload,
                reply_to,
                links,
                idempotency_key,
            } => {
                self.send(SendArgs {
                    from,
                    to,
                    kind,
                    payload,
                    reply_to,
                    links,
                    idempotency_key,
                })
                .await
            }
            Request::Me { workdir } => self.me(workdir).await,
            Request::OpenSecretReview {
                agent,
                owner,
                recipient,
                request,
                token,
            } => lock(&self.state).open_secret_review(&agent, owner, &recipient, request, token),
            Request::SecretReviews { recipient } => {
                lock(&self.state).list_secret_reviews(&recipient)
            }
            Request::AnswerSecretReview {
                from,
                review,
                answers,
                retention_acknowledged,
            } => lock(&self.state).answer_secret_review(
                &from,
                &review,
                answers,
                retention_acknowledged,
            ),
            Request::CancelSecretReview { from, review } => {
                lock(&self.state).cancel_secret_review(&from, &review)
            }
            Request::PollSecretReview {
                agent,
                owner,
                review,
                token,
                close,
            } => lock(&self.state).poll_secret_review(&agent, &owner, &review, &token, close),
            Request::Ask {
                from,
                to,
                question,
                timeout_secs,
                form,
            } => self.ask(from, to, question, timeout_secs, form).await,
            Request::PostQuestion {
                from,
                to,
                question,
                presentation,
                timeout_secs,
                form,
            } => {
                self.post_question(from, to, question, presentation, timeout_secs, form)
                    .await
            }
            Request::CancelQuestion { agent, message } => self.cancel_question(&agent, &message),
            Request::Answer {
                from,
                message,
                text,
                choices,
                other,
                note,
            } => self.answer(from, message, text, choices, other, note).await,
            Request::Questions { agent } => self.questions(agent),
            Request::Activity {
                agent,
                project,
                all,
            } => self.activity(agent, project, all).await,
            Request::Waiting => self.waiting(),
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 4 ([`Self::handle_healthy`]).
    async fn route_4(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::TaskCreate {
                from,
                project,
                title,
                acceptance,
                column,
                links,
                board,
                lane,
                description,
                priority,
                size,
                due,
                external_blocker,
                parent,
                blocked_by,
                tags,
                plan,
            } => {
                let card = agentdocker_core::protocol::BatchCard {
                    reference: None,
                    title,
                    acceptance,
                    description,
                    lane: None,
                    priority,
                    size,
                    due,
                    external_blocker,
                    parent,
                    blocked_by,
                    tags,
                    links,
                    plan,
                };
                self.task_file(
                    tasks::Filing {
                        from,
                        project,
                        board,
                        lane,
                        column,
                        tags: Vec::new(),
                        cards: vec![card],
                    },
                    false,
                )
                .await
            }
            Request::TaskCreateMany {
                from,
                project,
                board,
                lane,
                tags,
                cards,
            } => {
                self.task_file(
                    tasks::Filing {
                        from,
                        project,
                        board,
                        lane,
                        column: None,
                        tags,
                        cards,
                    },
                    true,
                )
                .await
            }
            Request::TaskGet { task } => self.task_get(&task),
            Request::TaskPull {
                agent,
                task,
                take_over_from,
                project,
                board,
                unblock,
            } => {
                self.task_pull(
                    &agent,
                    task.as_deref(),
                    take_over_from.as_deref(),
                    project.as_deref(),
                    board.as_deref(),
                    unblock.as_deref(),
                )
                .await
            }
            Request::TaskMove {
                agent,
                task,
                column,
                to,
                after,
                before,
                comment,
            } => self.task_move(
                &agent,
                &task,
                tasks::TaskMoveArgs {
                    column,
                    to: to.as_deref(),
                    after: after.as_deref(),
                    before: before.as_deref(),
                    comment: comment.as_deref(),
                },
            ),
            Request::TaskUpdate {
                agent,
                task,
                title,
                acceptance,
                assignee,
                links,
                description,
                priority,
                size,
                due,
                external_blocker,
                parent,
                blocked_by,
                tags,
                plan,
                expected_updated_at,
            } => self.task_update(
                &agent,
                &task,
                tasks::TaskChange {
                    expected_updated_at,
                    title,
                    acceptance,
                    assignee,
                    links,
                    description,
                    priority,
                    size,
                    due,
                    external_blocker,
                    parent,
                    blocked_by,
                    tags,
                    plan,
                },
            ),
            Request::TaskArchive { agent, task } => self.task_archive(&agent, &task),
            Request::Rules { project, board } => self.rules(project, board).await,
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 5 ([`Self::handle_healthy`]).
    async fn route_5(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::RuleCreate {
                from,
                project,
                board,
                name,
                trigger,
                action,
            } => {
                self.rule_create(&from, project, board, &name, trigger, action)
                    .await
            }
            Request::RuleUpdate {
                from,
                rule,
                name,
                trigger,
                action,
                enabled,
            } => self.rule_update(&from, &rule, name, trigger, action, enabled),
            Request::RuleDelete { from, rule } => self.rule_delete(&from, &rule),
            Request::TaskStart {
                from,
                task,
                runtime,
                args,
                workdir,
                allow_agentdocker_tools,
            } => {
                self.task_start(
                    &from,
                    &task,
                    runtime,
                    args,
                    workdir,
                    allow_agentdocker_tools,
                )
                .await
            }
            Request::Tags { project } => self.tags(project).await,
            Request::TagSave {
                from,
                project,
                name,
                color,
                rename,
            } => self.tag_save(&from, project, &name, color, rename).await,
            Request::TagDelete {
                from,
                project,
                name,
            } => self.tag_delete(&from, project, &name).await,
            Request::RoleCatalog { project } => self.role_catalog(project).await,
            Request::RoleSave {
                from,
                project,
                role,
                name,
                color,
                description,
                tools,
            } => {
                self.role_save(
                    &from,
                    project,
                    tasks::RoleSaveArgs {
                        existing: role,
                        name,
                        color,
                        description,
                        tools,
                    },
                )
                .await
            }
            Request::RoleDelete {
                from,
                project,
                role,
            } => self.role_delete(&from, project, &role).await,
            Request::Crew { project } => self.crew(project).await,
            Request::CrewSave {
                from,
                project,
                expect,
                members,
            } => self.crew_save(&from, project, expect, members).await,
            Request::CrewAccept {
                from,
                project,
                proposal,
            } => self.crew_accept(&from, project, &proposal).await,
            Request::TaskSearch {
                query,
                project,
                archived,
                limit,
            } => self.task_search(&query, project, archived, limit).await,
            Request::Plans { project, archived } => self.plans(project, archived).await,
            Request::PlanGet { plan } => self.plan_get(&plan),
            Request::PlanSave {
                from,
                project,
                plan,
                title,
                body,
                status,
                revision,
            } => {
                self.plan_save(&from, project, plan, (title, body, status), revision)
                    .await
            }
            Request::MemoryAdd {
                from,
                project,
                text,
                links,
                supersedes,
                standing,
                forget_after,
                roles,
                valid_from,
            } => {
                self.memory_add(
                    &from,
                    project,
                    &text,
                    links,
                    supersedes,
                    standing,
                    forget_after,
                    roles,
                    valid_from,
                )
                .await
            }
            Request::MemorySearch {
                from,
                project,
                query,
                limit,
                as_of,
                include_superseded,
                min_score,
            } => {
                self.memory_search(tasks::MemorySearchArgs {
                    from,
                    project,
                    query,
                    limit,
                    as_of,
                    include_superseded,
                    min_score,
                })
                .await
            }
            Request::MemoryProfile {
                from,
                project,
                max_chars,
                as_of,
            } => self.memory_profile(from, project, max_chars, as_of).await,
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 6 ([`Self::handle_healthy`]).
    async fn route_6(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::Brief { from, project } => self.work_brief(&from, project.as_deref()).await,
            Request::MemoryForget { from, memory } => self.memory_forget(&from, &memory),
            Request::MemoryRetire {
                from,
                memory,
                reason,
            } => self.memory_retire(&from, &memory, &reason),
            Request::Files { project, task } => self.files(project, task).await,
            Request::FilePut {
                from,
                project,
                name,
                media_type,
                text,
                base64,
                task,
            } => {
                self.file_put(
                    &from,
                    project,
                    tasks::FilePutArgs {
                        name,
                        media_type,
                        text,
                        base64,
                        task,
                    },
                )
                .await
            }
            Request::FileGet { file } => self.file_get(&file),
            Request::FileLink {
                from,
                file,
                task,
                unlink,
            } => self.file_link(&from, &file, &task, unlink),
            Request::FileDelete { from, file } => self.file_delete(&from, &file),
            Request::TaskUnarchive { agent, task } => self.task_unarchive(&agent, &task),
            Request::TaskArchiveLane {
                from,
                project,
                board,
                lane,
            } => {
                self.task_archive_lane(&from, project.as_deref(), board.as_deref(), &lane)
                    .await
            }
            Request::TaskComment {
                from,
                task,
                body,
                reply_to,
            } => self.task_comment(&from, &task, &body, reply_to.as_deref()),
            Request::TaskCommentEdit {
                from,
                comment,
                body,
            } => self.task_comment_change(&from, &comment, Some(&body)),
            Request::TaskCommentDelete { from, comment } => {
                self.task_comment_change(&from, &comment, None)
            }
            Request::Boards { project } => self.boards(project.as_deref(), None).await,
            Request::BoardCreate {
                from,
                project,
                name,
                template,
            } => {
                self.board_create(&from, project.as_deref(), &name, &template)
                    .await
            }
            Request::BoardUpdate {
                from,
                project,
                board,
                name,
                lanes,
                pull_source,
                pull_target,
            } => {
                self.board_update(
                    &from,
                    project.as_deref(),
                    &board,
                    tasks::BoardChange {
                        name,
                        lanes,
                        pull_source,
                        pull_target,
                    },
                )
                .await
            }
            Request::Tasks {
                project,
                column,
                archived,
                offset,
                limit,
                board,
                lane,
                assignee,
                agent,
                open,
                query,
                tag,
            } => {
                self.tasks(tasks::TaskQuery {
                    project,
                    column,
                    archived,
                    offset,
                    limit,
                    board,
                    lane,
                    assignee,
                    agent,
                    open,
                    query,
                    tag,
                })
                .await
            }
            Request::Pause {
                from,
                project,
                reason,
            } => self.pause(from, project, reason).await,
            Request::ResumeProject { from, project } => self.resume_project(from, project).await,
            Request::Pauses => self.pauses(),
            Request::ContestOpen {
                agent,
                project,
                task,
                metric,
                entrants,
                channel,
            } => self.contest_open(&agent, project, task, metric, entrants, channel),
            Request::ContestEnter { agent, contest } => self.contest_enter(&agent, &contest),
            Request::ContestSubmit {
                agent,
                contest,
                validation,
                score,
            } => self.contest_submit(&agent, &contest, &validation, score),
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 7 ([`Self::handle_healthy`]).
    async fn route_7(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::Contests {
                contest,
                project,
                agent,
                all,
            } => self.contests(contest, project, agent, all),
            Request::ContestClose {
                agent,
                contest,
                winner,
                resolution,
            } => self.contest_close(&agent, &contest, winner, resolution),
            Request::Inbox { agent, drain } => {
                let mut state = lock(&self.state);
                // Even a read without drain may be the session's own reader
                // putting the text in front of the model, and a bound
                // controller cannot be told that this happened between its
                // snapshot and its enqueue; so a bound queue answers
                // `input_owned` to every legacy read, and a person looks
                // with `peek_input`. A managed bridge session keeps its
                // non-draining read for the app, as before.
                match if drain {
                    state.input_consumer(&agent, false)
                } else {
                    state.readable_inbox(&agent)
                } {
                    Ok(()) => {
                        let response = state.inbox(&agent, drain);
                        if !drain {
                            state.offered_to_legacy(&agent, &response);
                        }
                        response
                    }
                    Err(error) => *error,
                }
            }
            Request::PeekInput { agent } => {
                let mut state = lock(&self.state);
                match state.resolve(&agent) {
                    Ok(id) => match state.read_inbox(&id, false) {
                        Ok(messages) => Response::Messages { messages },
                        Err(error) => *error,
                    },
                    Err(error) => *error,
                }
            }
            Request::AckInbox { agent, messages } => {
                let mut state = lock(&self.state);
                // Kept topic messages move the agent's topic cursors; the
                // rest are the queue's, acknowledged as they always were.
                let (topics, rest) = match state.split_topic_acks(&agent, &messages) {
                    Ok(split) => split,
                    Err(error) => return *error,
                };
                if rest.len() != messages.len() {
                    if !rest.is_empty()
                        && let Err(error) = state.legacy_ack_allowed(&agent, &rest)
                    {
                        return *error;
                    }
                    if let Err(error) = state.ack_topics(&agent, &topics) {
                        return *error;
                    }
                    if rest.is_empty() {
                        return Response::Ok;
                    }
                }
                let messages = rest;
                match state.legacy_ack_allowed(&agent, &messages) {
                    Ok(()) => {
                        let response = state.ack_inbox(&agent, &messages);
                        if matches!(response, Response::Ok)
                            && let Ok(id) = state.resolve(&agent)
                        {
                            state.forget_delivered(&id, &messages);
                        }
                        response
                    }
                    Err(error) => *error,
                }
            }
            Request::ProviderInbox {
                agent,
                acknowledge,
                token,
            } => {
                let mut state = lock(&self.state);
                if let Some(token) = token.as_deref()
                    && state
                        .resolve(&agent)
                        .ok()
                        .and_then(|id| state.registry.get(&id).map(|r| r.input_binding.is_some()))
                        .unwrap_or(false)
                {
                    return state.bound_read(&agent, &acknowledge, token);
                }
                if let Ok(id) = state.resolve(&agent)
                    && state
                        .registry
                        .get(&id)
                        .is_some_and(|r| r.input_binding.is_some())
                {
                    return Response::error(
                        ErrorCode::Forbidden,
                        "this agent's input is bound to a controller; a token is required",
                    );
                }
                if token.is_some() {
                    return Response::error(
                        ErrorCode::Forbidden,
                        "this agent has no bound input controller",
                    );
                }
                match state.input_consumer(&agent, true) {
                    Ok(()) => match state.ack_inbox(&agent, &acknowledge) {
                        Response::Ok => match state.delivery_queue(&agent) {
                            // Existing owned consumers predate InputWaiting.
                            // A gated poll offers no input and retains all rows;
                            // proven acknowledgements above still complete.
                            Response::InputWaiting { .. } => Response::Messages {
                                messages: Vec::new(),
                            },
                            response => response,
                        },
                        error => error,
                    },
                    Err(error) => *error,
                }
            }
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 8 ([`Self::handle_healthy`]).
    async fn route_8(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::Claim {
                agent,
                resource,
                mode,
                amount,
                ttl_secs,
                note,
                wait_secs,
                priority,
                automatic,
                fresh,
                actor,
            } => {
                self.claim(
                    &agent,
                    leases::ClaimArgs {
                        resource,
                        mode,
                        amount,
                        ttl_secs,
                        note,
                        wait_secs,
                        priority,
                        automatic,
                        fresh,
                        actor,
                    },
                )
                .await
            }
            Request::Renew {
                agent,
                lease,
                ttl_secs,
            } => lock(&self.state).renew(&agent, &lease, ttl_secs),
            Request::Release {
                agent,
                lease,
                summary,
                summary_source,
            } => {
                self.flush_release_watcher(&agent, Some(&lease)).await;
                lock(&self.state).release(&agent, &lease, summary, summary_source)
            }
            Request::ReleaseResource {
                agent,
                resource,
                summary,
                summary_source,
            } => {
                self.flush_release_watcher(&agent, None).await;
                // The resource as a claim of it would be keyed: a path made
                // physical, a `file:` alias resolved in the holder's project.
                let holder = match self.resolve(&agent) {
                    Ok(id) => id,
                    Err(response) => return *response,
                };
                let key = match self
                    .localise(ResourceKey::new(resource), Some(&holder), false)
                    .await
                {
                    Ok(key) => key,
                    Err(response) => return *response,
                };
                lock(&self.state).release_resource(&agent, &key, summary, summary_source)
            }
            Request::ReleaseAll {
                agent,
                summary,
                summary_source,
                only_automatic,
                actor,
            } => {
                self.flush_release_watcher(&agent, None).await;
                lock(&self.state).release_all(
                    &agent,
                    summary,
                    summary_source,
                    only_automatic,
                    actor.as_deref(),
                )
            }
            Request::RequestRelease {
                from,
                resource,
                reason,
            } => self.request_release(from, resource, reason).await,
            Request::RespondRelease {
                from,
                request,
                accept,
                text,
            } => self.respond_release(from, request, accept, text).await,
            Request::JournalAdd { agent, summary } => {
                lock(&self.state).journal_add(&agent, summary)
            }
            Request::Journal {
                project,
                since_seq,
                until_seq,
                agent,
                branch,
                kind,
                path,
                grep,
                limit,
                digest,
            } => {
                self.journal(
                    &project,
                    journal::JournalArgs {
                        since_seq,
                        until_seq,
                        agent,
                        branch,
                        kind,
                        path,
                        grep,
                        limit,
                        digest,
                    },
                )
                .await
            }
            Request::Channels {
                project,
                all,
                agent,
            } => self.channels(&project, all, agent).await,
            Request::Conversations { project, reader } => self.conversations(project, reader).await,
            Request::History {
                conversation,
                before_seq,
                limit,
            } => self.history(conversation, before_seq, limit),
            Request::Delivery { message } => self.delivery(message),
            Request::Thread {
                message,
                after_seq,
                limit,
            } => self.thread(message, after_seq, limit),
            Request::MarkRead {
                conversation,
                through,
                reader,
            } => self.mark_read(conversation, through, reader),
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// The requests of route 9 ([`Self::handle_healthy`]).
    async fn route_9(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::SearchMessages {
                query,
                project,
                reader,
                before_seq,
                limit,
            } => {
                self.search_messages(query, project, reader, before_seq, limit)
                    .await
            }
            Request::ChannelOpen {
                agent,
                task,
                members,
                name,
                project,
            } => {
                self.channel_open(&agent, task, members, name, project)
                    .await
            }
            Request::ChannelInvite {
                agent,
                channel,
                member,
            } => self.channel_invite(&agent, &channel, &member),
            Request::ChannelClose {
                agent,
                channel,
                resolution,
            } => self.channel_close(&agent, &channel, resolution),
            Request::ChannelPrune {
                project,
                before_secs,
            } => self.channel_prune(&project, before_secs).await,
            Request::ReviewRequest {
                agent,
                channel,
                note,
            } => self.review_request(&agent, &channel, note),
            Request::Review {
                agent,
                channel,
                of,
                verdict,
                note,
            } => self.review(&agent, &channel, of, &verdict, note),
            Request::CodeVerdict {
                agent,
                project,
                branch,
                head,
                from,
                verdict,
                findings,
                findings_stated,
                since,
                note,
            } => {
                self.code_verdict(
                    &agent,
                    project,
                    &branch,
                    &head,
                    from,
                    &verdict,
                    findings,
                    findings_stated,
                    since,
                    note,
                )
                .await
            }
            Request::ReviewGate {
                agent,
                project,
                branch,
                head,
                role,
            } => {
                self.review_gate(agent.as_deref(), project, &branch, &head, role)
                    .await
            }
            Request::SupersedeVerdict {
                agent,
                project,
                verdict,
                reason,
            } => {
                self.supersede_verdict(&agent, project, &verdict, reason)
                    .await
            }
            Request::Verdicts {
                agent,
                project,
                branch,
            } => self.verdicts(agent.as_deref(), project, &branch).await,
            Request::Authorship {
                agent,
                project,
                branch,
                after,
                limit,
            } => {
                self.authorship(agent.as_deref(), project, &branch, after, limit)
                    .await
            }
            Request::RecordGateRun { agent, runner, run } => {
                self.record_gate_run(agent, runner, run).await
            }
            Request::GateRuns {
                agent,
                project,
                branch,
                head,
                limit,
            } => {
                self.gate_runs(agent.as_deref(), project, branch, head, limit)
                    .await
            }
            Request::JournalPrune {
                project,
                before_seq,
                older_than_secs,
            } => {
                self.journal_prune_request(&project, before_seq, older_than_secs)
                    .await
            }
            Request::CheckpointPrune {
                agent,
                older_than_secs,
            } => self.checkpoint_prune(agent.as_deref(), older_than_secs),
            Request::Vacuum { force } => self.vacuum(force),
            Request::Leases { agent, resource } => self.leases(agent.as_deref(), resource).await,
            Request::WebhookDeliveries { webhook, limit } => {
                self.webhook_deliveries(&webhook, limit)
            }
            Request::Subscribe { .. }
            | Request::Events { .. }
            | Request::ResumeEvents { .. }
            | Request::Logs { .. }
            | Request::Attach { .. }
            | Request::AttachInput { .. }
            | Request::AttachResize { .. } => {
                Response::error(ErrorCode::Internal, "streaming request routed as unary")
            }
            // `handle_healthy` sends a request only to the route that names
            // it.
            _ => Response::error(
                ErrorCode::Internal,
                "a request sent to a route that does not answer it",
            ),
        }
    }

    /// Paths changed in more than one physical checkout of a project; with
    /// an agent, only those involving its checkout.
    async fn overlap(
        &self,
        project: &str,
        since_seq: Option<u64>,
        agent: Option<String>,
    ) -> Response {
        let mine: Option<(ProjectId, PathBuf)> = match agent {
            Some(reference) => {
                let id = match self.resolve(&reference) {
                    Ok(id) => id,
                    Err(response) => return *response,
                };
                let found = lock(&self.state).registry.get(&id).and_then(|record| {
                    record
                        .project
                        .as_ref()
                        .map(|p| (p.id(), project::canonical(p.dir())))
                });
                match found {
                    Some(found) => Some(found),
                    None => {
                        return Response::error(ErrorCode::Invalid, "the agent is in no project");
                    }
                }
            }
            None => None,
        };
        let project = if project.is_empty() {
            match &mine {
                Some((project, _)) => project.clone(),
                None => {
                    return Response::error(ErrorCode::Invalid, "name a project or an agent");
                }
            }
        } else {
            match self.resolve_project(project).await {
                Ok(id) => id,
                Err(response) => return *response,
            }
        };
        // Newest first, a page per hold of the lock, so a long ledger never
        // stalls other requests for the whole scan. Rows are append-only,
        // so paging below the oldest seq seen is consistent.
        let mut changes: Vec<Change> = Vec::new();
        let mut before_seq: Option<u64> = None;
        while changes.len() < OVERLAP_SCAN {
            let query = ChangesQuery {
                project: project.clone(),
                since_seq,
                path: None,
                agent: None,
                limit: OVERLAP_PAGE.min(OVERLAP_SCAN - changes.len()),
                after: None,
                before_seq,
            };
            let page = match lock(&self.state).store.changes(&query) {
                Ok(page) => page,
                Err(err) => {
                    return Response::error(
                        ErrorCode::StorageUnavailable,
                        format!("ledger query failed: {err}"),
                    );
                }
            };
            let Some(oldest) = page.first().map(|c| c.seq) else {
                break;
            };
            before_seq = Some(oldest);
            changes.extend(page);
            tokio::task::yield_now().await;
        }
        let mut overlaps = agentdocker_core::overlaps(&changes);
        if let Some((_, checkout)) = mine {
            overlaps.retain(|o| o.parties.iter().any(|p| p.checkout == checkout));
        }
        Response::Overlap { overlaps }
    }

    /// The terminal of a managed agent, when it was given one: the one the
    /// installation in place put there with its control. Cloned under the
    /// state lock and used after it: attaching is I/O and must not block a
    /// coordination request.
    pub fn session(&self, agent: &AgentId) -> Option<supervisor::Session> {
        lock(&self.state)
            .supervised
            .get(agent)
            .and_then(|control| control.session.clone())
    }

    /// Every terminal there is, by agent.
    pub(crate) fn terminals(&self) -> HashMap<AgentId, supervisor::Session> {
        lock(&self.state)
            .supervised
            .iter()
            .filter_map(|(agent, control)| Some((agent.clone(), control.session.clone()?)))
            .collect()
    }

    /// Take the agent's terminal away and leave its control, for a test of
    /// a screen that can no longer be read.
    #[cfg(test)]
    pub(crate) fn take_terminal_for_test(&self, agent: &AgentId) -> Option<supervisor::Session> {
        lock(&self.state)
            .supervised
            .get_mut(agent)
            .and_then(|control| control.session.take())
    }

    /// Give it back.
    #[cfg(test)]
    pub(crate) fn put_terminal_for_test(&self, agent: &AgentId, session: supervisor::Session) {
        if let Some(control) = lock(&self.state).supervised.get_mut(agent) {
            control.session = Some(session);
        }
    }

    pub fn owner_mode(&self) -> supervisor::OwnerMode {
        self.owner_mode.clone()
    }

    /// The restricted endpoint is serving on `socket`.
    pub fn restricted_listening(&self, socket: PathBuf) {
        *lock(&self.restricted) = RestrictedEndpoint::On(socket.clone());
        self.emit(EventKind::RestrictedEndpointListening { socket });
    }

    /// The restricted endpoint could not be served; grants are refused
    /// from here on and the host socket carries on.
    pub fn restricted_unavailable(&self, reason: String) {
        *lock(&self.restricted) = RestrictedEndpoint::Off(reason.clone());
        self.emit(EventKind::RestrictedEndpointUnavailable { reason });
    }

    pub fn restricted(&self) -> RestrictedEndpoint {
        lock(&self.restricted).clone()
    }

    /// The answer to `ping`. Whether storage has failed and the authority
    /// said are one observation under one hold of the state, so a `pong`
    /// never says `storage_failed`: a failure latched since `handle` looked
    /// is answered here with the same refusal. The hold ends before the
    /// helpers below, which take their own locks.
    fn ping(&self) -> Response {
        let authority = {
            let state = lock(&self.state);
            if let Some(refusal) = state.storage_refusal(true) {
                return refusal;
            }
            state.authority()
        };
        Response::Pong {
            starting: false,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            uptime_secs: self.started.elapsed().as_secs(),
            restricted: match self.restricted() {
                RestrictedEndpoint::On(socket) => Some(socket),
                _ => None,
            },
            pid: Some(std::process::id()),
            executable: agentdocker_host::procinfo::executable_path().ok(),
            experimental: Some(crate::config::experimental(&self.home)),
            judge: Some(self.judge_status()),
            features: agentdocker_core::protocol::FEATURES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            authority: Some(authority),
        }
    }

    /// The project containing `workdir`, fingerprinted from the cache or by
    /// `git`. With `record`, a repository seen for the first time is cached,
    /// persisted, and announced; without it (resolving a `ps --project
    /// <path>` selector) nothing is written.
    async fn project_for(&self, workdir: Option<PathBuf>, record: bool) -> Option<ProjectRef> {
        let workdir = workdir?;
        let mut project = tokio::task::spawn_blocking(move || project::discover(&workdir))
            .await
            .ok()?;
        if project.source != ProjectSource::Git {
            return Some(project);
        }
        if let Some(cached) = lock(&self.state).projects.get(&project.root).cloned() {
            project.fingerprint = cached;
            return Some(project);
        }
        let root = project.root.clone();
        let fingerprint =
            tokio::task::spawn_blocking(move || project::fingerprint(&root, FINGERPRINT_TIMEOUT))
                .await
                .ok()
                .flatten();
        if !record {
            project.fingerprint = fingerprint;
            return Some(project);
        }
        // Two registrations can race to fingerprint one repository; the
        // first to cache wins so every agent in it gets the same id.
        let mut state = lock(&self.state);
        let fresh = match state.projects.entry(project.root.clone()) {
            Entry::Occupied(entry) => {
                project.fingerprint = entry.get().clone();
                false
            }
            Entry::Vacant(entry) => {
                entry.insert(fingerprint.clone());
                project.fingerprint = fingerprint;
                true
            }
        };
        if fresh {
            match &project.fingerprint {
                Some(fingerprint) => {
                    let _ = state.persist("project", |store| {
                        store.upsert_project(&project.root, fingerprint)
                    });
                }
                None => warn!(
                    root = %project.root.display(),
                    "repository has no usable fingerprint (git missing, no commits, or timed out); grouping by path"
                ),
            }
            info!(project = %project.id().short(), root = %project.root.display(), "project discovered");
            state.emit(EventKind::ProjectDiscovered {
                project: ProjectRef {
                    worktree: None,
                    ..project.clone()
                },
            });
        }
        Some(project)
    }

    /// A project as a client names it: an absolute path inside it, or an id
    /// (any unique prefix) of a project some agent works in.
    async fn resolve_project(&self, selector: &str) -> Result<ProjectId, Box<Response>> {
        self.resolve_project_ref(selector).await.map(|(id, _)| id)
    }

    /// [`Self::resolve_project`], with the project as found from the path
    /// when the selector is one.
    pub(super) async fn resolve_project_ref(
        &self,
        selector: &str,
    ) -> Result<(ProjectId, Option<ProjectRef>), Box<Response>> {
        if Path::new(selector).is_absolute() {
            return match self.project_for(Some(PathBuf::from(selector)), false).await {
                Some(project) => Ok((project.id(), Some(project))),
                None => Err(Box::new(Response::error(
                    ErrorCode::Internal,
                    "project lookup failed",
                ))),
            };
        }
        lock(&self.state)
            .registry
            .resolve_project(selector)
            .map(|id| (id, None))
            .map_err(|err| Box::new(registry_error(err)))
    }

    async fn list(
        &self,
        all: bool,
        project: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> Response {
        let project = match project {
            None => None,
            Some(selector) => match self.resolve_project(&selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
        };
        let state = lock(&self.state);
        let mut agents = state.registry.matching(all, project.as_ref(), &labels);
        for agent in &mut agents {
            state.show_controller_warning(agent);
        }
        let ids: HashSet<_> = agents.iter().map(|agent| &agent.id).collect();
        let aliases = state
            .registry
            .aliases()
            .iter()
            .filter(|(_, canonical)| ids.contains(canonical))
            .map(|(old, canonical)| (old.clone(), canonical.clone()))
            .collect();
        drop(state);
        for agent in &mut agents {
            refresh_lost_owner(agent);
        }
        Response::Agents { agents, aliases }
    }

    async fn send(&self, args: SendArgs) -> Response {
        let SendArgs {
            from,
            to,
            kind,
            payload,
            reply_to,
            links,
            idempotency_key,
        } = args;
        let to = to.as_str();
        if let Err(reason) = agentdocker_core::link::check(&links) {
            return Response::error(ErrorCode::Invalid, reason);
        }
        if let Some(key) = &idempotency_key
            && let Err(reason) = agentdocker_core::idempotency::check_key(key)
        {
            return Response::error(ErrorCode::Invalid, reason);
        }
        if pause::reserved_message_kind(&kind) {
            return Response::error(
                ErrorCode::Forbidden,
                "pause and resume notices require a project lifecycle request",
            );
        }
        // A repeat of a keyed send is answered as the first was before its
        // destination is resolved again: since the first, the recipient may
        // have been renamed or removed, a prefix grown ambiguous or a
        // project's scope changed, and the message is queued all the same.
        // The look-ups under the locks that publish, below, catch a repeat
        // racing its first.
        let replayed = lock(&self.state).replayed_send(&from, idempotency_key.as_deref());
        if let Some(answer) = replayed {
            return answer;
        }
        // What the project does with a remote sender's word, decided
        // before anything is routed: refused here, or held whole once the
        // destination is known. A held word to a role goes to the role's
        // holder rather than its room, as an `ask` to a role does.
        let inbound = match self.inbound_ruling(&from, to).await {
            Ok(ruling) => ruling,
            Err(response) => return *response,
        };
        // An agent's word to a role goes to that role's room in its project.
        if inbound.is_none()
            && let Some(role) = to.strip_prefix(agentdocker_core::agent::ROLE_PREFIX)
        {
            let mut state = lock(&self.state);
            if let Some(answer) = state.replayed_send(&from, idempotency_key.as_deref()) {
                return answer;
            }
            if let Some(response) = state.send_to_role(
                &from,
                role,
                kind.clone(),
                payload.clone(),
                reply_to.clone(),
                links.clone(),
            ) {
                state.keep_keyed_send(&from, idempotency_key, &response);
                return response;
            }
        }
        let (from, to) = match self.endpoints(from, to).await {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
        let mut state = lock(&self.state);
        // The look-up and the publication happen under one lock: two
        // retries racing each other cannot both miss.
        if let Some(answer) = state.replayed_send(&from, idempotency_key.as_deref()) {
            return answer;
        }
        // `agentd` and a bare `user` speak without a record, and a rule
        // has nothing to match them against; the daemon's own notices
        // are not the thing a policy is for.
        let sender = AgentId::from(from.as_str());
        if state.registry.get(&sender).is_some() {
            let action = format!("send:{to}");
            let ruling = state.permits(&sender, &action);
            if !ruling.is_allowed() {
                return state.refuse(&sender, &action, ruling);
            }
            // A role's room by its channel id is that role: a rule on
            // `send:role:<role>` governs both spellings.
            if let Destination::Channel(channel) = &to
                && let Some(role) = state.room_role(channel)
            {
                let action = format!("send:role:{role}");
                let ruling = state.permits(&sender, &action);
                if !ruling.is_allowed() {
                    return state.refuse(&sender, &action, ruling);
                }
            }
        }
        let mut envelope = Envelope::new(from.clone(), to, kind, payload, reply_to, Utc::now());
        envelope.links = links;
        // A held send is remembered as a sent one is: its message and
        // card are kept, so a retry must not hold a second copy.
        let response = match inbound {
            Some(ruling) => state.hold_message(envelope, ruling),
            None => state.publish(envelope),
        };
        state.keep_keyed_send(&from, idempotency_key, &response);
        response
    }

    /// Turn a sender name and a destination shorthand into what the bus
    /// routes on. `ask` needs the resolved pair as well as the send, so
    /// that it can record who is waiting for the answer.
    async fn endpoints(
        &self,
        from: String,
        to: &str,
    ) -> Result<(String, Destination), Box<Response>> {
        let sender = match lock(&self.state).registry.resolve(&from) {
            Ok(id) => Some(id),
            // An unregistered sender is allowed: `agentd` and a bare
            // `user` both speak without a record of their own.
            Err(RegistryError::NotFound(_)) => None,
            Err(err) => return Err(Box::new(registry_error(err))),
        };
        let from = sender.as_ref().map_or(from, ToString::to_string);
        let to = match Destination::parse(to) {
            Destination::Agent(reference) => Destination::Agent(
                lock(&self.state).resolve_from(sender.as_ref(), reference.as_str())?,
            ),
            Destination::Project(selector) => {
                Destination::Project(self.resolve_project(selector.as_str()).await?)
            }
            other => other,
        };
        let to = lock(&self.state).within_project(sender.as_ref(), to)?;
        Ok((from, to))
    }

    /// Open a live subscription. Returns the filter plus the raw receiver so
    /// the caller can `select!` on the receiver without borrowing the filter.
    /// The inbox backlog and the kept topic messages to replay are read
    /// under the same lock the bus receiver is taken under, and every
    /// publication commits and goes out under it too: a message is in the
    /// replay or on the receiver, never both and never neither.
    pub fn subscribe(
        self: &Arc<Self>,
        agent: Option<&str>,
        topics: Vec<String>,
        after_seq: Option<u64>,
    ) -> Result<(Subscription, broadcast::Receiver<Posted>), Box<Response>> {
        let mut state = lock(&self.state);
        let agent = agent
            .map(|reference| state.resolve(reference))
            .transpose()?;
        let record = agent.as_ref().and_then(|id| state.registry.get(id));
        let project = record.and_then(|a| a.project.as_ref().map(ProjectRef::id));
        let scope = agentdocker_core::topic::scope(record);
        if let Some(id) = &agent {
            state.input_consumer(id.as_str(), false)?;
        }
        let replay = state.topic_replay(&topics, scope.as_ref(), agent.as_ref(), after_seq)?;
        let receiver = state.bus.subscribe();
        let backlog = match &agent {
            Some(id) => {
                let backlog = state.read_inbox(id, false)?;
                *state.live_subscribers.entry(id.clone()).or_default() += 1;
                backlog
            }
            None => Vec::new(),
        };
        let seen = backlog
            .iter()
            .chain(replay.messages.iter().map(|(_, message)| message))
            .map(|m| m.id.clone())
            .collect();
        Ok((
            Subscription {
                daemon: self.clone(),
                agent,
                project,
                scope,
                topics,
                backlog,
                replay,
                seen,
            },
            receiver,
        ))
    }
}

/// The strength to signal with after a stop was committed on `agent`: the
/// strongest asked of its run, which is at least this request's.
fn stop_force(agent: &AgentRecord, asked: bool) -> bool {
    asked || agent.stop_intent.is_some_and(StopIntent::force)
}

/// On whose account an agent is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stopper {
    /// A person or an agent asked it of this run. The strength is kept
    /// on the record ([`AgentRecord::ask_stop`]) and the stop is owed
    /// until it is delivered, across daemons.
    Asked,
    /// The daemon, as it shuts down. Marked on the run and owed by this
    /// daemon alone: the next one takes a surviving owner back and lets
    /// it run, and brings back what was to be restored.
    #[cfg(any(test, not(unix)))]
    Shutdown,
}

impl State {
    /// Commit the stop record and event before publishing or signaling a process.
    fn commit_stop(
        &mut self,
        mut agent: AgentRecord,
        force: bool,
        by: Stopper,
    ) -> Result<AgentRecord, Box<Response>> {
        let now = Utc::now();
        // `stopping`, and the stop marked on this run, in the record the
        // `agent_stopping` event is committed with: once it has exited,
        // whatever it exited with, its record still says a stop was asked.
        // One that was asked for is kept with its strength until then,
        // for whatever has to send it again.
        match by {
            Stopper::Asked => agent.ask_stop(StopIntent::of(force)),
            #[cfg(any(test, not(unix)))]
            Stopper::Shutdown => agent.mark_stopping(),
        }
        agent.last_seen = now;
        let event = Event::new(
            EventKind::AgentStopping {
                agent: agent.id.clone(),
                force,
            },
            now,
        );
        let committed = self.transition(
            "stop intent",
            event,
            |store, event| store.agent_transition(&agent, event),
            |state| {
                *state
                    .registry
                    .get_mut(&agent.id)
                    .expect("stop identity retained") = agent.clone();
            },
        );
        if committed != Persisted::Committed {
            return Err(Box::new(self.write_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "stop intent was not committed",
                )
            })));
        }
        Ok(agent)
    }

    /// Execute a store operation as part of the current ordered transition.
    /// A store write, answered `None` while fenced (and noted as skipped)
    /// or once storage has failed; callers leave memory as it was then.
    fn store_op<T>(
        &mut self,
        what: &str,
        op: impl FnOnce(&Store) -> anyhow::Result<T>,
    ) -> Option<T> {
        if self.storage_error.is_some() {
            return None;
        }
        if self.fenced() {
            debug!(%what, "store operation skipped: coordination is being transferred");
            self.skipped_write = true;
            return None;
        }
        self.store_read(what, op)
    }

    /// [`State::store_read`] for a request: what it read, or the answer a
    /// failed read latched, `storage_unavailable` like every store failure.
    fn read_store<T>(
        &mut self,
        what: &str,
        op: impl FnOnce(&Store) -> anyhow::Result<T>,
    ) -> Result<T, Box<Response>> {
        self.store_read(what, op).ok_or_else(|| {
            Box::new(self.storage_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    format!("{what} could not be read"),
                )
            }))
        })
    }

    /// A store read: served through a fence, since a transfer stops
    /// writes and nothing else, and refused only once storage has failed.
    fn store_read<T>(
        &mut self,
        what: &str,
        op: impl FnOnce(&Store) -> anyhow::Result<T>,
    ) -> Option<T> {
        self.store_read_with_hooks(what, |store| op(store))
    }

    /// Bounded reads need exclusive access to install and remove SQLite's
    /// progress handler. The same read fence and error handling apply.
    fn store_read_with_hooks<T>(
        &mut self,
        what: &str,
        op: impl FnOnce(&mut Store) -> anyhow::Result<T>,
    ) -> Option<T> {
        if self.storage_error.is_some() {
            return None;
        }
        let started = state_timing_start();
        let result = op(&mut self.store);
        state_timing_finish(what, started);
        match result {
            Ok(value) => Some(value),
            Err(err) => {
                error!(%what, %err, "store operation failed");
                self.storage_error = Some(format!("{what}: {err}"));
                None
            }
        }
    }
    fn attribute(&self, path: &Path) -> Attribution {
        let key = ResourceKey::new(format!("path:{}", path.display()));
        let leases = &self.leases;
        let mut overlapping: Vec<&Lease> = leases
            .all()
            .into_iter()
            .filter(|l| {
                l.mode == LeaseMode::Exclusive
                    && !l.is_expired(Utc::now())
                    && l.resource.overlaps(&key)
            })
            .collect();
        overlapping.sort_by_key(|l| (l.mode != LeaseMode::Exclusive, l.acquired_at));
        match overlapping.first() {
            Some(lease) => Attribution::Agent {
                agent: lease.holder.clone(),
                lease: lease.id.clone(),
                note: lease.note.clone(),
            },
            None => Attribution::External,
        }
    }
    /// Whether writes are fenced off because a transfer is in flight.
    fn fenced(&self) -> bool {
        !matches!(self.coordination, Coordination::Serving)
    }

    /// What `restarts` answers: one agent's outlook, or every agent's,
    /// live ones too, each with the run it was read against, in one hold.
    fn restarts(&mut self, agent: Option<&str>) -> Response {
        let ids: Vec<AgentId> = match agent {
            Some(reference) => match self.resolve(reference) {
                Ok(id) => vec![id],
                Err(response) => return *response,
            },
            None => self
                .registry
                .all()
                .map(|record| record.id.clone())
                .collect(),
        };
        let outlooks = ids
            .into_iter()
            .filter_map(|id| {
                let run = agentdocker_core::restart::RunEvidence::of(self.registry.get(&id)?);
                let view = self.restart_view(&id);
                Some((id, agentdocker_core::restart::Outlook { run, view }))
            })
            .collect();
        Response::Restarts { outlooks }
    }

    /// Where an ended agent's restart stands, as this hold sees it: its
    /// record, the scheduler's phase for it and the fence, read together.
    pub(crate) fn restart_view(
        &self,
        id: &AgentId,
    ) -> Option<agentdocker_core::restart::RestartView> {
        let record = self.registry.get(id)?;
        agentdocker_core::restart::view(
            record,
            self.pending_restarts.get(id).copied(),
            self.fenced(),
        )
    }

    /// Say where its restart stands now, live only, in the hold that moved
    /// it, so the order a reader sees is the order the scheduler moved in.
    pub(crate) fn publish_restart(&self, id: &AgentId) {
        let _ = self.events.send(Event::new(
            EventKind::AgentRestartChanged {
                agent: id.clone(),
                view: self.restart_view(id),
                run: self
                    .registry
                    .get(id)
                    .map(agentdocker_core::restart::RunEvidence::of),
            },
            Utc::now(),
        ));
    }

    /// [`State::publish_restart`] for every scheduled restart: the fence
    /// moved under all of them.
    fn publish_pending_restarts(&self) {
        let mut pending: Vec<_> = self.pending_restarts.keys().cloned().collect();
        pending.sort();
        for id in &pending {
            self.publish_restart(id);
        }
    }

    /// The answer a mutating request gets while fenced.
    fn transferring(&self) -> Option<Response> {
        self.fenced().then(|| {
            Response::error(
                ErrorCode::Transferring,
                "the daemon is handing coordination to its successor; nothing was applied, retry against the daemon that answers next",
            )
        })
    }

    /// Stop writing and record the offer durably: the last write this
    /// process makes until the offer settles. Refused while a storage
    /// failure is latched (nothing here is trustworthy to hand over) or
    /// while another offer is open.
    fn offer_transfer(&mut self, successor_pid: u32) -> Result<Transfer, Box<Response>> {
        if let Some(error) = self.preparing_stop() {
            return Err(Box::new(error));
        }
        if let Some(error) = self.write_failure() {
            return Err(Box::new(error));
        }
        if self.fenced() {
            return Err(Box::new(Response::error(
                ErrorCode::Conflict,
                "a coordination transfer is already in flight",
            )));
        }
        if self.in_flight > 0 {
            // A mutation admitted before this offer is still executing and
            // may still write; the offer's last write must follow it.
            return Err(Box::new(Response::error(
                ErrorCode::Backpressure,
                format!(
                    "{} mutating request(s) still executing; offer again once they finish",
                    self.in_flight
                ),
            )));
        }
        let transfer = Transfer {
            id: AgentId::generate().to_string(),
            predecessor_pid: std::process::id(),
            successor_pid: Some(successor_pid),
            state: TransferState::Offered,
            offered_at: Utc::now(),
            settled_at: None,
        };
        let mut event = Event::new(
            EventKind::DaemonTransferOffered {
                transfer: transfer.id.clone(),
                successor_pid,
            },
            transfer.offered_at,
        );
        event.seq = self.next_seq;
        let offered = self.store_op("transfer offer", |store| {
            store.offer_transfer(&transfer, &event)
        });
        match offered {
            Some(true) => {
                self.next_seq += 1;
                let _ = self.events.send(event);
                self.coordination = Coordination::Quiescing {
                    transfer: transfer.id.clone(),
                    offered: true,
                };
                // Every scheduled restart now waits on the fence: said in
                // this hold, from the state just set.
                self.publish_pending_restarts();
                info!(transfer = %transfer.id, successor_pid, "coordination offered; writes fenced");
                Ok(transfer)
            }
            Some(false) => Err(Box::new(Response::error(
                ErrorCode::Conflict,
                "another coordination transfer is still offered in the database",
            ))),
            None => Err(Box::new(self.write_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "cannot record the offer")
            }))),
        }
    }

    /// Name the successor once it exists. The offer was made under this
    /// process's own pid as a placeholder; the row is rewritten with the
    /// successor's, still `Offered`, so only that process can accept.
    #[cfg_attr(windows, allow(dead_code))] // only a Unix handover names a successor
    fn readdress_offer(&mut self, transfer: &str, successor_pid: u32) -> bool {
        let Coordination::Quiescing {
            transfer: current, ..
        } = &self.coordination
        else {
            return false;
        };
        if current != transfer {
            return false;
        }
        let mut event = Event::new(
            EventKind::DaemonTransferReaddressed {
                transfer: transfer.to_owned(),
                successor_pid,
            },
            Utc::now(),
        );
        event.seq = self.next_seq;
        match self
            .store
            .readdress_transfer(transfer, successor_pid, &event)
        {
            Ok(true) => {
                self.next_seq += 1;
                let _ = self.events.send(event);
                self.owner_successor = agentdocker_host::procinfo::start_time(successor_pid)
                    .map(|born| (successor_pid, born));
                true
            }
            Ok(false) => false,
            Err(err) => {
                error!(%err, "cannot readdress the transfer offer");
                false
            }
        }
    }

    /// Take authority back: abort the offer if it is still ours to abort.
    /// Returns whether writing resumed. If the successor accepted first,
    /// this process must leave: it says so and stays fenced.
    fn abort_transfer(&mut self, reason: &str) -> bool {
        // The successor reaches no owner from here on, whether or not the
        // abort below is recorded.
        self.owner_successor = None;
        let Coordination::Quiescing { transfer, .. } = self.coordination.clone() else {
            return !self.fenced();
        };
        // Written past the fence on purpose: settling is the one write a
        // fenced coordinator may make, and only as a compare-and-set.
        let now = Utc::now();
        let mut event = Event::new(
            EventKind::DaemonTransferAborted {
                transfer: transfer.clone(),
                reason: reason.to_owned(),
            },
            now,
        );
        event.seq = self.next_seq;
        let settled =
            self.store
                .settle_transfer(&transfer, None, TransferState::Aborted, now, &event);
        match settled {
            Ok(true) => {
                self.coordination = Coordination::Serving;
                self.skipped_write = false;
                self.next_seq += 1;
                let _ = self.events.send(event);
                // From the state that results: the fence has lifted.
                self.publish_pending_restarts();
                warn!(%transfer, reason, "coordination transfer aborted; writing resumed");
                true
            }
            Ok(false) => {
                // Not ours to abort any more: the successor accepted.
                self.coordination = Coordination::Transferred { transfer };
                false
            }
            Err(err) => {
                error!(%err, "cannot settle the transfer; staying fenced");
                false
            }
        }
    }

    /// What the store says about the offer, read past the fence: the
    /// predecessor's way to learn that a silent successor did accept.
    fn transfer_state(&self) -> Option<Transfer> {
        self.store.transfer().ok().flatten()
    }

    /// Storage has failed for good: nothing may be served from this
    /// projection, reads included, until a restart reloads durable state.
    fn storage_failure(&self) -> Option<Response> {
        self.storage_error.as_ref().map(|error| {
            Response::error(
                ErrorCode::StorageUnavailable,
                format!("storage failed ({error}); coordination disabled until daemon restart"),
            )
        })
    }

    /// [`State::storage_failure`] as `request` gets it: a `ping`'s
    /// refusal alone carries details naming the failure as this daemon's
    /// authority, with its process and version, so a reader can tell a
    /// daemon that answers with failed storage from none at all. The
    /// refusal itself, its code and message, is every request's.
    fn storage_refusal(&self, ping: bool) -> Option<Response> {
        let mut refusal = self.storage_failure()?;
        if ping && let Response::Error { details, .. } = &mut refusal {
            *details = Some(json!({
                "authority": agentdocker_core::protocol::DaemonAuthority::StorageFailed,
                "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"),
            }));
        }
        Some(refusal)
    }

    /// Whether this process may write coordination state, read from its
    /// memory alone. A latched storage failure comes first, as it does for
    /// every request.
    fn authority(&self) -> agentdocker_core::protocol::DaemonAuthority {
        use agentdocker_core::protocol::DaemonAuthority;
        if self.storage_error.is_some() {
            return DaemonAuthority::StorageFailed;
        }
        match self.coordination {
            Coordination::Serving => DaemonAuthority::Serving,
            Coordination::Quiescing { offered: true, .. } => DaemonAuthority::Offering,
            Coordination::Quiescing { offered: false, .. } => DaemonAuthority::Candidate,
            Coordination::Transferred { .. } => DaemonAuthority::Transferred,
        }
    }

    /// Did the last write land? A storage failure, or a write the fence
    /// skipped: whatever the caller was about to apply in memory must not
    /// be, and the client must retry later. A skip is not the reads'
    /// concern: they keep being served from the projection the skip left
    /// as it was.
    fn write_failure(&self) -> Option<Response> {
        if let Some(error) = self.storage_failure() {
            return Some(error);
        }
        if self.skipped_write {
            return self.transferring();
        }
        None
    }

    /// Write, and say what happened. Callers move memory and publish only
    /// on `Committed`; a `Skipped` write (fenced) is not a failure and not
    /// a success, and the caller must leave memory as it was.
    fn persist(
        &mut self,
        what: &str,
        write: impl FnOnce(&Store) -> anyhow::Result<()>,
    ) -> Persisted {
        if self.storage_error.is_some() {
            return Persisted::Failed;
        }
        if self.fenced() {
            // Not an error: the caller's request was refused before it got
            // here, and a tick writer simply skips its turn. Nothing lands,
            // and `write_failure()` says so until a write does.
            debug!(%what, "write skipped: coordination is being transferred");
            self.skipped_write = true;
            return Persisted::Skipped;
        }
        if let Err(err) = write(&self.store) {
            error!(%what, %err, "storage failed; disabling coordination until restart");
            self.storage_error = Some(format!("{what}: {err}"));
            return Persisted::Failed;
        }
        self.skipped_write = false;
        Persisted::Committed
    }

    /// One durable transition, the way every state change is made: the
    /// events take the next sequence numbers, `write` commits them with
    /// the data they describe in one store transaction, and only on commit
    /// does `apply` change memory and the events go out, in that order. A
    /// write the fence skipped or the store refused leaves memory as it
    /// was, and `write_failure()` says so. `write` may hand `apply` what
    /// it computed, so nothing is computed twice.
    fn commit<T>(
        &mut self,
        what: &str,
        mut events: Vec<Event>,
        write: impl FnOnce(&Store, &[Event]) -> anyhow::Result<T>,
        apply: impl FnOnce(&mut Self, &[Event], T),
    ) -> Persisted {
        for (index, event) in events.iter_mut().enumerate() {
            event.seq = self.next_seq + index as u64;
        }
        let mut written = None;
        let committed = self.persist(what, |store| {
            written = Some(write(store, &events)?);
            Ok(())
        });
        if committed == Persisted::Committed
            && let Some(written) = written
        {
            self.next_seq += events.len() as u64;
            apply(self, &events, written);
            for event in events {
                let _ = self.events.send(event);
            }
            // Whatever changed may have changed what an agent is up to;
            // said once, only where it did, and not for this saying.
            self.refresh_statuses(Utc::now());
        }
        committed
    }

    /// [`State::commit`] for the common transition: one event, a write
    /// that returns nothing, and the memory change that follows it.
    fn transition(
        &mut self,
        what: &str,
        event: Event,
        write: impl FnOnce(&Store, &Event) -> anyhow::Result<()>,
        apply: impl FnOnce(&mut Self),
    ) -> Persisted {
        self.commit(
            what,
            vec![event],
            |store, events| write(store, &events[0]),
            |state, _, ()| apply(state),
        )
    }

    /// [`State::commit`] for a store that composes the events itself from
    /// the first sequence number it is given, when only it knows what
    /// changed: how many archive rows a prune removed, which samples a scan
    /// accounted. The events it returns are published on commit, in order,
    /// and the sequence advances by their count.
    fn commit_produced<T>(
        &mut self,
        what: &str,
        write: impl FnOnce(&Store, u64) -> anyhow::Result<(Vec<Event>, T)>,
        apply: impl FnOnce(&mut Self, &[Event], T),
    ) -> Persisted {
        let first = self.next_seq;
        let mut produced = None;
        let committed = self.persist(what, |store| {
            produced = Some(write(store, first)?);
            Ok(())
        });
        if committed == Persisted::Committed
            && let Some((events, written)) = produced
        {
            self.next_seq += events.len() as u64;
            apply(self, &events, written);
            for event in events {
                let _ = self.events.send(event);
            }
            // Whatever changed may have changed what an agent is up to;
            // said once, only where it did, and not for this saying.
            self.refresh_statuses(Utc::now());
        }
        committed
    }

    pub fn emit(&mut self, kind: EventKind) {
        let _ = self.transition(
            "event",
            Event::new(kind, Utc::now()),
            |store, event| store.append_event(event),
            |_| {},
        );
    }

    /// `dirs` are the project's checkouts, as git listed them just now: a
    /// checkout no longer among them is no longer read.
    pub(crate) fn list_checkouts(&mut self, project: &ProjectId, dirs: Vec<PathBuf>) {
        self.checkout_reads
            .retain(|dir, (owner, _)| owner != project || dirs.contains(dir));
        self.project_checkouts.insert(project.clone(), dirs);
    }

    /// A project's checkouts: those git lists for it, and the checkout of
    /// each of its live agents, once each.
    pub(crate) fn project_checkout_dirs(&self, project: &ProjectId) -> Vec<PathBuf> {
        let mut dirs = self
            .project_checkouts
            .get(project)
            .cloned()
            .unwrap_or_default();
        for dir in self
            .registry
            .live()
            .filter_map(|a| a.project.as_ref())
            .filter(|p| &p.id() == project)
            .map(|p| p.dir().to_path_buf())
        {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    pub fn resolve(&mut self, reference: &str) -> Result<AgentId, Box<Response>> {
        if let Some(error) = self.storage_failure() {
            return Err(Box::new(error));
        }
        self.registry
            .resolve(reference)
            .map_err(|err| Box::new(registry_error(err)))
    }

    /// Resolve a reference as `from` would: `role:<name>` is the one live
    /// holder in the sender's project when the sender works in one, so
    /// "the reviewer" means this project's reviewer; anything else, and
    /// a sender without a project, resolves as [`State::resolve`] does.
    pub fn resolve_from(
        &mut self,
        from: Option<&AgentId>,
        reference: &str,
    ) -> Result<AgentId, Box<Response>> {
        let project = from
            .and_then(|from| self.registry.get(from))
            .and_then(|record| record.project.as_ref())
            .map(agentdocker_core::ProjectRef::id);
        match (
            reference.strip_prefix(agentdocker_core::agent::ROLE_PREFIX),
            project,
        ) {
            (Some(role), Some(project)) => {
                if let Some(error) = self.storage_failure() {
                    return Err(Box::new(error));
                }
                self.registry
                    .resolve_role(role, Some(&project))
                    .map_err(|err| Box::new(registry_error(err)))
            }
            _ => self.resolve(reference),
        }
    }

    /// Keep an agent's word inside the project it works in. The person,
    /// and a sender with no record such as `agentd`, may address anyone;
    /// an agent in a project reaches that project's agents, its channels
    /// and the person, and its `all` is said to its own project. Without
    /// this, `all` and a name found in another repository carried one
    /// project's messages into every other project's terminals.
    pub fn within_project(
        &self,
        sender: Option<&AgentId>,
        to: Destination,
    ) -> Result<Destination, Box<Response>> {
        let Some(record) = sender.and_then(|id| self.registry.get(id)) else {
            return Ok(to);
        };
        if humans::is_human(record) {
            return Ok(to);
        }
        let Some(own) = record.project.as_ref().map(ProjectRef::id) else {
            return Ok(to);
        };
        let refuse = |what: String| {
            Box::new(Response::error(
                ErrorCode::Forbidden,
                format!(
                    "{what}: an agent reaches only its own project and the person; \
                     ask the person to pass it on"
                ),
            ))
        };
        match to {
            Destination::Broadcast => Ok(Destination::Project(own)),
            Destination::Project(project) if project != own => {
                Err(refuse("that is another project".to_owned()))
            }
            // An agent in no project is in nobody's way, and reachable.
            Destination::Agent(id) => match self.registry.get(&id) {
                Some(target) if !humans::is_human(target) => match &target.project {
                    Some(project) if project.id() != own => Err(refuse(format!(
                        "{} works in project `{}`",
                        target.spec.name,
                        project.name()
                    ))),
                    _ => Ok(Destination::Agent(id)),
                },
                _ => Ok(Destination::Agent(id)),
            },
            Destination::Channel(id)
                if self
                    .channels
                    .get(&id)
                    .is_some_and(|channel| channel.project != own) =>
            {
                Err(refuse(format!("channel {id} belongs to another project")))
            }
            other => Ok(other),
        }
    }

    /// Give `reference` one role in place of whatever it held, or take its
    /// roles away. A role is one word
    /// ([`agentdocker_core::agent::check_role`]), kept in the `role` label
    /// on a live record and said as `role_set`; the same role again is
    /// nothing. Several live agents may hold one role; `role_assign` gives
    /// several to one agent.
    pub(super) fn set_role(
        &mut self,
        reference: &str,
        role: Option<String>,
        now: DateTime<Utc>,
    ) -> Response {
        if let Some(role) = &role
            && let Err(reason) = agentdocker_core::agent::check_role(role)
        {
            return Response::error(ErrorCode::Invalid, reason);
        }
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        if !self
            .registry
            .get(&id)
            .expect("resolved agent")
            .status
            .is_live()
        {
            return Response::error(ErrorCode::Invalid, "a finished agent has no role");
        }
        // One role in place of whatever it held, or none.
        match self.write_roles(&id, role, now) {
            Ok(record) => Response::Agent { agent: record },
            Err(response) => *response,
        }
    }

    /// Give a live agent the name a person chose
    /// ([`agentdocker_core::agent::check_name`]): unique among live agents,
    /// said as `agent_renamed`, the generated-name label dropped so the name
    /// reads as chosen. The same name again is nothing; the id, and every
    /// reference by id, is untouched.
    pub(super) fn rename(&mut self, reference: &str, name: String, now: DateTime<Utc>) -> Response {
        if let Err(reason) = agentdocker_core::agent::check_name(&name) {
            return Response::error(ErrorCode::Invalid, reason);
        }
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        let mut record = self.registry.get(&id).expect("resolved agent").clone();
        if !record.status.is_live() {
            return Response::error(ErrorCode::Invalid, "a finished agent keeps its name");
        }
        if record.spec.name == name && !record.name_is_generated() {
            return Response::Agent { agent: record };
        }
        if self
            .registry
            .live()
            .any(|other| other.id != id && other.spec.name == name)
        {
            return Response::error(
                ErrorCode::NameTaken,
                format!("an agent named `{name}` is already live; pick another name"),
            );
        }
        agentdocker_core::agent::LaunchName {
            base: name,
            generated: false,
        }
        .apply(&mut record.spec);
        self.record_rename(record, now)
    }

    fn record_rename(&mut self, record: AgentRecord, now: DateTime<Utc>) -> Response {
        let id = record.id.clone();
        let name = record.spec.name.clone();
        let event = agentdocker_core::Event::new(
            EventKind::AgentRenamed {
                agent: id.clone(),
                project: record
                    .project
                    .as_ref()
                    .map(agentdocker_core::ProjectRef::id),
                name,
            },
            now,
        );
        let _ = self.transition(
            "rename",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(&id).expect("resolved agent") = record.clone();
            },
        );
        self.write_failure()
            .unwrap_or(Response::Agent { agent: record })
    }

    pub fn is_live(&self, id: &AgentId) -> bool {
        self.registry.get(id).is_some_and(|a| a.status.is_live())
    }

    fn report(&mut self, reference: &str, vcs: Option<VcsState>) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        self.touch(&id);
        if let Some(vcs) = vcs {
            self.apply_vcs(&id, vcs);
        }
        Response::Ok
    }

    fn apply_vcs(&mut self, id: &AgentId, vcs: VcsState) {
        if !self.registry.get(id).is_some_and(|a| {
            a.status.is_live()
                && a.vcs
                    .as_ref()
                    .is_none_or(|old| old.updated_at <= vcs.updated_at)
        }) {
            return;
        }
        // Disk first, memory on commit: a write skipped by a fence or
        // failed leaves the old checkout in memory, so the change is
        // noticed again rather than lost.
        let Some(current) = self.registry.get(id).cloned() else {
            return;
        };
        let changed = !current.vcs.as_ref().is_some_and(|old| old.same_as(&vcs));
        if !changed {
            let _ = self.registry.set_vcs(id, vcs);
            return;
        }
        let mut record = current;
        record.vcs = Some(vcs.clone());
        info!(agent = %id.short(), checkout = %vcs.describe(), "checkout moved");
        if self.persist("agent", |store| store.upsert_agent(&record)) == Persisted::Committed {
            let _ = self.registry.set_vcs(id, vcs.clone());
            self.emit(EventKind::AgentVcsChanged {
                agent: id.clone(),
                vcs,
            });
        }
    }

    fn deregister(&mut self, reference: &str) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        if !self.is_live(&id) {
            return Response::error(ErrorCode::Invalid, "agent has already finished");
        }
        if self.registry.get(&id).is_some_and(|a| a.managed) {
            return Response::error(
                ErrorCode::Invalid,
                "managed agents finish when their process exits; use stop",
            );
        }
        match self.mark_ended(
            &id,
            AgentStatus::Exited { code: Some(0) },
            Some(agentdocker_core::RunEnd::Deregistered),
        ) {
            Some(agent) => Response::Agent { agent },
            None => Response::error(ErrorCode::NotFound, "agent vanished"),
        }
    }

    /// The agents retention may forget, oldest first: ended before
    /// `cutoff`, not the person, and holding or owed nothing: no lease,
    /// no open question, no queued message, no input binding, no restart
    /// or restore, no provider limit.
    fn retirable_agents(&self, cutoff: DateTime<Utc>, limit: usize) -> Vec<AgentId> {
        let mut retirable: Vec<&AgentRecord> = self
            .registry
            .all()
            .filter(|record| {
                !record.status.is_live()
                    && record.id.as_str() != agentdocker_core::HUMAN
                    && record.spec.runtime != agentdocker_core::HUMAN_RUNTIME
                    && record.finished_at.unwrap_or(record.last_seen) < cutoff
                    && record.last_seen < cutoff
                    && record.input_binding.is_none()
                    && !record.spec.restore
                    && record.spec.restart.is_no()
                    && record
                        .provider_availability
                        .as_ref()
                        .is_none_or(|availability| availability.issue.is_none())
                    && self.leases.by_holder(&record.id).is_empty()
                    && self.inboxes.get(&record.id).is_none_or(VecDeque::is_empty)
                    && !self.pending_restarts.contains_key(&record.id)
                    && !self.supervised.contains_key(&record.id)
                    && !self.questions.values().any(|question| {
                        question.from == record.id.as_str()
                            || matches!(&question.to, Destination::Agent(to) if to == &record.id)
                    })
            })
            .collect();
        retirable.sort_by_key(|record| record.finished_at.unwrap_or(record.last_seen));
        retirable
            .into_iter()
            .take(limit)
            .map(|record| record.id.clone())
            .collect()
    }

    fn remove(&mut self, reference: &str) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        if self.is_live(&id) {
            // `stop` signals the process. For one AgentDocker did not
            // start, that is not the person's intent when forgetting
            // its record; `deregister` marks it finished untouched.
            let managed = self.registry.get(&id).is_some_and(|a| a.managed);
            return Response::error(
                ErrorCode::Invalid,
                if managed {
                    "agent is still live; stop it first".to_owned()
                } else {
                    format!(
                        "agent is still live and AgentDocker did not start it; `deregister --as {reference}` marks it finished without signalling the process, then `rm` forgets it"
                    )
                },
            );
        }
        if self.registry.get(&id).is_some_and(|a| {
            a.provider_availability
                .as_ref()
                .is_some_and(|p| p.issue.is_some())
        }) {
            return Response::error(
                ErrorCode::Conflict,
                "resolve this agent's provider limit before removing its record",
            );
        }
        let _ = self.transition(
            "agent removal",
            Event::new(EventKind::AgentRemoved { agent: id.clone() }, Utc::now()),
            |store, event| store.delete_agent(&id, event),
            |state| {
                state.registry.remove(&id);
                state.inboxes.remove(&id);
                state.inbox_bytes.remove(&id);
                state
                    .journal_cursors
                    .retain(|(reader, _), _| reader != id.as_str());
            },
        );
        self.write_failure().unwrap_or(Response::Ok)
    }

    fn inspect(&mut self, reference: &str) -> Response {
        match self.resolve(reference) {
            Ok(id) => match self.registry.get(&id) {
                Some(agent) => {
                    let mut agent = agent.clone();
                    self.show_controller_warning(&mut agent);
                    Response::Agent { agent }
                }
                None => Response::error(ErrorCode::NotFound, "agent vanished"),
            },
            Err(response) => *response,
        }
    }

    /// Its run ended with no evidence of how ([`AgentRecord::ending`] is
    /// cleared): a failure, or an exit whose code says it.
    pub fn mark_exited(&mut self, id: &AgentId, status: AgentStatus) -> Option<AgentRecord> {
        self.mark_ended(id, status, None)
    }

    /// Its run ended, with the evidence of how where the caller holds it,
    /// written with the status and published on its `agent_exited`.
    pub fn mark_ended(
        &mut self,
        id: &AgentId,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
    ) -> Option<AgentRecord> {
        match self.end_run(id, status, ending) {
            RunEnded::Committed(record) => Some(record),
            RunEnded::NotWritten => self.registry.get(id).cloned(),
            RunEnded::NotLive(record) => record,
        }
    }

    /// A control as a supervision would install it, for a test that stands
    /// in for one.
    #[cfg(test)]
    fn install_for_test(&mut self, id: &AgentId, sender: watch::Sender<Option<bool>>) {
        self.supervised.insert(
            id.clone(),
            Control {
                install: Install(0),
                sender,
                session: None,
                written: true,
            },
        );
    }

    /// The stop channel of the agent's supervised run, when it has one.
    fn control(&self, id: &AgentId) -> Option<watch::Sender<Option<bool>>> {
        self.supervised
            .get(id)
            .map(|control| control.sender.clone())
    }

    /// Put a supervision's control and terminal in place of whatever the
    /// agent had: a new run takes the id over, and what an earlier
    /// supervision asks afterwards no longer finds its own installation
    /// there. The two go in as one entry, so a stop and an attachment
    /// reach the same installation. `written` says the run is on the
    /// record already (a reattachment); a launch says false, and
    /// [`State::written`] when its start is committed.
    ///
    /// A receiver installed for a run that is on the record takes that
    /// run's stop from the record: a stop committed before the daemon
    /// that committed it went away, or while no receiver was in place, is
    /// owed still ([`AgentRecord::stop_owed`]), at the strength it was
    /// asked with, and the new receiver's first act is to send it. A
    /// stop asked from here on reaches the same channel, in this same
    /// hold of the state.
    pub(super) fn install(
        &mut self,
        supervision: &Supervision,
        sender: watch::Sender<Option<bool>>,
        session: Option<supervisor::Session>,
        written: bool,
    ) {
        if written
            && let Some(owed) = self
                .registry
                .get(&supervision.agent)
                .filter(|record| supervision.run.is(record))
                .and_then(AgentRecord::stop_owed)
        {
            sender.send_modify(|pending| {
                *pending = Some(owed.force() || pending.unwrap_or(false));
            });
        }
        self.supervised.insert(
            supervision.agent.clone(),
            Control {
                install: supervision.install,
                sender,
                session,
                written,
            },
        );
    }

    /// The start a supervision was installed for is on the record now.
    pub(super) fn written(&mut self, supervision: &Supervision) {
        if let Some(control) = self
            .supervised
            .get_mut(&supervision.agent)
            .filter(|control| control.install == supervision.install)
        {
            control.written = true;
        }
    }

    /// Put a supervision's control and terminal in place of the ones
    /// `before` installed, and of nothing else: the placeholder must still
    /// be the one in place, and the record must still be live and carry
    /// this supervision's run. Where the placeholder was retired, or
    /// another installation holds the agent, or the record has moved to
    /// another start, nothing is installed and the answer is false.
    pub(super) fn install_after(
        &mut self,
        before: &Supervision,
        supervision: &Supervision,
        sender: watch::Sender<Option<bool>>,
        session: Option<supervisor::Session>,
    ) -> bool {
        let placeholder = self
            .supervised
            .get(&supervision.agent)
            .is_some_and(|control| control.install == before.install);
        if !placeholder || !self.carries(supervision) {
            return false;
        }
        self.install(supervision, sender, session, true);
        true
    }

    /// The record is live and carries this supervision's run.
    pub(super) fn carries(&self, supervision: &Supervision) -> bool {
        self.registry
            .get(&supervision.agent)
            .is_some_and(|record| record.status.is_live() && supervision.run.is(record))
    }

    /// Take a supervision's own entry out of the map, if it is the one in
    /// place. This is about the map only: whether the record's run is its
    /// to end is [`State::holds`], asked first.
    fn uninstall(&mut self, supervision: &Supervision) {
        if self
            .supervised
            .get(&supervision.agent)
            .is_some_and(|control| control.install == supervision.install)
        {
            self.supervised.remove(&supervision.agent);
        }
    }

    /// Whether the run the record carries is this supervision's to end.
    ///
    /// Not while another installation is in place: it was overtaken. With
    /// its own in place and its start not on the record (a launch not yet
    /// committed, or one whose commit failed), yes: the start is this
    /// launch's and no other's, a relaunch having cleared whatever was
    /// installed before it. Otherwise, its own in place or nothing in
    /// place, only by the record: it must carry this supervision's run
    /// (with its own in place, as far as the record says: a record may
    /// lack the child's birth). An installation left in place does not
    /// speak for a record that has moved to another start.
    pub(super) fn holds(&self, supervision: &Supervision) -> bool {
        let record = self.registry.get(&supervision.agent);
        match self.supervised.get(&supervision.agent) {
            Some(control) if control.install != supervision.install => false,
            Some(control) if !control.written => true,
            // Its own, and its run written: the record must still carry
            // that owner and child (its birth where the record has it).
            Some(_) => record.is_some_and(|record| supervision.run.fits(record)),
            // Nothing in place to vouch for it: the record says it all.
            None => record.is_some_and(|record| supervision.run.is(record)),
        }
    }

    /// An owner was acknowledged, or is gone, and nothing of its run is
    /// left at its address: it is no longer owed anything, and the store
    /// stops saying so. Only for the very run `owed` names: a later run's
    /// exit under the same id has put its own in that place, and is not
    /// this one's to forget. False where it was not removed, a write the
    /// store refused or skipped included; it is then found again when a
    /// daemon next opens.
    pub(super) fn let_go(&mut self, owed: &Unacknowledged) -> bool {
        if self.unacknowledged.get(&owed.agent) != Some(owed) {
            return false;
        }
        let removed = self.persist("owner let go", |store| {
            store.delete_document(crate::store::UNACKNOWLEDGED_EXIT, owed.agent.as_str())
        });
        if removed != Persisted::Committed {
            return false;
        }
        self.unacknowledged.remove(&owed.agent);
        true
    }

    /// [`Daemon::end_supervised`].
    pub(super) fn end_supervised(
        &mut self,
        supervision: &Supervision,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
    ) -> Ended {
        self.end_supervised_leaving(supervision, status, ending, true)
    }

    /// [`State::end_supervised`], for a run whose owner was found gone
    /// (`owner_there` false): it is not kept as one to let go.
    pub(super) fn end_supervised_leaving(
        &mut self,
        supervision: &Supervision,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
        owner_there: bool,
    ) -> Ended {
        let holds = self.holds(supervision);
        self.uninstall(supervision);
        if !holds {
            return Ended::Superseded {
                same_run: self.carries(supervision),
            };
        }
        let was_available = self.storage_error.is_none();
        let leaves = if owner_there {
            Leaves::Owner(&supervision.run)
        } else {
            Leaves::Nobody
        };
        let recorded = match self.end_recorded(&supervision.agent, status, ending, leaves) {
            RunEnded::Committed(record) => Some(record),
            RunEnded::NotWritten => None,
            RunEnded::NotLive(record) => record,
        };
        match recorded {
            Some(record) if was_available && self.storage_error.is_none() => Ended::Recorded {
                finished_at: record.finished_at,
                status: record.status,
            },
            _ => Ended::NotWritten,
        }
    }

    /// [`State::mark_ended`], saying whether this call wrote the end: only
    /// [`RunEnded::Committed`] did, with its `agent_exited` published.
    pub(super) fn end_run(
        &mut self,
        id: &AgentId,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
    ) -> RunEnded {
        // Called for the run the record carries now, under the lock that
        // read it, and only after the owned process group has drained. A
        // cancellation can have made the registry terminal already; still
        // retire its owner, and with it its terminal.
        self.supervised.remove(id);
        self.end_recorded(id, status, ending, Leaves::Recorded)
    }

    /// A run nothing supervised was found gone, process and group: ended
    /// as [`State::mark_ended`] ends it. `owner_gone` says its owner was
    /// looked for and is gone as well, which leaves nobody to let go;
    /// an owner that is still there has outlived its child unseen, and is
    /// kept as owed.
    fn found_gone(&mut self, id: &AgentId, owner_gone: bool) {
        self.supervised.remove(id);
        let leaves = if owner_gone {
            Leaves::Nobody
        } else {
            Leaves::Recorded
        };
        // Written or not, the next look finds what is there.
        let _ = self.end_recorded(
            id,
            AgentStatus::Exited { code: None },
            Some(agentdocker_core::RunEnd::FoundGone),
            leaves,
        );
    }

    /// Write the end of the run the record carries. Where that run leaves
    /// an owner (`leaves`), the same transaction says the owner is still
    /// to be let go ([`Unacknowledged`]): the acknowledgement and the
    /// removal of its report come after this commit, by a task a stopping
    /// daemon may never run, and the record that names the owner now can
    /// be relaunched or removed before they do.
    fn end_recorded(
        &mut self,
        id: &AgentId,
        status: AgentStatus,
        ending: Option<agentdocker_core::RunEnd>,
        leaves: Leaves<'_>,
    ) -> RunEnded {
        if self.storage_error.is_some() {
            return RunEnded::NotWritten;
        }
        if !self.is_live(id) {
            return RunEnded::NotLive(self.registry.get(id).cloned());
        }
        let now = Utc::now();
        let Some(record) = self.registry.get(id) else {
            return RunEnded::NotLive(None);
        };
        let mut record = record.clone();
        // A terminal launcher that died before its first registration never
        // became a participant. End just that attempt, with no lease release,
        // channel close or leave entry on the identity it was bringing back.
        if record.terminal_reconnect && record.status == AgentStatus::Created {
            record.end_run(status.clone(), ending);
            record.finished_at = Some(now);
            record.last_seen = now;
            let event = Event::new(
                EventKind::AgentExited {
                    agent: id.clone(),
                    status,
                    ending,
                },
                now,
            );
            return if self.commit(
                "terminal launch failed",
                vec![event],
                |store, events| store.agent_transition_events(&record, events),
                |state, _, ()| {
                    *state
                        .registry
                        .get_mut(id)
                        .expect("terminal launch retained") = record.clone();
                },
            ) == Persisted::Committed
            {
                RunEnded::Committed(record)
            } else {
                RunEnded::NotWritten
            };
        }
        let owner = match leaves {
            Leaves::Owner(run) => Some(run.clone()),
            Leaves::Recorded => record
                .owner
                .clone()
                .filter(|_| record.managed)
                .map(|owner| RunKey {
                    owner,
                    pid: record.pid,
                    started_at: record.process_started_at,
                }),
            Leaves::Nobody => None,
        };
        let owed = owner.map(|run| Unacknowledged {
            agent: id.clone(),
            owner: run.owner,
            child_pid: run.pid,
            child_started_at: run.started_at,
            at: now,
        });
        record.end_run(status.clone(), ending);
        record.finished_at.get_or_insert(now);
        record.last_seen = now;
        let released: Vec<_> = self.leases.by_holder(id).into_iter().cloned().collect();
        let mut journal = Vec::new();
        if !released.is_empty() {
            if let Some(entry) = self.release_entry(id, &released, None, SummarySource::Explicit) {
                journal.push(entry);
            }
        }
        if let Some(entry) = self.plain_entry(
            &record,
            JournalKind::Leave,
            format!("left ({status})"),
            SummarySource::Explicit,
        ) {
            journal.push(entry);
        }
        let channels = self.closing_channels(id, now);
        let previous_seq = self.journal_seq.clone();
        let mut kinds: Vec<_> = released
            .iter()
            .cloned()
            .map(|lease| EventKind::LeaseReleased { lease })
            .collect();
        for entry in &mut journal {
            entry.seq = self.next_journal_seq(&entry.project);
            kinds.push(EventKind::JournalAppended {
                entry: entry.clone(),
            });
        }
        kinds.extend(channels.iter().map(|channel| EventKind::ChannelClosed {
            channel: channel.id.clone(),
            resolution: channel.resolution.clone(),
        }));
        kinds.push(EventKind::AgentExited {
            agent: id.clone(),
            status: status.clone(),
            ending,
        });
        // An ending that uses up its restart policy says so in the same
        // transaction: once, and kept or lost with the ending.
        kinds.extend(restarts_exhausted(&record));
        let events: Vec<_> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, now))
            .collect();
        let leases: Vec<_> = released.iter().map(|lease| lease.id.clone()).collect();
        let committed = self.commit(
            "agent exit",
            events,
            |store, events| {
                store.agent_exit(&record, &leases, &journal, &channels, owed.as_ref(), events)
            },
            |state, _, ()| {
                *state.registry.get_mut(id).expect("exit identity retained") = record.clone();
                if let Some(owed) = &owed {
                    state.unacknowledged.insert(id.clone(), owed.clone());
                }
                state.leases.release_all(id);
                for entry in &journal {
                    state.cache_journal(entry.clone());
                }
                for channel in &channels {
                    state.channels.insert(channel.id.clone(), channel.clone());
                }
            },
        );
        if committed != Persisted::Committed {
            self.journal_seq = previous_seq;
            return RunEnded::NotWritten;
        }
        info!(agent = %id.short(), name = %record.spec.name, %status, "agent finished");
        RunEnded::Committed(record)
    }

    /// Seen, as one that read its own queue: the contact of a session with
    /// no adapter, bound to its current process.
    fn touch_reader(&mut self, id: &AgentId) {
        if let Some(mut record) = self.registry.get(id).cloned() {
            let now = Utc::now();
            record.last_seen = now;
            if let Some(born) = record.process_started_at {
                record.queue_read = Some(agentdocker_core::AdapterContact {
                    process_started_at: born,
                    observed_at: now,
                });
            }
            let committed = self.persist("agent", |store| store.upsert_agent(&record));
            if committed == Persisted::Committed {
                *self
                    .registry
                    .get_mut(id)
                    .expect("liveness identity retained") = record;
            }
        }
    }

    /// The record a session key names, its contact noted, or `None` when
    /// no record names it. Every record is looked at, ended ones included,
    /// and the bindings too, all under this one lock: a binding that names
    /// the conversation owns its delivery and refuses; a record of it that
    /// does not say its profile, or says another, refuses (absence is no
    /// wildcard); two live records for the key refuse. A live record with a
    /// process is answered as it is. An ended record known by its key alone
    /// is the conversation's still, its queue with it: it is live again
    /// under its own id.
    fn keyed_session(
        &mut self,
        runtime: &str,
        profile: &str,
        session: &str,
        adapter: agentdocker_core::AdapterKind,
        now: DateTime<Utc>,
    ) -> Option<Response> {
        if self.registry.all().any(|a| {
            a.input_binding
                .as_ref()
                .is_some_and(|binding| binding.provider.session == session)
        }) {
            return Some(Response::error(
                ErrorCode::Conflict,
                "an input binding owns this conversation; recover it from its session",
            ));
        }
        let named: Vec<AgentRecord> = self
            .registry
            .all()
            .filter(|a| {
                a.spec.runtime == runtime
                    && a.spec.labels.get("session_id").map(String::as_str) == Some(session)
            })
            .cloned()
            .collect();
        if named.iter().any(|a| {
            a.spec
                .labels
                .get(agentdocker_core::agent::PROFILE_LABEL)
                .map(String::as_str)
                != Some(profile)
        }) {
            return Some(Response::error(
                ErrorCode::Conflict,
                "this conversation's record does not say it belongs to this provider profile",
            ));
        }
        if named.is_empty() {
            // Nobody owns it: the caller makes its record.
            return None;
        }
        let live: Vec<&AgentRecord> = named.iter().filter(|a| a.status.is_live()).collect();
        let mut record = match live.as_slice() {
            [only] => (*only).clone(),
            [] => {
                // Ended: the latest record of the conversation is its owner
                // still, back under its own id, whether or not a process
                // once ran it. Ended never means nobody owns it.
                let mut ended: Vec<&AgentRecord> = named.iter().filter(|a| !a.managed).collect();
                ended.sort_by_key(|a| a.last_seen);
                // Records name the conversation but none can come back by
                // contact (AgentDocker supervised it): it has an owner all
                // the same, to relaunch, never a second record beside it.
                let Some(latest) = ended.last() else {
                    return Some(Response::error(
                        ErrorCode::Conflict,
                        "this conversation's record ended under AgentDocker's supervision; relaunch it from the app",
                    ));
                };
                let mut record = (*latest).clone();
                if record.pid.is_some_and(|pid| {
                    procinfo::alive(pid) && same_process(pid, record.process_started_at)
                }) {
                    return Some(Response::error(
                        ErrorCode::Conflict,
                        "the conversation's ended record still has its process; let it finish first",
                    ));
                }
                // Not back into a worktree on its way out: refused before
                // anything of the record or its name is touched.
                if let Some(refusal) = self.removal_refuses_record(&record) {
                    return Some(refusal);
                }
                // Its process is gone: kept by contact from here on.
                record.pid = None;
                record.process_started_at = None;
                record.process_group = None;
                record.session = None;
                record.terminal = None;
                self.free_name(&mut record, &[]);
                record.status = AgentStatus::Running;
                record.begin_run();
                // A contact says nothing of the model the conversation was
                // brought back with.
                record.state_model(None, None);
                record.finished_at = None;
                record.started_at = Some(now);
                record.last_seen = now;
                record.session_contact = Some(agentdocker_core::SessionContact {
                    adapter,
                    observed_at: now,
                });
                if let Some(error) = self.write_failure() {
                    return Some(error);
                }
                if self.persist("agent", |store| store.upsert_agent(&record))
                    != Persisted::Committed
                {
                    return Some(self.write_failure().expect("a refused write has a reason"));
                }
                *self
                    .registry
                    .get_mut(&record.id)
                    .expect("keyed session retained") = record.clone();
                self.emit(EventKind::AgentStarted {
                    agent: record.id.clone(),
                    pid: None,
                });
                return Some(Response::Agent { agent: record });
            }
            _ => {
                return Some(Response::error(
                    ErrorCode::Conflict,
                    "more than one record names this conversation",
                ));
            }
        };
        if !record.keyed_only() {
            return Some(Response::Agent { agent: record });
        }
        // A contact a moment ago is the same presence; the store is not
        // written for every tool call.
        let fresh = record.session_contact.as_ref().is_some_and(|c| {
            now.signed_duration_since(c.observed_at) < chrono::Duration::seconds(30)
        });
        if !fresh {
            record.last_seen = now;
            record.session_contact = Some(agentdocker_core::SessionContact {
                adapter,
                observed_at: now,
            });
            if let Some(error) = self.write_failure() {
                return Some(error);
            }
            if self.persist("agent", |store| store.upsert_agent(&record)) == Persisted::Committed {
                *self
                    .registry
                    .get_mut(&record.id)
                    .expect("keyed session retained") = record.clone();
            }
        }
        Some(Response::Agent { agent: record })
    }

    /// A Codex process proven to run a conversation known by its key alone
    /// joins that record: the same id, so its queue, leases, questions and
    /// roles stay with it, never a second record to fold later. The key
    /// (runtime, profile, thread) must match and the process must run in
    /// the conversation's own checkout. `None` when no such record exists.
    fn prove_keyed(
        &mut self,
        spec: &AgentSpec,
        pid: u32,
        born: Option<DateTime<Utc>>,
        place: (
            Option<agentdocker_core::multiplexer::Session>,
            Option<agentdocker_core::terminal::Host>,
        ),
        now: DateTime<Utc>,
        authorized: Option<&acting::Authorized>,
    ) -> Option<Response> {
        let session = spec.labels.get("session_id").filter(|s| !s.is_empty())?;
        let profile = spec.labels.get(agentdocker_core::agent::PROFILE_LABEL)?;
        let mut keyed: Vec<AgentRecord> = self
            .registry
            .all()
            .filter(|a| {
                a.spec.runtime == spec.runtime
                    && a.pid.is_none()
                    && !a.managed
                    && a.session_contact.is_some()
                    && a.spec.labels.get("session_id") == Some(session)
                    && a.spec.labels.get(agentdocker_core::agent::PROFILE_LABEL) == Some(profile)
            })
            .cloned()
            .collect();
        keyed.sort_by_key(|a| (a.status.is_live(), a.last_seen));
        let mut record = keyed.pop()?;
        // The labels chose the record; taking it is acting as it, which
        // what let the registration through must allow on its own.
        if let Some(refusal) = authorized.and_then(|authorized| authorized.join_refusal(&record)) {
            return Some(refusal);
        }
        if record.spec.workdir != spec.workdir {
            return Some(Response::error(
                ErrorCode::Conflict,
                "the process runs in another checkout than its conversation",
            ));
        }
        let Some(born) = born else {
            return Some(Response::error(
                ErrorCode::Invalid,
                "the process's birth cannot be read to prove it",
            ));
        };
        // One process, one record: a terminal that already has its own
        // (adopted before this proof, say) is not given a second one.
        if self
            .registry
            .live()
            .any(|a| a.id != record.id && a.pid == Some(pid) && a.process_started_at == Some(born))
        {
            return Some(Response::error(
                ErrorCode::Conflict,
                "this terminal already has a record of its own; forget one of the two to join it to its conversation",
            ));
        }
        if let Some(error) = self.write_failure() {
            return Some(error);
        }
        // A proven terminal does not bring its conversation's record back
        // into a worktree on its way out either.
        if let Some(refusal) = self.removal_refuses_record(&record) {
            return Some(refusal);
        }
        if !record.status.is_live() {
            self.free_name(&mut record, &[]);
        }
        record.pid = Some(pid);
        record.process_started_at = Some(born);
        record.status = AgentStatus::Running;
        record.begin_run();
        record.state_model(spec.provider.clone(), spec.model.clone());
        record.finished_at = None;
        record.started_at = Some(now);
        record.last_seen = now;
        // Its process says whether it lives from now on.
        record.session_contact = None;
        for (key, value) in &spec.labels {
            if key != "adopted" {
                record
                    .spec
                    .labels
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        (record.session, record.terminal) = place;
        if self.persist("agent", |store| store.upsert_agent(&record)) != Persisted::Committed {
            return Some(self.write_failure().expect("a refused write has a reason"));
        }
        *self
            .registry
            .get_mut(&record.id)
            .expect("keyed session retained") = record.clone();
        self.emit(EventKind::AgentStarted {
            agent: record.id.clone(),
            pid: Some(pid),
        });
        Some(Response::Agent { agent: record })
    }

    /// Keep the requested spelling unless another live record holds it.
    /// During a fold the temporary registration goes away in this same write.
    fn free_name(&self, record: &mut AgentRecord, retiring: &[AgentId]) {
        let taken = |name: &str| {
            self.registry.live().any(|other| {
                other.id != record.id && other.spec.name == name && !retiring.contains(&other.id)
            })
        };
        if taken(&record.spec.name) {
            use agentdocker_core::agent::{
                CHOSEN_NAME, GENERATED_NAME, NAME_LABEL, available_name,
            };
            let kind = if record.name_is_generated() {
                GENERATED_NAME
            } else {
                CHOSEN_NAME
            };
            record.spec.name = available_name(&record.spec.name, taken);
            record
                .spec
                .labels
                .entry(NAME_LABEL.to_owned())
                .or_insert_with(|| kind.to_owned());
        }
    }

    fn touch(&mut self, id: &AgentId) {
        if let Some(mut record) = self.registry.get(id).cloned() {
            record.last_seen = Utc::now();
            let committed = self.persist("agent", |store| store.upsert_agent(&record));
            if committed == Persisted::Committed {
                *self
                    .registry
                    .get_mut(id)
                    .expect("liveness identity retained") = record;
            }
        }
    }

    fn commit_lease_activity(
        &mut self,
        holder: &AgentId,
        lease: Option<&Lease>,
        kind: Option<EventKind>,
        now: DateTime<Utc>,
    ) -> bool {
        let mut record = self
            .registry
            .get(holder)
            .expect("claim identity retained")
            .clone();
        record.last_seen = now;
        let events: Vec<Event> = kind.map(|kind| Event::new(kind, now)).into_iter().collect();
        let committed = self.commit(
            "lease activity",
            events,
            |store, events| store.lease_activity(&record, lease, events.first()),
            |state, _, ()| {
                *state
                    .registry
                    .get_mut(holder)
                    .expect("claim identity retained") = record.clone();
                if let Some(lease) = lease {
                    state.leases.restore(lease.clone());
                }
            },
        );
        committed == Persisted::Committed
    }

    fn unsubscribe(&mut self, agent: &AgentId) {
        let live = &mut self.live_subscribers;
        if let Some(count) = live.get_mut(agent) {
            *count -= 1;
            if *count == 0 {
                live.remove(agent);
            }
        }
    }

    fn next_journal_seq(&mut self, project: &ProjectId) -> u64 {
        if let Some(next) = self.journal_seq.get_mut(project) {
            let seq = *next;
            *next += 1;
            return seq;
        }
        let stored = self
            .store_read("journal", |store| store.max_journal_seq(project))
            .unwrap_or(0);
        self.journal_seq.insert(project.clone(), stored + 2);
        stored + 1
    }

    /// Assign a seq, persist (own transaction), ring, announce.
    fn append_journal(&mut self, mut entry: JournalEntry) -> JournalEntry {
        entry.seq = self.next_journal_seq(&entry.project);
        let event = Event::new(
            EventKind::JournalAppended {
                entry: entry.clone(),
            },
            Utc::now(),
        );
        let _ = self.transition(
            "journal",
            event,
            |store, event| store.append_journal_with_event(&entry, event),
            |state| state.cache_journal(entry.clone()),
        );
        entry
    }

    /// Cache an entry only after its journal row and event have committed.
    fn cache_journal(&mut self, entry: JournalEntry) {
        if let Some(ring) = self.journal_rings.get_mut(&entry.project) {
            ring.entries.push_back(entry.clone());
            while ring.entries.len() > JOURNAL_RING {
                ring.entries.pop_front();
            }
            ring.touched = Instant::now();
        }
        debug!(project = %entry.project.short(), seq = entry.seq, kind = %entry.kind, "journal");
    }

    /// Entries with a seq assigned go through the same path whether they
    /// travel with a release or alone.
    fn journal_event(&mut self, record: &AgentRecord, kind: JournalKind, summary: String) {
        if let Some(entry) = self.plain_entry(record, kind, summary, SummarySource::Synthesised) {
            self.append_journal(entry);
        }
    }

    fn journal_add(&mut self, reference: &str, summary: String) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        let summary = summary.trim().to_owned();
        if summary.is_empty() {
            return Response::error(ErrorCode::Invalid, "a note needs some text");
        }
        let Some(record) = self.registry.get(&id).cloned() else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        let Some(entry) =
            self.plain_entry(&record, JournalKind::Note, summary, SummarySource::Explicit)
        else {
            return Response::error(ErrorCode::Invalid, "the agent is in no project");
        };
        let entry = self.append_journal(entry);
        Response::JournalEntry { entry }
    }

    /// A checkout's HEAD moved, seen through an agent that lives in it.
    fn note_head_move(
        &mut self,
        id: &AgentId,
        old: Option<&VcsState>,
        new: &VcsState,
        subject: Option<String>,
    ) {
        let Some(record) = self.registry.get(id) else {
            return;
        };
        let Some(project) = record.project.clone() else {
            return;
        };
        self.note_checkout_move(
            project.id(),
            project.dir().to_path_buf(),
            project.worktree.clone(),
            old,
            new,
            subject,
        );
    }

    /// A checkout's HEAD moved: one `commit` entry per checkout and HEAD,
    /// however many agents share it. Attributed to the only agent in that
    /// checkout, else the holder of its `branch:` lease, else the live
    /// agent the daemon created the worktree for, else the holder of an
    /// exclusive `path:` lease over the checkout, else nobody.
    ///
    /// Takes the checkout rather than an agent, because most checkouts
    /// of a project have no agent registered in them — a `--isolate`
    /// worktree, or one a person made by hand — and a commit there is
    /// still a commit in this project.
    fn note_checkout_move(
        &mut self,
        project_id: ProjectId,
        checkout: PathBuf,
        worktree: Option<PathBuf>,
        old: Option<&VcsState>,
        new: &VcsState,
        subject: Option<String>,
    ) {
        let Some(head) = new.head.clone() else {
            return;
        };
        if self.last_head.get(&checkout) == Some(&head) {
            return;
        }
        if self.committing.contains(&checkout) {
            // The daemon is making this commit itself and will record it
            // against the agent that asked, so there is nothing to say
            // here. Nothing is remembered either: advancing `last_head`
            // would mean that if the commit never got as far as writing
            // its entry, no later sweep would notice the move and the
            // commit would go unrecorded by anyone. Leaving the mark
            // where it was costs one repeated check per sweep and makes
            // the watcher the backstop it is supposed to be.
            return;
        }
        self.last_head.insert(checkout.clone(), head.clone());
        let was_on = self
            .last_branch
            .insert(checkout.clone(), new.branch.clone())
            .flatten();
        if old.is_none() {
            return; // first observation, not a move
        }
        let short: String = head.chars().take(7).collect();
        let before_branch = old.and_then(|o| o.branch.clone()).or(was_on);
        let summary = match (&before_branch, &new.branch) {
            (before, Some(branch)) if before.as_deref() != Some(branch) => {
                format!("switched to {branch} at {short}")
            }
            (_, None) => format!("detached at {short}"),
            _ => match subject {
                Some(subject) => format!("committed {short}: {subject}"),
                None => format!("committed {short}"),
            },
        };
        let in_checkout: Vec<AgentRecord> = self
            .registry
            .live()
            .filter(|a| a.project.as_ref().is_some_and(|p| p.dir() == checkout))
            .cloned()
            .collect();
        let attributed = match in_checkout.as_slice() {
            [one] => Some(one.clone()),
            _ => new
                .branch
                .as_ref()
                .and_then(|branch| {
                    let key = ResourceKey::new(format!("branch:{branch}"));
                    let holder = self
                        .leases
                        .holders_of(&key)
                        .first()
                        .map(|l| l.holder.clone())?;
                    self.registry.get(&holder).cloned()
                })
                .or_else(|| {
                    // The agent that asked for this worktree, while it lives.
                    let creator = self.worktree_creators.get(&checkout)?;
                    self.registry
                        .get(creator)
                        .filter(|a| a.status.is_live())
                        .cloned()
                })
                .or_else(|| match self.attribute(&checkout) {
                    // Holding the checkout is holding what is committed in it.
                    Attribution::Agent { agent, .. } => self.registry.get(&agent).cloned(),
                    Attribution::External => None,
                }),
        };
        // Built here rather than from an agent record: the checkout is
        // what this entry is about, and there may be no agent in it.
        let (agent, agent_name) = match &attributed {
            Some(agent) => (Some(agent.id.clone()), agent.spec.name.clone()),
            None => (None, "external".to_owned()),
        };
        let mut entry = JournalEntry {
            project: project_id,
            seq: 0,
            at: Utc::now(),
            agent,
            agent_name,
            branch: None,
            checkout: Some(checkout.clone()),
            worktree,
            kind: JournalKind::Commit,
            summary,
            summary_source: SummarySource::Synthesised,
            resources: Vec::new(),
            paths: Vec::new(),
            paths_total: 0,
            head_before: None,
            head_after: None,
            changes: None,
        };
        entry.branch = new.branch.clone();
        entry.head_before = old.and_then(|o| o.head.clone());
        entry.head_after = Some(head);
        self.append_journal(entry);
    }

    /// Serve a query, from the ring when it can be.
    fn journal_query(&mut self, query: JournalQuery) -> Response {
        let Some(head_seq) = self.store_read("journal head", |store| {
            store.max_journal_seq(&query.project)
        }) else {
            return Response::error(
                ErrorCode::StorageUnavailable,
                "journal head could not be read",
            );
        };
        let simple = query.agent.is_none()
            && query.branch.is_none()
            && query.kind.is_none()
            && query.path.is_none()
            && query.grep.is_none()
            && query.until_seq.is_none();
        if simple {
            let ring = self.ring(&query.project);
            let oldest = ring.entries.front().map(|e| e.seq).unwrap_or(u64::MAX);
            let covers = ring.entries.len() < JOURNAL_RING
                || query
                    .since_seq
                    .is_some_and(|since| since.saturating_add(1) >= oldest);
            if covers {
                let entries: Vec<JournalEntry> = ring
                    .entries
                    .iter()
                    .filter(|e| query.since_seq.is_none_or(|since| e.seq > since))
                    .cloned()
                    .collect();
                let start = entries.len().saturating_sub(query.limit.max(1));
                return Response::Journal {
                    project: query.project,
                    entries: entries[start..].to_vec(),
                    head_seq: Some(head_seq),
                };
            }
        }
        match self.store_read("journal", |store| store.journal(&query)) {
            Some(entries) => Response::Journal {
                project: query.project,
                entries,
                head_seq: Some(head_seq),
            },
            None => Response::error(ErrorCode::StorageUnavailable, "journal query failed"),
        }
    }

    /// Entries after the reader's cursor (or `since_seq`), rendered within
    /// the budget; with `advance`, the cursor moves to the head when text
    /// was produced. Served from the ring when the cursor lies inside it.
    fn journal_digest(
        &mut self,
        project: ProjectId,
        key: &str,
        name: &str,
        branch: Option<&str>,
        since_seq: Option<u64>,
        request: &DigestRequest,
    ) -> Response {
        let now = Utc::now();
        let cursor = match since_seq.or_else(|| self.cursor(key, &project)) {
            Some(cursor) => cursor,
            None => initial_cursor(self.ring(&project).entries.make_contiguous(), now),
        };
        let entries: Vec<JournalEntry> = {
            let ring = self.ring(&project);
            let oldest = ring.entries.front().map(|e| e.seq).unwrap_or(u64::MAX);
            if ring.entries.len() < JOURNAL_RING || cursor.saturating_add(1) >= oldest {
                ring.entries
                    .iter()
                    .filter(|e| e.seq > cursor)
                    .cloned()
                    .collect()
            } else {
                let mut query = JournalQuery::new(project.clone(), DIGEST_SCAN);
                query.since_seq = Some(cursor);
                self.store_read("journal", |store| store.journal(&query))
                    .unwrap_or_default()
            }
        };
        let reader = Reader {
            name,
            branch,
            all_branches: request.all_branches,
        };
        let budget = DigestBudget {
            max_entries: request.max_entries,
            max_chars: request.max_chars,
            max_bytes: request.max_bytes,
        };
        let digest = render_digest(&entries, cursor, &reader, budget, now);
        if request.advance && !digest.text.is_empty() {
            self.move_cursor(key, &project, digest.head_seq);
        }
        Response::Digest { project, digest }
    }

    /// A reader's cursor, from the cache or the store; `None` for a reader
    /// that has never been shown anything in the project.
    fn cursor(&mut self, key: &str, project: &ProjectId) -> Option<u64> {
        let cache_key = (key.to_owned(), project.clone());
        if let Some(seq) = self.journal_cursors.get(&cache_key) {
            return Some(*seq);
        }
        let found = self
            .store_read("journal", |store| store.journal_cursor(key, project))
            .flatten();
        if let Some(seq) = found {
            self.journal_cursors.insert(cache_key, seq);
        }
        found
    }

    /// Record what a reader has been shown. Only ever forward, and written
    /// only when it moves.
    fn move_cursor(&mut self, key: &str, project: &ProjectId, seq: u64) {
        if self
            .cursor(key, project)
            .is_some_and(|current| current >= seq)
        {
            return;
        }
        let event = Event::new(
            EventKind::JournalRead {
                reader: key.to_owned(),
                project: project.clone(),
                seq,
            },
            Utc::now(),
        );
        let _ = self.transition(
            "journal cursor",
            event,
            |store, event| store.set_journal_cursor_with_event(key, project, seq, event),
            |state| {
                state
                    .journal_cursors
                    .insert((key.to_owned(), project.clone()), seq);
            },
        );
    }

    /// The project's ring, loaded from the store on first use.
    fn ring(&mut self, project: &ProjectId) -> &mut JournalRing {
        if !self.journal_rings.contains_key(project) {
            let newest = self
                .store_read("journal", |store| {
                    store.journal(&JournalQuery::new(project.clone(), JOURNAL_RING))
                })
                .unwrap_or_default();
            self.journal_rings.insert(
                project.clone(),
                JournalRing {
                    entries: newest.into_iter().collect(),
                    touched: Instant::now(),
                },
            );
        }
        let ring = self.journal_rings.get_mut(project).expect("just inserted");
        ring.touched = Instant::now();
        ring
    }

    /// Drop rings of projects with no live agent that nobody read lately.
    pub fn evict_journal_rings(&mut self) {
        let active: HashSet<ProjectId> = self
            .registry
            .live()
            .filter_map(|a| a.project.as_ref().map(ProjectRef::id))
            .collect();
        self.journal_rings
            .retain(|project, ring| active.contains(project) || ring.touched.elapsed() < RING_IDLE);
    }

    fn journal_prune(&mut self, project: &ProjectId, before_seq: u64, reason: &str) -> Response {
        match self.store_op("journal", |store| store.prune_journal(project, before_seq)) {
            Some(removed) => {
                if let Some(ring) = self.journal_rings.get_mut(project) {
                    ring.entries.retain(|e| e.seq >= before_seq);
                }
                if removed > 0 {
                    info!(project = %project.short(), removed, reason, "pruned the journal");
                    self.emit(EventKind::JournalPruned {
                        project: project.clone(),
                        before_seq,
                        removed,
                        reason: reason.to_owned(),
                    });
                }
                Response::Pruned { removed }
            }
            None => self.write_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "journal prune failed")
            }),
        }
    }

    pub fn prune_events(&mut self) {
        if let Some(removed) =
            self.store_op("event retention", |store| store.prune_events(EVENT_HISTORY))
            && removed > 0
        {
            info!(removed, "pruned event history");
        }
    }

    fn send(
        &mut self,
        from: String,
        to: Destination,
        kind: String,
        payload: Value,
        reply_to: Option<MessageId>,
    ) -> Response {
        self.publish(Envelope::new(from, to, kind, payload, reply_to, Utc::now()))
    }

    /// Route an envelope that is already built. `ask` needs the message
    /// id before the message goes out — it has to record who is waiting
    /// on the answer before an answer can arrive — so it builds its own.
    fn publish(&mut self, envelope: Envelope) -> Response {
        self.publish_question(envelope, None)
    }

    /// Who a keyed send is remembered under, as `endpoints` resolves the
    /// sender: its id when it has a record, the name it gave when it has
    /// none (`agentd`, a bare `user`). A sender that resolves to neither
    /// (an ambiguous name) is refused there, and is remembered nowhere.
    fn keyed_sender(&self, from: &str) -> Option<String> {
        match self.registry.resolve(from) {
            Ok(id) => Some(id.to_string()),
            Err(RegistryError::NotFound(_)) => Some(from.to_owned()),
            Err(_) => None,
        }
    }

    /// The answer already given to this sender for this key, if any: the
    /// send it repeats was queued then, and nothing is queued again.
    fn replayed_send(&mut self, from: &str, key: Option<&str>) -> Option<Response> {
        let key = key?;
        let sender = self.keyed_sender(from)?;
        self.keyed_sends.lookup(&sender, key, Utc::now()).cloned()
    }

    /// Remember a keyed send's answer, once it kept something: a message
    /// queued (`sent`) or held with its card (`held`). A refusal kept
    /// nothing, so repeating it is harmless and may now succeed.
    fn keep_keyed_send(&mut self, from: &str, key: Option<String>, response: &Response) {
        if let Some(key) = key
            && matches!(response, Response::Sent { .. } | Response::Held { .. })
            && let Some(sender) = self.keyed_sender(from)
        {
            self.keyed_sends
                .record(&sender, &key, response.clone(), Utc::now());
        }
    }

    fn publish_question(
        &mut self,
        envelope: Envelope,
        question: Option<agentdocker_core::Question>,
    ) -> Response {
        self.publish_with_channel(envelope, question, None, None)
    }

    /// The daemon's own answer to a question whose stale window passed:
    /// it closes `question` although no recipient sent it, and is
    /// attributed to `agentd` as the default. The `question_stale` event
    /// lands in the same transaction as the answer, so a refused or failed
    /// publish leaves the question unmarked and the next sweep tries again.
    pub(super) fn publish_default_answer(
        &mut self,
        envelope: Envelope,
        question: &MessageId,
    ) -> Response {
        self.publish_routed(envelope, None, None, None, Some(question.clone()))
    }

    /// Prepare channel state and ancillary effects without changing live state;
    /// publish the complete transition only after the message transaction commits.
    /// `document` is one more thing that lands with the message or not at
    /// all — a project's pause, whose word to the agents and whose record
    /// must not exist without each other — with the event that announces it.
    fn publish_with_channel(
        &mut self,
        envelope: Envelope,
        question: Option<agentdocker_core::Question>,
        channel: Option<(Channel, Vec<EventKind>, Option<JournalEntry>)>,
        document: Option<DocumentTransition>,
    ) -> Response {
        self.publish_routed(envelope, question, channel, document, None)
    }

    /// [`State::publish_with_channel`], with `default_for` naming the open
    /// question this envelope closes as the daemon's default answer: the
    /// one closure that no addressed recipient sent. That call comes from
    /// the question sweep itself, which has just expired and staled what
    /// was due, so it does not run the sweep again: doing so would re-enter
    /// it and default the other due questions twice.
    fn publish_routed(
        &mut self,
        envelope: Envelope,
        question: Option<agentdocker_core::Question>,
        channel: Option<(Channel, Vec<EventKind>, Option<JournalEntry>)>,
        document: Option<DocumentTransition>,
        default_for: Option<MessageId>,
    ) -> Response {
        let (channel, transition, mut journal) = match channel {
            Some((channel, events, journal)) => (Some(channel), events, journal),
            None => (None, Vec::new(), None),
        };
        let mut document = document;
        let released = document
            .as_mut()
            .map(|document| std::mem::take(&mut document.released))
            .unwrap_or_default();
        if let Some(entry) = document
            .as_mut()
            .and_then(|document| document.journal.take())
        {
            if journal.is_some() {
                return Response::error(
                    ErrorCode::Internal,
                    "a message carries at most one journal entry",
                );
            }
            journal = Some(entry);
        }
        if let Some(error) = self.write_failure() {
            return error;
        }
        if default_for.is_none() {
            self.expire_questions(Utc::now());
            if let Some(error) = self.write_failure() {
                return error;
            }
        }
        if question.is_some() && self.questions.len() >= humans::MAX_QUESTIONS {
            return Response::error(
                ErrorCode::Unavailable,
                "too many questions are already waiting for an answer",
            );
        }
        let mut recipients: Vec<AgentId> = match &envelope.to {
            Destination::Agent(id) => vec![id.clone()],
            Destination::Broadcast => self
                .registry
                .live()
                .filter(|a| a.id.as_str() != envelope.from)
                .map(|a| a.id.clone())
                .collect(),
            Destination::Project(project) => self
                .registry
                .live()
                .filter(|a| a.id.as_str() != envelope.from)
                .filter(|a| a.project.as_ref().is_some_and(|p| p.id() == *project))
                .map(|a| a.id.clone())
                .collect(),
            // A staged room is persisted with its whole membership, an
            // ended record included for its session's return; it is
            // routed, like a stored one, to the members that are live.
            Destination::Channel(id) => channel
                .as_ref()
                .filter(|staged| staged.id == *id)
                .map(|staged| {
                    staged
                        .members
                        .iter()
                        .filter(|member| self.is_live(member))
                        .cloned()
                        .collect()
                })
                .unwrap_or_else(|| self.channel_members(id))
                .into_iter()
                .filter(|id| id.as_str() != envelope.from)
                .collect(),
            Destination::Topic(_) => Vec::new(),
        };
        // New channel membership is unique already; legacy records may not be.
        // A recipient must consume one slot and one durable row per message.
        recipients.sort();
        recipients.dedup();
        // A reply that closes a question is its answer whichever request
        // carried it: `send --reply-to` and `answer` are one act, so the
        // kind says so before it is sized, stored or routed, and the route
        // is chosen here for both. With an `ask` waiting the answer is held
        // for it; otherwise the queue is its route, said at once.
        let stale = default_for.as_ref().and_then(|id| {
            self.questions
                .get(id)
                .map(|pending| EventKind::QuestionStale {
                    question: pending.id.clone(),
                    action: pending.form.stale_action.clone(),
                })
        });
        let closed = match &default_for {
            Some(question) => self.questions.contains_key(question).then(|| question.clone()),
            None => envelope.reply_to.as_ref().and_then(|id| self.questions.get(id))
                .filter(|pending| matches!(&envelope.to, Destination::Agent(id) if id.as_str() == pending.from))
                .filter(|pending| self.put_to(pending, &AgentId::from(envelope.from.as_str())))
                .map(|pending| pending.id.clone()),
        };
        // A held message's card ends only by the held decision, which
        // `answer` makes: Release delivers the message, Drop discards it.
        // A reply that would close it is neither, whatever it says, and is
        // refused before anything is written or sent.
        if let Some(card) = closed
            .as_ref()
            .filter(|id| self.held_messages.contains_key(*id))
        {
            return Response::error(
                ErrorCode::Conflict,
                format!(
                    "question {card} holds a message for a decision; answer it Release or Drop with `answer`, not a reply"
                ),
            );
        }
        if let Some(
            presentation @ (agentdocker_core::QuestionPresentation::McpUrl { .. }
            | agentdocker_core::QuestionPresentation::McpForm { .. }),
        ) = closed
            .as_ref()
            .and_then(|id| self.questions.get(id))
            .and_then(|q| q.presentation.as_ref())
            && !envelope.payload.as_object().is_some_and(|payload| {
                payload.len() == 1
                    && payload
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| presentation.permits_answer(value))
            })
        {
            return Response::error(
                ErrorCode::Invalid,
                "answer does not match the reviewed MCP request; use the displayed choices or valid form values",
            );
        }
        let mut envelope = envelope;
        // A reply that closes a typed question answers it as `answer` does,
        // whichever request carried it: a number becomes its label, a
        // choice outside the options is refused unless Other is allowed,
        // and the accepted payload is the resolved one. The daemon's own
        // default answer arrives resolved and marked, so it is left alone.
        if default_for.is_none()
            && let Some(pending) = closed.as_ref().and_then(|id| self.questions.get(id))
            && !pending.form.options.is_empty()
        {
            let given = agentdocker_core::QuestionAnswer::from_payload(&envelope.payload);
            match agentdocker_core::QuestionAnswer::resolve(
                &pending.form,
                &given.text,
                &given.choices,
                given.other.as_deref(),
                given.note.as_deref(),
            ) {
                Ok(answer) => envelope.payload = answer.payload(),
                Err(reason) => {
                    return Response::error(
                        ErrorCode::Invalid,
                        format!("answer does not fit the question's options: {reason}"),
                    );
                }
            }
        } else if default_for.is_none()
            && closed.is_some()
            && let Some(payload) = envelope.payload.as_object_mut()
        {
            // A question without options has no choices and no Other, and
            // only the daemon's own answer is a default: a reply that
            // claims any of them is read as the words it carries.
            for claim in ["choices", "other", "default"] {
                payload.remove(claim);
            }
        }
        if closed.is_some() {
            envelope.kind = "answer".to_owned();
        }
        let held = closed
            .as_ref()
            .is_some_and(|question| self.question_waiters.contains(question));
        let bytes = message_bytes(&envelope);
        if let Some(full) = recipients.iter().find(|id| {
            self.inboxes
                .get(*id)
                .is_some_and(|queue| queue.len() >= INBOX_CAPACITY)
                || self
                    .inbox_bytes
                    .get(*id)
                    .copied()
                    .unwrap_or_default()
                    .saturating_add(bytes)
                    > INBOX_BYTES
        }) {
            return Response::error(
                ErrorCode::Backpressure,
                format!(
                    "Inbox for {} is full (limit {INBOX_CAPACITY} messages / {} MiB). Acknowledge existing messages before retrying; nothing was sent.",
                    full.short(),
                    INBOX_BYTES / (1024 * 1024)
                ),
            );
        }
        let sender = self
            .registry
            .get(&AgentId::from(envelope.from.as_str()))
            .cloned()
            .map(|mut record| {
                record.last_seen = Utc::now();
                record
            });
        if let Some(entry) = &mut journal {
            entry.seq = match self.journal_seq.get(&entry.project) {
                Some(seq) => *seq,
                None => match self
                    .store_read("journal", |store| store.max_journal_seq(&entry.project))
                {
                    Some(seq) => seq + 1,
                    None => return self.write_failure().expect("failed journal read"),
                },
            };
        }
        let mut kinds: Vec<_> = transition.into_iter().collect();
        kinds.extend(released.iter().map(|lease| EventKind::LeaseReleased {
            lease: lease.clone(),
        }));
        if let Some(document) = &document {
            kinds.push(document.event.clone());
        }
        // Said before the answer that follows from it, in one commit.
        kinds.extend(stale);
        // A question the document settles without an answer: a held
        // message's card, closed as its message goes out.
        let settled = document.as_ref().and_then(|d| d.closes.clone());
        if let Some(card) = settled
            .as_ref()
            .filter(|id| !self.questions.contains_key(*id))
        {
            return Response::error(
                ErrorCode::NotFound,
                format!("question {card} was answered or expired"),
            );
        }
        if let Some(settled) = &settled {
            kinds.push(EventKind::QuestionClosed {
                question: settled.clone(),
                answer: None,
                reason: Some(agentdocker_core::CloseReason::Released),
            });
        }
        kinds.push(EventKind::MessageSent {
            message: envelope.id.clone(),
            from: envelope.from.clone(),
            to: envelope.to.clone(),
            kind: envelope.kind.clone(),
        });
        if let Some(entry) = &journal {
            kinds.push(EventKind::JournalAppended {
                entry: entry.clone(),
            });
        }
        if let Some(question) = &question {
            kinds.push(EventKind::QuestionOpened {
                question: question.id.clone(),
                expires_at: question.expires_at,
            });
        }
        if let Some(closed) = &closed {
            kinds.push(EventKind::QuestionClosed {
                question: closed.clone(),
                answer: Some(envelope.id.clone()),
                reason: Some(if default_for.is_some() {
                    agentdocker_core::CloseReason::Default
                } else {
                    agentdocker_core::CloseReason::Answered
                }),
            });
        }
        let events: Vec<_> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, envelope.sent_at))
            .collect();
        // The person's own messages are followed per recipient, so they can
        // see where each stands; agents' traffic is not.
        let tracked = self.is_human_id(&AgentId::from(envelope.from.as_str()));
        // A released reply to a question closes two: the question it
        // answers and the card it rode on. The store deletes every one it
        // is given, so memory and disk agree after a restart.
        let closing: Vec<MessageId> = closed.iter().chain(settled.iter()).cloned().collect();
        let released_ids: Vec<_> = released.iter().map(|lease| lease.id.clone()).collect();
        let mut post = None;
        let _ = self.commit(
            "message",
            events,
            |store, events| {
                store.publish_message_with_channel(crate::store::Publication {
                    message: &envelope,
                    recipients: &recipients,
                    capacity: INBOX_CAPACITY,
                    sender: sender.as_ref(),
                    question: question.as_ref(),
                    closed: &closing,
                    events,
                    channel: channel.as_ref(),
                    journal: journal.as_ref(),
                    released: &released_ids,
                    document: document
                        .as_ref()
                        .map(|d| (d.kind, d.id.as_str(), d.value.as_ref())),
                    tracked,
                })
            },
            |state, _, kept| {
                post = kept;
                if let Some(channel) = &channel {
                    state.channels.insert(channel.id.clone(), channel.clone());
                }
                for lease in &released {
                    state
                        .leases
                        .release(&lease.id, &lease.holder)
                        .expect("release protection retained until commit");
                }
                if let Some(entry) = &journal {
                    state
                        .journal_seq
                        .insert(entry.project.clone(), entry.seq + 1);
                    state.cache_journal(entry.clone());
                }
                for id in &recipients {
                    let queue = state.inboxes.entry(id.clone()).or_default();
                    queue.push_back(envelope.clone());
                    *state.inbox_bytes.entry(id.clone()).or_default() += bytes;
                }
                if let Some(sender) = &sender {
                    let current = state
                        .registry
                        .get_mut(&sender.id)
                        .expect("sender retained under lock");
                    *current = sender.clone();
                }
                if let Some(question) = &question {
                    state
                        .questions
                        .insert(question.id.clone(), question.clone());
                }
                let State {
                    questions,
                    held_messages,
                    blocked_defaults,
                    ..
                } = state;
                if let Some(closed) = &closed {
                    closing::Closing::forget(
                        closed,
                        default_for.is_some(),
                        questions,
                        held_messages,
                        blocked_defaults,
                    );
                }
                if let Some(settled) = &settled {
                    closing::Closing::forget(
                        settled,
                        false,
                        questions,
                        held_messages,
                        blocked_defaults,
                    );
                }
            },
        );
        if let Some(error) = self.write_failure() {
            return error;
        }
        if let Some(question) = closed {
            if held {
                self.held_answers.insert(envelope.id.clone(), question);
            } else {
                self.emit(EventKind::AnswerRouted {
                    question,
                    answer: envelope.id.clone(),
                    route: agentdocker_core::AnswerRoute::Queue,
                });
            }
        }
        self.notify_humans(&envelope, &recipients);
        let subscribers = self
            .bus
            .send(Posted {
                envelope: envelope.clone(),
                topic: post,
            })
            .unwrap_or(0);
        let now = Utc::now();
        let mut readiness = agentdocker_core::SendReadiness::default();
        let blocked_sources: Vec<_> = self
            .registry
            .provider_block_ids()
            .into_iter()
            .filter_map(|id| self.registry.get(&id))
            .collect();
        for id in &recipients {
            let issue = self.registry.get(id).map_or_else(
                || Some(agentdocker_core::RecipientReadiness::unknown(id.clone())),
                |agent| {
                    if !agent.status.is_live() {
                        return agentdocker_core::RecipientReadiness::for_agent_among(
                            agent,
                            self.registry.all(),
                            now,
                        );
                    }
                    let blocked = agentdocker_core::readiness::provider_issue(
                        agent,
                        blocked_sources.iter().copied(),
                    );
                    let decision = agentdocker_core::readiness::decide_with(
                        agent,
                        now,
                        blocked,
                        self.registry.all(),
                        &|word| self.registry.resolve(word).as_ref().ok() != Some(&agent.id),
                    );
                    agentdocker_core::RecipientReadiness::from_decision(agent, &decision)
                },
            );
            readiness.observe(issue);
        }
        if let Destination::Agent(id) = &envelope.to {
            readiness.recipient_name = self.registry.get(id).map(|agent| agent.spec.name.clone());
        }
        Response::Sent {
            message: envelope.id,
            subscribers,
            recipient_readiness: Some(readiness),
        }
    }

    /// The refusal for a record that would come to work in a worktree
    /// being removed ([`State::removing`]).
    ///
    /// There is no single door a record comes back to life through, so
    /// each one asks this under the lock that commits it: a record that
    /// is made or registered ([`State::insert_record_announcing`]); a
    /// supervised process, before it is spawned and when it is committed
    /// as running ([`State::run_refusal`]: a launch, a restart, a
    /// restore, a pane, a container); a session relaunched under its
    /// ended record (`Daemon::resume_session`); a keyed conversation
    /// heard from again or joined by its proven terminal
    /// ([`State::keyed_session`], [`State::prove_keyed`]); and a restore
    /// that plans a record's return with its leases. The other side of
    /// the same care is in the removal's own look, which counts a record
    /// waiting for its restart as working there. A new way back to life
    /// has to ask this too.
    fn removal_refuses_record(&self, record: &AgentRecord) -> Option<Response> {
        if self.removing.is_empty() {
            return None;
        }
        let dir = record
            .project
            .as_ref()
            .map(|project| project.dir().to_path_buf())
            .or_else(|| record.spec.workdir.clone())?;
        let dir = project::canonical(&dir);
        let path = self.removing.keys().find(|path| dir.starts_with(path))?;
        Some(Response::error(
            ErrorCode::Conflict,
            format!(
                "{} is being removed: nobody new comes to work there",
                path.display()
            ),
        ))
    }

    /// The refusal for a claim on a path in or over a worktree being
    /// removed, or on its branch ([`State::removing`]).
    fn removal_refuses_claim(&self, resource: &ResourceKey) -> Option<Response> {
        let (path, _) = self.removing.iter().find(|(path, branch)| {
            resource.overlaps(&ResourceKey::new(format!("path:{}", path.display())))
                || branch
                    .as_ref()
                    .is_some_and(|branch| *resource == ResourceKey::new(format!("branch:{branch}")))
        })?;
        Some(Response::error(
            ErrorCode::Conflict,
            format!(
                "{} is being removed: nothing in it, nor its branch, is claimed until that has ended",
                path.display()
            ),
        ))
    }

    /// Refuse registering or teaching a provider `session_id` to a different
    /// live process when `runtime` enforces one live process per conversation
    /// (`RuntimeSpec::refuses_live_duplicate_session`) and another verified
    /// live record already holds that `(runtime, project, session_id)`.
    ///
    /// A `managed && Created` record counts only while its launch is actively
    /// in `self.launching` and within [`LAUNCH_GUARD_TIMEOUT`]. A live holder
    /// verified by pid and birth that shares the caller's pid is the caller
    /// itself and is never refused.
    pub(super) fn live_session_conflict(
        &self,
        runtime: &str,
        project_id: &ProjectId,
        session_id: &str,
        exclude_id: Option<&AgentId>,
        caller_pid: Option<u32>,
    ) -> Option<Response> {
        if !agentdocker_core::runtime::refuses_live_duplicate_session(runtime)
            || session_id.is_empty()
            || caller_pid.is_none()
        {
            return None;
        }
        let mut holders: Vec<&AgentRecord> = self
            .registry
            .live()
            .filter(|a| exclude_id != Some(&a.id))
            .filter(|a| a.spec.runtime == runtime)
            .filter(|a| a.project.as_ref().map(ProjectRef::id).as_ref() == Some(project_id))
            .filter(|a| agentdocker_core::identity::resumed_session_id(a) == Some(session_id))
            .filter(|a| a.pid != caller_pid)
            .filter(|a| {
                if a.managed && a.status == AgentStatus::Created {
                    self.launching
                        .get(&a.id)
                        .is_some_and(|started| started.elapsed() < LAUNCH_GUARD_TIMEOUT)
                } else {
                    a.pid
                        .is_some_and(|pid| verified_live_process(pid, a.process_started_at))
                }
            })
            .collect();
        holders.sort_by(|a, b| a.id.cmp(&b.id));
        let holder = holders.first().copied()?;
        Some(Response::Error {
            code: ErrorCode::Conflict,
            message: agentdocker_core::readiness::live_session_duplicate_message(holder),
            details: Some(serde_json::json!({
                "conflict": "live_session",
                "session_id": session_id,
                "agent": holder.id,
                "name": holder.spec.name,
                "attach": agentdocker_core::readiness::can_attach(holder)
                    .then(|| agentdocker_core::readiness::attach_command(holder)),
            })),
        })
    }

    fn insert_record(&mut self, record: AgentRecord) -> Response {
        self.insert_record_announcing(record, true, None)
    }

    /// [`State::insert_record`] for a registration the socket's check let
    /// through on `authorized`, which a session's resumption into an ended
    /// record must satisfy ([`acting::Authorized::fold_refusal`]).
    fn insert_record_authorized(
        &mut self,
        record: AgentRecord,
        authorized: Option<&acting::Authorized>,
    ) -> Response {
        self.insert_record_announcing(record, true, authorized)
    }

    /// `announce_start` is false where the record exists before its
    /// process does — a pane agent, whose process tmux has not been asked
    /// for yet. Announcing there would tell subscribers an agent started
    /// that might never start, and would then announce it twice when it
    /// did.
    fn insert_record_announcing(
        &mut self,
        mut record: AgentRecord,
        announce_start: bool,
        authorized: Option<&acting::Authorized>,
    ) -> Response {
        if let Some(error) = self.write_failure() {
            return error;
        }
        if let Some(refusal) = self.removal_refuses_record(&record) {
            return refusal;
        }
        if record.spec.name.is_empty() {
            record.spec.name = default_name(&record.id);
            record.spec.labels.insert(
                agentdocker_core::agent::NAME_LABEL.to_owned(),
                agentdocker_core::agent::GENERATED_NAME.to_owned(),
            );
        }
        // `role:<name>` is how a role is addressed; a name spelled that
        // way would be reached as the role or shadow it, never plainly.
        if record
            .spec
            .name
            .starts_with(agentdocker_core::agent::ROLE_PREFIX)
        {
            return Response::error(
                ErrorCode::Invalid,
                "an agent's name cannot start with `role:`; that is how a role is addressed",
            );
        }
        // One process, one agent.
        //
        // `adopt` has always held to that and refuses a pid it already
        // knows. Self-registration did not, and Claude Code registers
        // twice: its hooks adapter as `claude-<session>` and the MCP
        // server it launches as `claude-code-<pid>`, both giving the
        // same pid. One session appeared as two agents, each half
        // reporting to a different row — so the MCP-side row was
        // permanently idle while the hooks-side row did the work, and
        // a message sent to one never reached the other.
        //
        // Four things have to agree, and each one is load-bearing.
        //
        // The start time goes with the pid because pids are reused: an
        // old record and a new process that happens to land on its
        // number are not the same process, and folding them would hand
        // a stranger somebody else's identity. It must also be *known*
        // — two unreadable start times are not evidence of anything,
        // and `None == None` would have coalesced on no evidence at all.
        //
        // The runtime and the project go with them because sharing a
        // process is not the same as being the same agent: a host that
        // runs several sessions in one process would otherwise have
        // them all collapse into whichever registered first. Project
        // rather than workdir, because the two halves disagree about
        // the workdir the moment a session changes directory — the
        // hooks adapter reports where the session is now and the MCP
        // server reports where it was launched — while both still
        // resolve to the same project. (The checkout came back in to tell
        // linked worktrees apart; it decides only where a side names no
        // session — see `identity::same_registration`.)
        let adopted = record
            .spec
            .labels
            .get("adopted")
            .is_some_and(|v| v == "true");
        // Every candidate, not the first one the map yields. A
        // registration that names no session matches any session in the
        // same process — that is what lets an MCP server join its hooks
        // half — so once a process holds two sessions there are two
        // candidates and no way to tell which this transport belongs
        // to. Picking one by iteration order would hand it a different
        // identity depending on the day. Two candidates means the
        // question is unanswerable, so it gets its own record and the
        // ambiguity is said out loud rather than resolved by luck.
        let mut candidates = self
            .registry
            .live()
            .filter(|a| same_agent(a, &record))
            .map(|a| a.id.clone())
            .collect::<Vec<_>>();
        candidates.sort();
        let session = record
            .spec
            .labels
            .get("session_id")
            .filter(|id| !id.is_empty());
        let existing = match candidates.as_slice() {
            [only] => Some(only.clone()),
            [] => None,
            // A registration that names its session matches the records
            // that name the same session, wherever each is, and a
            // transport in its own checkout that names none yet. A record
            // that names the session is the session's: when there is one,
            // it answers, and when there are several (one session counted
            // twice, left by a registration from a moved shell before the
            // rule above) the one that stays answers (`identity::keeper`).
            // A transport beside it is neither joined nor taught the
            // session, which would make it a second record of the session.
            // With none naming it, the candidates are transports in this
            // checkout that cannot be told apart, and are refused.
            many if session.is_some() => {
                let named = many
                    .iter()
                    .filter_map(|id| self.registry.get(id))
                    .filter(|a| {
                        a.spec
                            .labels
                            .get("session_id")
                            .is_some_and(|id| !id.is_empty())
                    });
                match agentdocker_core::identity::keeper(named, |a| {
                    self.live_subscribers.get(&a.id).is_some_and(|n| *n > 0)
                }) {
                    Some(kept) => Some(kept.id.clone()),
                    None => {
                        return Response::error(
                            ErrorCode::Invalid,
                            format!(
                                "this process already has {} agents in this checkout that name \
                                 no session, so which one is this session's cannot be told",
                                many.len()
                            ),
                        );
                    }
                }
            }
            many => {
                // Refused, not resolved and not given a record of its
                // own. A third sessionless record would be another
                // wildcard: it names no session, so it would match every
                // future session in this process too and breed more
                // duplicates. The caller is told to name its session,
                // because it is the only one that can know.
                return Response::error(
                    ErrorCode::Invalid,
                    format!(
                        "this process already has {} agents in different sessions and this \
                         registration names none, so which one it belongs to cannot be told; \
                         register with a session_id label",
                        many.len()
                    ),
                );
            }
        };
        if let Some(id) = existing {
            if adopted {
                return Response::error(ErrorCode::Invalid, "pid is already registered");
            }
            if let Some(session_id) = session
                && let Some(joined) = self.registry.get(&id)
                && joined
                    .spec
                    .labels
                    .get("session_id")
                    .is_none_or(|existing_session| existing_session.is_empty())
                && let Some(project_id) = joined
                    .project
                    .as_ref()
                    .or(record.project.as_ref())
                    .map(ProjectRef::id)
                && let Some(refusal) = self.live_session_conflict(
                    &joined.spec.runtime,
                    &project_id,
                    session_id,
                    Some(&id),
                    record.pid,
                )
            {
                return refusal;
            }
            // Joined, it may resume an ended record of the session it is
            // shown: which the registration must be allowed, before anything
            // is written.
            let mut resume = true;
            if let Some(authorized) = authorized {
                let mut joined = self.registry.get(&id).cloned().expect("just found");
                let learns = joined
                    .spec
                    .labels
                    .get("session_id")
                    .is_none_or(|session| session.is_empty())
                    && session.is_some();
                if learns && let Some(session) = session.cloned() {
                    joined.spec.labels.insert("session_id".to_owned(), session);
                }
                let ended = self.fold_targets(&joined);
                if let Some(refusal) = authorized.fold_refusal(self, &ended) {
                    // Taught the session now, the record would become its
                    // ended lives on the registration's word alone. One that
                    // already named it is answered as it is, and its ended
                    // lives are left as they are.
                    if learns {
                        return refusal;
                    }
                    resume = false;
                }
            }
            // The record takes on the session it has just been shown,
            // and this is not bookkeeping — without it the rule is not
            // transitive and two sessions collapse into one.
            //
            // Only the hooks adapter names a session, so an MCP-first
            // record has none, and "absent on one side is not a
            // mismatch" is what lets its hooks half join. Left that way,
            // the record still names no session afterwards, so the
            // *next* session in the same process matches it too and
            // adopts the same identity. Learning the first verified
            // session id closes it: the second session then disagrees
            // with a session that is present, and gets its own record.
            let learned = record
                .spec
                .labels
                .get("session_id")
                .filter(|id| !id.is_empty())
                .cloned();
            // An empty label is an absent one. A record carrying
            // `session_id: ""` would otherwise count as already knowing
            // whose it is and never learn, leaving the wildcard open.
            let (named, unprofiled) = self.registry.get(&id).map_or((None, false), |a| {
                let label = |key: &str| a.spec.labels.get(key).filter(|v| !v.is_empty()).cloned();
                (
                    label("session_id"),
                    label(agentdocker_core::agent::PROFILE_LABEL).is_none(),
                )
            });
            // The verified profile its registration carries, where the
            // record has none. One already bound to this very session
            // learns it as well: left half-keyed, it stays a record that
            // the server running its conversation may not act as.
            let profile = record
                .spec
                .labels
                .get(agentdocker_core::agent::PROFILE_LABEL)
                .filter(|profile| unprofiled && !profile.is_empty())
                .cloned();
            let bound = match (learned, named) {
                (Some(session), None) => Some(session),
                (Some(session), Some(named)) if session == named && profile.is_some() => {
                    Some(session)
                }
                _ => None,
            };
            if let Some(session) = bound {
                // One commit, then memory. The row and the event that
                // announces it go into a single transaction — written
                // separately there is a window where the record says one
                // thing and the log another, and a crash inside it lets
                // the next restart decide which. Memory is updated only
                // once the store has taken both, so a storage failure is
                // an error the caller sees rather than a divergence that
                // is resolved later by forgetting whose session this was.
                let mut updated = self.registry.get(&id).cloned().expect("just found");
                updated
                    .spec
                    .labels
                    .insert("session_id".to_owned(), session.clone());
                // With the profile, so the conversation's key is whole on
                // the record.
                if let Some(profile) = profile {
                    updated
                        .spec
                        .labels
                        .insert(agentdocker_core::agent::PROFILE_LABEL.to_owned(), profile);
                }
                // The session's own configuration directory, as the half
                // that binds the session sees it in its environment, where
                // the record does not say one yet.
                let config_label = agentdocker_core::team::CONFIG_DIR_LABEL;
                if let Some(dir) = record.spec.labels.get(config_label)
                    && !dir.is_empty()
                    && !updated.spec.labels.contains_key(config_label)
                {
                    updated
                        .spec
                        .labels
                        .insert(config_label.to_owned(), dir.clone());
                }
                let event = Event::new(
                    EventKind::AgentSessionBound {
                        agent: id.clone(),
                        session,
                    },
                    Utc::now(),
                );
                let _ = self.transition(
                    "session binding",
                    event,
                    |store, event| store.agent_transition(&updated, event),
                    |state| {
                        *state.registry.get_mut(&id).expect("just found") = updated.clone();
                    },
                );
                if let Some(error) = self.write_failure() {
                    return error;
                }
            }
            if let Some(error) = self.learn_model(&id, &record.spec) {
                return error;
            }
            let agent = self.registry.get(&id).cloned().expect("just found");
            return Response::Agent {
                agent: if resume {
                    self.resume_session(agent)
                } else {
                    agent
                },
            };
        }
        // Refuse a different live process claiming a conversation already live
        // under another record before checking ended folds or inserting.
        if let Some(session_id) = session
            && let Some(project_id) = record.project.as_ref().map(ProjectRef::id)
            && let Some(refusal) = self.live_session_conflict(
                &record.spec.runtime,
                &project_id,
                session_id,
                None,
                record.pid,
            )
        {
            return refusal;
        }
        // A fresh record that would resume an ended one: the registration
        // must be allowed that, before the record is made.
        if let Some(authorized) = authorized {
            let ended = self.fold_targets(&record);
            if let Some(refusal) = authorized.fold_refusal(self, &ended) {
                return refusal;
            }
        }
        // Only guided registrations and card starts request numbering.
        // Explicit run names (including Agentfile keys) still get NameTaken.
        use agentdocker_core::agent::{CHOSEN_NAME, NAME_LABEL, TOOL_NAME};
        let label = record.spec.labels.get(NAME_LABEL).map(String::as_str);
        if matches!(label, Some(TOOL_NAME)) || (!record.managed && label == Some(CHOSEN_NAME)) {
            let requested = record.spec.name.clone();
            self.free_name(&mut record, &[]);
            // Run policy is keyed by name. A numbered card launcher must
            // pass it under the final name too, before insertion and spawn.
            if record.managed
                && record.spec.name != requested
                && let Some(refusal) = self.run_refusal(&record)
            {
                return refusal;
            }
        }
        if let Err(err) = self.registry.insert(record.clone()) {
            return registry_error(err);
        }
        if self.persist("agent", |store| store.upsert_agent(&record)) != Persisted::Committed {
            self.registry.remove(&record.id);
            return self.write_failure().expect("a refused write has a reason");
        }
        self.emit(EventKind::AgentCreated {
            agent: record.id.clone(),
            name: record.spec.name.clone(),
            project: record.project.as_ref().map(ProjectRef::id),
        });
        if !record.managed && announce_start {
            self.emit(EventKind::AgentStarted {
                agent: record.id.clone(),
                pid: record.pid,
            });
        }
        if let Some(project) = &record.project {
            let mut what = String::from("joined");
            let mut details: Vec<String> = Vec::new();
            if let Some(worktree) = &project.worktree {
                details.push(format!(
                    "worktree {}",
                    worktree
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ));
            }
            if let Some(branch) = record.vcs.as_ref().and_then(|v| v.branch.clone()) {
                details.push(format!("branch {branch}"));
            }
            if !details.is_empty() {
                what.push_str(&format!(" ({})", details.join(", ")));
            }
            // Seed the newcomer's cursor: a finished namesake's, so a resumed
            // session continues where it left off, else recent history.
            let now = Utc::now();
            let project_id = project.id();
            let donor = cursor_donor(self.registry.all(), &record.spec.name, &project_id, now)
                .map(|donor| donor.id.as_str().to_owned());
            let seed = match donor.and_then(|donor| self.cursor(&donor, &project_id)) {
                Some(seq) => seq,
                None => initial_cursor(self.ring(&project_id).entries.make_contiguous(), now),
            };
            self.move_cursor(record.id.as_str(), &project_id, seed);
            self.journal_event(&record, JournalKind::Join, what);
        }
        if let Some(error) = self.write_failure() {
            return error;
        }
        let new = record.id.clone();
        let agent = self.resume_session(record);
        // A session that took up its own earlier record carries on with its
        // own queue; only one new to the project is caught up.
        if agent.id == new {
            self.catch_up(&agent);
        }
        Response::Agent { agent }
    }

    /// A session that opens in a project shortly after the person said
    /// something to everyone there gets it as its first input: the person
    /// should not have to know which sessions were open the moment they
    /// spoke. Only the person's messages to that project's everyone room
    /// in the last hour count, never a pause or resume notice, and never
    /// twice: a record that shares a session or a process with another
    /// already had its chance. A queue without room is caught up as far as
    /// it has room, and the session is never refused for it.
    fn catch_up(&mut self, record: &AgentRecord) {
        if humans::is_human(record) || self.write_failure().is_some() {
            return;
        }
        let Some(project) = record.project.as_ref().map(ProjectRef::id) else {
            return;
        };
        let session = record
            .spec
            .labels
            .get("session_id")
            .filter(|id| !id.is_empty());
        let process = record.pid.map(|pid| (pid, record.process_started_at));
        let twin = self.registry.all().any(|other| {
            other.id != record.id
                && (session.is_some_and(|id| other.spec.labels.get("session_id") == Some(id))
                    || process.is_some_and(|process| {
                        other.pid.map(|pid| (pid, other.process_started_at)) == Some(process)
                    }))
        });
        if twin {
            return;
        }
        let conversation = agentdocker_core::ConversationId::everyone(&project);
        let Ok(recent) = self.store.history(&conversation, None, CATCH_UP_MESSAGES) else {
            return;
        };
        let since = Utc::now() - CATCH_UP_WINDOW;
        let queue = self.inboxes.get(&record.id);
        let queued: HashSet<&MessageId> = queue.into_iter().flatten().map(|m| &m.id).collect();
        let mut count = queue.map_or(0, VecDeque::len);
        let mut bytes = self.inbox_bytes.get(&record.id).copied().unwrap_or(0);
        let mut messages = Vec::new();
        for archived in recent {
            let envelope = archived.envelope;
            if envelope.sent_at < since
                || pause::reserved_message_kind(&envelope.kind)
                || queued.contains(&envelope.id)
                || !self.is_human_id(&AgentId::from(envelope.from.as_str()))
            {
                continue;
            }
            let size = message_bytes(&envelope);
            if count >= INBOX_CAPACITY || bytes + size > INBOX_BYTES {
                break;
            }
            count += 1;
            bytes += size;
            messages.push(envelope);
        }
        drop(queued);
        if messages.is_empty() {
            return;
        }
        let event = Event::new(
            EventKind::MessagesCaughtUp {
                agent: record.id.clone(),
                messages: messages.iter().map(|m| m.id.clone()).collect(),
            },
            Utc::now(),
        );
        let _ = self.transition(
            "catch-up",
            event,
            |store, event| store.enqueue_late(&record.id, &messages, INBOX_CAPACITY, event),
            |state| {
                for message in &messages {
                    *state.inbox_bytes.entry(record.id.clone()).or_default() +=
                        message_bytes(message);
                    state
                        .inboxes
                        .entry(record.id.clone())
                        .or_default()
                        .push_back(message.clone());
                }
            },
        );
    }

    /// What a joining half of `id`'s session states of its provider and
    /// model, where the record states none: whichever half registers first
    /// owns the record, and the one that states a model may come second. A
    /// half that contradicts what the record states teaches it nothing, so
    /// the two are never a mixture nobody stated. Nor does any half teach one
    /// the daemon launched: its next run is launched from the same `spec`,
    /// which would carry what was stated of this run alone into that one.
    /// A refusal when it could not be kept.
    fn learn_model(&mut self, id: &AgentId, joining: &AgentSpec) -> Option<Response> {
        let stated = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        let (provider, model) = (stated(&joining.provider), stated(&joining.model));
        let mut updated = self.registry.get(id).cloned()?;
        if updated.launched_from_spec() {
            return None;
        }
        let differs = |kept: &Option<String>, said: &Option<String>| {
            kept.is_some() && said.is_some() && kept != said
        };
        if differs(&updated.spec.provider, &provider) || differs(&updated.spec.model, &model) {
            return None;
        }
        let provider = updated.spec.provider.clone().or(provider);
        let model = updated.spec.model.clone().or(model);
        if provider == updated.spec.provider && model == updated.spec.model {
            return None;
        }
        updated.spec.provider = provider.clone();
        updated.spec.model = model.clone();
        let event = Event::new(
            EventKind::AgentModelStated {
                agent: id.clone(),
                provider,
                model,
            },
            Utc::now(),
        );
        let _ = self.transition(
            "model stated",
            event,
            |store, event| store.agent_transition(&updated, event),
            |state| {
                *state.registry.get_mut(id).expect("just found") = updated.clone();
            },
        );
        self.write_failure()
    }

    /// A session that came back as a new process takes up the record it
    /// ended with. The hooks adapter vouches for the session (its
    /// `session_id` label), the rule in core says which ended records held
    /// it, and then — as `resume_input` does for a bound provider — the
    /// one that ended last stays canonical and takes the new process: its
    /// id, its conversations, its cursor and what was still queued for it
    /// carry on; the fresh record and any earlier ended record of the
    /// session are retired into it, their queues joining in durable sequence
    /// order with each message once, the documents that named them
    /// rewritten, aliases that pointed at them flattened, and their ids
    /// becoming aliases. The store plans and writes it as one transaction
    /// with the event; memory follows. Anything that does not qualify — a
    /// record whose process is still there, one that holds leases,
    /// is waiting on something, has stale changes owed to
    /// it, has a live subscriber, has ambiguous observations, or a
    /// store that cannot say or refuses the rewrite — leaves the fresh
    /// record as it is.
    /// The ended records `fresh` would resume, the one that stays first
    /// ([`agentdocker_core::identity::resumed_session`]): none for a record
    /// whose receiver may already have offered its queue head, that names no
    /// session or has no process. Whether each record's process is gone, and
    /// what it holds, [`State::resume_session`] decides next.
    fn fold_targets(&self, fresh: &AgentRecord) -> Vec<AgentRecord> {
        // An initialized receiver may already have offered its queue head.
        // Folding older backlog ahead of that offer would reorder delivery.
        // Before initialization, channel ownership is also locked by provider
        // process generation so changing an agent ID cannot admit a second MCP.
        if fresh.terminal_reconnect
            || fresh.input_delivery.is_some()
            || fresh.pid.is_none()
            || fresh
                .spec
                .labels
                .get("session_id")
                .is_none_or(|id| id.is_empty())
        {
            return Vec::new();
        }
        agentdocker_core::identity::resumed_session(self.registry.all(), fresh)
            .into_iter()
            .cloned()
            .collect()
    }

    fn resume_session(&mut self, fresh: AgentRecord) -> AgentRecord {
        let ended = self.fold_targets(&fresh);
        let Some((prior, earlier)) = ended.split_first() else {
            return fresh;
        };
        let (Some(pid), Some(session)) = (fresh.pid, fresh.spec.labels.get("session_id").cloned())
        else {
            return fresh;
        };
        // Ended on a record is not enough: the process it named must be
        // gone, or this is two lives of one session at once. Likewise, any
        // transient PTY controller binding on an ended record must belong to
        // a dead controller before it is cleared on fold.
        let mut unbound_ids = Vec::new();
        for record in earlier.iter().chain(std::iter::once(prior)) {
            if record.pid.is_some_and(|old| {
                procinfo::alive(old) && same_process(old, record.process_started_at)
            }) {
                return fresh;
            }
            if let Some(binding) = &record.input_binding {
                if binding::is_running(&binding.controller) {
                    return fresh;
                }
                unbound_ids.push(record.id.clone());
            }
        }
        // Nothing any folded record did is lost: one that holds leases,
        // waits on a lease, has stale changes
        // owed to it or has somebody subscribed to it keeps its own record.
        // Observations and eligible channel memberships join transactionally
        // in plan_fold; a rewrite that would create a self-review refuses.
        // Fail closed on unreadable observations, including the canonical
        // record: malformed storage must still disable coordination.
        let mut folded: Vec<&AgentRecord> = vec![&fresh];
        folded.extend(earlier);
        for record in folded.iter().copied().chain(std::iter::once(prior)) {
            if self
                .store_read("reads", |store| {
                    store.document::<Vec<agentdocker_core::ReadMark>>("reads", record.id.as_str())
                })
                .is_none()
            {
                return fresh;
            }
        }
        for record in &folded {
            if !self.leases.by_holder(&record.id).is_empty()
                || self.waiting.waiting_for(&record.id).is_some()
                || self.pending_stale.contains_key(&record.id)
                || self.stale_outstanding.contains_key(&record.id)
                || self
                    .live_subscribers
                    .get(&record.id)
                    .is_some_and(|n| *n > 0)
            {
                return fresh;
            }
        }
        let now = Utc::now();
        let mut canonical = prior.clone();
        // A session learned late can fold a named launcher onto an older
        // generated record. A name chosen on the earlier record wins.
        if prior.name_is_generated()
            && fresh
                .spec
                .labels
                .get(agentdocker_core::agent::NAME_LABEL)
                .is_some_and(|kind| kind == agentdocker_core::agent::CHOSEN_NAME)
        {
            agentdocker_core::agent::LaunchName {
                base: fresh.spec.name.clone(),
                generated: false,
            }
            .apply(&mut canonical.spec);
        }
        canonical.pid = Some(pid);
        canonical.process_started_at = fresh.process_started_at;
        canonical.process_group = fresh.process_group;
        canonical.status = fresh.status.clone();
        // The fresh process's run, under the record that stays, with its
        // own stop evidence: whatever stop the record's last run had is
        // not this one's.
        canonical.take_stop(&fresh);
        canonical.ending = fresh.ending;
        // And with what its own launch stated of its provider and model.
        canonical.terminal_reconnect = false;
        canonical.take_model(&fresh);
        canonical.started_at = fresh.started_at;
        canonical.finished_at = None;
        canonical.last_seen = now;
        canonical.session = fresh.session.clone();
        canonical.terminal = fresh.terminal.clone();
        canonical.vcs = fresh.vcs.clone();
        canonical.reported_activity = fresh.reported_activity.clone();
        canonical.first_hand_at = fresh.first_hand_at;
        canonical.adapter_contacts = fresh.adapter_contacts.clone();
        // Registration folds durable labels, but a plug-in's missing
        // surfaces belong only to the new server process.
        if canonical.spec.runtime == "opencode" {
            let key = agentdocker_core::runtime::opencode::MISSING;
            canonical.spec.labels.insert(
                key.into(),
                fresh.spec.labels.get(key).cloned().unwrap_or_default(),
            );
        }
        canonical.queue_read = fresh.queue_read.clone();
        canonical.provider_availability = None;
        canonical.standby = fresh.standby.clone().or_else(|| {
            prior
                .standby
                .as_ref()
                .and_then(agentdocker_core::agent::Standby::carried_across_resume)
        });
        canonical.pty_channel = fresh.pty_channel.clone();
        canonical.input_binding = fresh.input_binding.clone();
        canonical.conversation = fresh.conversation.clone().or_else(|| {
            (prior.conversation.as_deref() == Some(session.as_str())).then(|| session.clone())
        });
        if canonical.spec.command.is_empty() && !fresh.spec.command.is_empty() {
            canonical.spec.command = fresh.spec.command.clone();
        }
        if !canonical.spec.allow_agentdocker_tools
            && fresh.spec.allow_agentdocker_tools
            && canonical.spec.runtime == "antigravity"
        {
            canonical.spec.allow_agentdocker_tools = true;
        }
        for (key, value) in &fresh.spec.env {
            canonical
                .spec
                .env
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        let prior_roles = prior.roles();
        let fresh_roles: Vec<String> = fresh
            .roles()
            .into_iter()
            .filter(|role| !prior_roles.contains(role))
            .map(str::to_owned)
            .collect();
        for record in &folded {
            for (key, value) in &record.spec.labels {
                if matches!(
                    key.as_str(),
                    agentdocker_core::agent::ROLE_LABEL | agentdocker_core::agent::NAME_LABEL
                ) {
                    continue;
                }
                canonical
                    .spec
                    .labels
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            for (message, at) in &record.legacy_offers {
                canonical
                    .legacy_offers
                    .entry(message.clone())
                    .or_insert(*at);
            }
        }
        let retired: Vec<AgentId> = folded.iter().map(|record| record.id.clone()).collect();
        let extra_events: Vec<EventKind> = unbound_ids
            .iter()
            .map(|agent| EventKind::InputUnbound {
                agent: agent.clone(),
                reason: "cleared dead PTY controller binding on session resume".into(),
            })
            .collect();
        let kind = EventKind::SessionResumed {
            agent: prior.id.clone(),
            retired: retired.clone(),
            session,
            pid,
        };
        let canonical = match self.commit_fold_events(
            canonical,
            &retired,
            extra_events,
            kind,
            now,
            &unbound_ids,
        ) {
            Ok(canonical) => canonical,
            Err(error) => {
                info!(agent = %prior.id, %error, "a session's return was not folded");
                return fresh;
            }
        };
        if !fresh_roles.is_empty() {
            match self.apply_role_assignment(&canonical.id, &fresh_roles, &[], &[]) {
                Ok(updated) => return updated,
                Err(response) => {
                    info!(
                        agent = %canonical.id,
                        roles = ?fresh_roles,
                        ?response,
                        "could not apply fresh record's roles after session resume"
                    );
                }
            }
        }
        canonical
    }

    /// Retire `retired` into `canonical`, which already carries what it
    /// takes from them, as one store transaction with the event `kind`, then
    /// memory the same way: their queues become its queue in durable order
    /// with each message once, the documents and aliases that named them
    /// name it, their cursors go, and questions and channel memberships in
    /// memory follow the store. Nothing changes on a refusal, which is
    /// returned.
    #[cfg(test)]
    fn commit_fold(
        &mut self,
        canonical: AgentRecord,
        retired: &[AgentId],
        kind: EventKind,
        now: chrono::DateTime<Utc>,
    ) -> Result<AgentRecord, String> {
        self.commit_fold_events(canonical, retired, Vec::new(), kind, now, &[])
    }

    fn commit_fold_events(
        &mut self,
        canonical: AgentRecord,
        retired: &[AgentId],
        extra_events: Vec<EventKind>,
        kind: EventKind,
        now: chrono::DateTime<Utc>,
        clear_controller_pins: &[AgentId],
    ) -> Result<AgentRecord, String> {
        let mut canonical = canonical;
        self.free_name(&mut canonical, retired);
        let kept = canonical.id.clone();
        let plan = self
            .store
            .plan_fold(&canonical, retired)
            .map_err(|error| error.to_string())?;
        // The one queue is the store's: durable order, each message once
        // (the same broadcast reached more than one life), so a reopen
        // delivers exactly what memory does now.
        let merged = plan.queue.clone();
        let mut events: Vec<Event> = extra_events
            .into_iter()
            .map(|extra| Event::new(extra, now))
            .collect();
        events.push(Event::new(kind, now));
        // Memory moves only on a committed write: a fenced daemon skips
        // the write and leaves the records as they were, and they stand
        // until a later attempt after the transfer folds them.
        let committed = self.commit(
            "record fold",
            events,
            |store, events| store.write_resume_events(&plan, events),
            |state, _, ()| {
                match state.registry.fold_into(retired, &kept) {
                    Ok(_) => {}
                    Err(error) => {
                        // Checked by the plan; the store has the aliases, memory
                        // must follow them.
                        error!(%error, "folding records into one");
                    }
                }
                for id in clear_controller_pins {
                    state.controller_pins.remove(id);
                }
                *state.registry.get_mut(&kept).expect("canonical record") = canonical.clone();
                let project = canonical.project.as_ref().map(ProjectRef::id);
                for id in retired {
                    state.inboxes.remove(id);
                    state.inbox_bytes.remove(id);
                    state.live_subscribers.remove(id);
                    if let Some(project) = &project {
                        // A retired record's cursor goes with it — the fresh one's
                        // freshly seeded, an earlier life's long passed; the
                        // canonical record's own continues where it left off.
                        state
                            .journal_cursors
                            .remove(&(id.as_str().to_owned(), project.clone()));
                    }
                }
                // What the store rewrote, memory rewrites the same way: a question
                // an earlier life asked is the canonical record's to cancel now,
                // channel membership names the record that is, and active release
                // requests and held messages carry the canonical identity.
                for question in state.questions.values_mut() {
                    if retired.iter().any(|id| id.as_str() == question.from) {
                        question.from = kept.to_string();
                    }
                    if let agentdocker_core::Destination::Agent(to) = &mut question.to
                        && retired.contains(to)
                    {
                        *to = kept.clone();
                    }
                }
                for request in state.release_requests.values_mut() {
                    if retired.contains(&request.requester) {
                        request.requester = kept.clone();
                    }
                    if retired.contains(&request.holder) {
                        request.holder = kept.clone();
                    }
                }
                for held in state.held_messages.values_mut() {
                    if retired.iter().any(|id| id.as_str() == held.envelope.from) {
                        held.envelope.from = kept.to_string();
                    }
                    if let agentdocker_core::Destination::Agent(to) = &mut held.envelope.to
                        && retired.contains(to)
                    {
                        *to = kept.clone();
                    }
                }
                for channel in state.channels.values_mut() {
                    for member in &mut channel.members {
                        if retired.contains(member) {
                            *member = kept.clone();
                        }
                    }
                    let mut seen = HashSet::new();
                    channel.members.retain(|id| seen.insert(id.clone()));
                    if let Some(opened_by) = &mut channel.opened_by
                        && retired.contains(opened_by)
                    {
                        *opened_by = kept.clone();
                    }
                    for review in &mut channel.reviews {
                        if retired.contains(&review.by) {
                            review.by = kept.clone();
                        }
                        if retired.contains(&review.of) {
                            review.of = kept.clone();
                        }
                    }
                }
                let moved: usize = merged.iter().map(message_bytes).sum();
                state
                    .inboxes
                    .insert(kept.clone(), merged.into_iter().collect());
                state.inbox_bytes.insert(kept.clone(), moved);
                // Anything retired that the daemon had created a worktree for is the
                // canonical record's worktree now.
                for creator in state.worktree_creators.values_mut() {
                    if retired.contains(creator) {
                        *creator = kept.clone();
                    }
                }
                // Stale notices owed for the observations that just joined are owed
                // to the canonical record; one still queued moved with the queue.
                for id in retired {
                    if let Some(pending) = state.pending_stale.remove(id) {
                        let owed = state.pending_stale.entry(kept.clone()).or_default();
                        for (path, change) in pending {
                            if owed.get(&path).is_none_or(|known| known.at < change.at) {
                                owed.insert(path, change);
                            }
                        }
                    }
                    if let Some(message) = state.stale_outstanding.remove(id) {
                        state
                            .stale_outstanding
                            .entry(kept.clone())
                            .or_insert(message);
                    }
                }
            },
        );
        if committed != Persisted::Committed {
            return Err("the store did not take the fold".into());
        }
        Ok(canonical)
    }

    /// Whether two stored or acting identity strings refer to the same
    /// canonical identity after resolving `identity_alias` records.
    pub(super) fn same_identity(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let a_id = AgentId::from(a);
        let b_id = AgentId::from(b);
        self.registry.canonical_id(&a_id) == self.registry.canonical_id(&b_id)
    }
}

/// One publication on the message bus: the message, and for a topic
/// message where the topic log keeps it, so a subscriber can be told its
/// sequence and asked whether it may see it.
#[derive(Clone, Debug)]
pub struct Posted {
    pub envelope: Envelope,
    pub topic: Option<agentdocker_core::TopicPost>,
}

impl From<Envelope> for Posted {
    fn from(envelope: Envelope) -> Self {
        Self {
            envelope,
            topic: None,
        }
    }
}

/// A live view of messages. Both replay and newly streamed addressed messages
/// remain in the durable inbox until explicitly acknowledged; kept topic
/// messages remain in the topic log, replayed again until acknowledged.
pub struct Subscription {
    daemon: Arc<Daemon>,
    agent: Option<AgentId>,
    /// The agent's project when it subscribed, for `project:` deliveries.
    project: Option<ProjectId>,
    /// The project its topic traffic is confined to
    /// ([`agentdocker_core::topic::scope`]), for live and replay alike.
    scope: Option<ProjectId>,
    topics: Vec<String>,
    backlog: Vec<Envelope>,
    replay: crate::store::topics::TopicReplay,
    seen: HashSet<MessageId>,
}

impl Subscription {
    /// Unacknowledged messages present when this stream opened.
    pub fn take_backlog(&mut self) -> Vec<Envelope> {
        std::mem::take(&mut self.backlog)
    }

    /// The kept topic messages this stream replays, oldest first, each
    /// with its sequence, and how many its bounds left out.
    pub(crate) fn take_topic_replay(&mut self) -> crate::store::topics::TopicReplay {
        std::mem::take(&mut self.replay)
    }

    pub fn wants(&self, posted: &Posted) -> bool {
        let envelope = &posted.envelope;
        if self.seen.contains(&envelope.id) {
            return false;
        }
        match &envelope.to {
            Destination::Agent(id) => self.agent.as_ref() == Some(id),
            Destination::Broadcast => self
                .agent
                .as_ref()
                .is_none_or(|me| me.as_str() != envelope.from),
            Destination::Project(project) => {
                self.project.as_ref() == Some(project)
                    && self
                        .agent
                        .as_ref()
                        .is_some_and(|me| me.as_str() != envelope.from)
            }
            // Membership decides, not a subscription pattern: an agent put
            // in a channel hears it without having asked. Read outside any
            // state lock, from the stream loop.
            Destination::Channel(channel) => self.agent.as_ref().is_some_and(|me| {
                me.as_str() != envelope.from
                    && lock(&self.daemon.state)
                        .channel_members(channel)
                        .contains(me)
            }),
            Destination::Topic(topic) => {
                self.topics
                    .iter()
                    .any(|pattern| topic_matches(pattern, topic))
                    && agentdocker_core::topic::visible(
                        posted.topic.as_ref().and_then(|post| post.project.as_ref()),
                        self.scope.as_ref(),
                    )
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(agent) = &self.agent {
            self.daemon.unsubscribe(agent);
        }
    }
}

/// `route`'s future, made and boxed here, so that the frame awaiting it
/// holds a box and none of the future's own slots.
fn routed<'a, F>(
    route: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + 'a>>
where
    F: std::future::Future<Output = Response> + Send + 'a,
{
    Box::pin(route())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod leak_detector_proof {
    /// Deliberately orphans a process that holds this test's output
    /// pipe. Ignored, so it never runs in the suite; run it by name to
    /// confirm the leak detector still fails a genuine leak:
    ///
    /// ```text
    /// cargo nextest run -p agentd -E 'test(a_real_leak_is_still_caught)' --run-ignored all
    /// ```
    #[test]
    #[ignore = "proves the leak detector works; leaves a process for 30s on purpose"]
    fn a_real_leak_is_still_caught() {
        // Deliberately never reaped: an orphan holding this test's
        // output pipe is exactly what is being demonstrated, and
        // waiting for it would defeat the point.
        #[allow(clippy::zombie_processes)]
        let _orphan = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
    }
}
