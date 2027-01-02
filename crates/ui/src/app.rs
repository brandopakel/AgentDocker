//! The window: what it shows, how it asks the daemon, and how it keeps
//! up. Requests run on a worker thread and the event stream on another;
//! both hand results to the UI thread through a channel and ask for a
//! repaint, so the window never blocks on the socket.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

mod activity_meter;
mod agent_dock;
mod alerts;
mod board;
mod card_keys;
mod chip;
mod forms;
mod icons;
#[cfg(test)]
mod interaction;
mod link;
pub(crate) mod logos;
mod menu;
mod messages;
mod motion;
mod naming;
mod navigation;
mod palette;
pub(crate) mod panes;
mod plans;
mod project_chat;
pub(crate) mod queue;
mod recovery;
mod remote;
mod route;
mod secret_reviews;
mod send_readiness;
mod sessions;
mod shell;
mod signal;
pub(crate) mod style;
mod todo;
mod tools_view;
mod usage;
mod view;
use queue::{Receiver as CommandReceiver, Sender as CommandSender};
pub use shell::Message;
use std::time::{Duration, Instant};

use crate::wake::Wake;
use agentdocker_core::journal::ago;
use agentdocker_core::{
    Activity, AgentActivity, AgentRecord, DiscoveredProcess, Event, EventKind, JournalEntry, Lease,
    MessageId, ProjectRef, Question, Request, Response, RuntimeInfo,
};
use anyhow::Context;
use chrono::Utc;

use crate::client::{Client, RemoteError};
use crate::terminal::{Status, Terminal};
use alerts::Source;
use menu::Menu;

/// How often agents, leases and discovered processes are re-read.
const REFRESH: Duration = Duration::from_secs(2);
/// How often the runtime inventory is re-read (it asks each CLI).
const RUNTIMES_REFRESH: Duration = Duration::from_secs(30);
const JOURNAL_WINDOW: usize = 200;
/// How many entries of an *Earlier* group (ended sessions, earlier
/// conversations) show at once; *Show older* adds a page.
const EARLIER_PAGE: usize = 8;
/// One page of a conversation's archive, and of a thread's replies.
const HISTORY_PAGE: usize = 200;
/// The most of one conversation's archive the window keeps: the daemon's
/// own per-conversation cap, so paging back never runs past what the window
/// can hold. Beyond it (a daemon with a larger cap) the earliest go and
/// earlier pages can be asked for again.
const HISTORY_KEEP: usize = 5_000;
/// How many conversations' archives the window keeps.
const HISTORY_CONVERSATIONS: usize = 32;
/// The most replies one thread is read to, the archive's own cap.
const THREAD_CAP: usize = 5_000;
const CONSOLE_BYTES: usize = 256 * 1024;
pub(crate) const MESSAGE_CAPACITY: usize = 64;
const CONSOLE_HISTORY_COMMANDS: usize = 100;
const CONSOLE_HISTORY_BYTES: usize = 64 * 1024;
/// How long a console command may run. Long enough for anything that
/// finishes, short enough that `watch` or `logs -f` — which never do —
/// give the worker thread back.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a Stop stays armed after the first click. Long enough to
/// read what the button now says, short enough that the intent behind it
/// has not gone stale.
const CONFIRM_WITHIN: Duration = Duration::from_secs(5);

/// How long the status line keeps saying the last thing that happened.
/// Nothing lives only there — a failed setup keeps its plan, a lost
/// socket has its own indicator — so letting it go is safe, and a line
/// that never expires is a line the eye stops reading.
const STATUS_FOR: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Chat,
    Agents,
    Board,
    /// Every project's cards that wait on the person or their agents.
    Todo,
    /// A project's plans and files.
    Plans,
    Usage,
    Questions,
    Terminal,
    Console,
    Runtimes,
    Journal,
    Leases,
    Settings,
    Desktop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectorTunnel {
    Tailscale,
    Cloudflared,
}

impl ConnectorTunnel {
    fn argument(self) -> &'static str {
        match self {
            Self::Tailscale => "tailscale",
            Self::Cloudflared => "cloudflared",
        }
    }
}

/// What the worker is asked to do.
#[derive(Debug)]
enum Cmd {
    Agents,
    Leases,
    Runtimes,
    /// Whether the remote connector is serving here (its status file).
    Connector,
    ConnectorEnable(ConnectorTunnel),
    Discovered,
    Journal(String, String),
    Inbox,
    Activity,
    /// Where one of the person's messages stands with each agent it went to.
    Delivery(agentdocker_core::MessageId),
    /// The selected project's board.
    /// The selected project's board: a page from `offset`, `limit`
    /// cards at most (a refresh asks for as many as are on view), for
    /// the ask numbered `request`, which is what its reply answers to.
    Tasks {
        project: String,
        request: u64,
        offset: usize,
        limit: usize,
    },
    /// The selected project's usage report: what the providers said,
    /// one row per `by`, over the window `since`.
    Usage {
        project: String,
        request: remote::Ask,
        since: &'static str,
        by: agentdocker_core::usage::report::Group,
    },
    /// Every agent's tokens over the last day, for the session rows.
    AgentTokens,
    /// An agent's branch against the main folder's.
    ReviewBranch(String, remote::Ask),
    /// Merge an agent's branch at the head the person looked at.
    MergeBranch {
        agent: String,
        head: String,
    },
    /// Remove an ended session's own worktree.
    WorktreeRemove(String),
    /// The person files a card.
    TaskCreate {
        project: String,
        /// Which filing this is, so a late reply cannot clear a newer
        /// draft or be taken for it.
        request: u64,
        title: String,
        acceptance: String,
        column: agentdocker_core::Column,
        /// The lane by slug, and the board, when the person chose them.
        lane: Option<String>,
        board: Option<String>,
    },
    /// The person moves a card to a lane, beside a card, with a word.
    TaskMove {
        task: agentdocker_core::TaskId,
        to: String,
        before: Option<agentdocker_core::TaskId>,
        comment: Option<String>,
    },
    /// The person changes what a card says or who holds it.
    TaskEdit {
        task: agentdocker_core::TaskId,
        change: CardChange,
        /// The editor opening a text save came from; none for a click.
        draft: Option<u64>,
    },
    TaskArchive(agentdocker_core::TaskId),
    /// The person says something on a card.
    TaskComment {
        task: agentdocker_core::TaskId,
        body: String,
    },
    /// One card in full, for its open detail.
    TaskDetail(agentdocker_core::TaskId, remote::Ask),
    /// A project's boards.
    Boards(String),
    /// A board's lanes reshaped, or a new board, for a project.
    BoardSave {
        project: String,
        board: agentdocker_core::Board,
    },
    BoardCreate {
        project: String,
        name: String,
        template: String,
    },
    /// Every card in a lane off the board.
    TaskArchiveLane {
        project: String,
        board: String,
        lane: String,
    },
    /// A project's tags, rules, plans and files.
    Workspace(String),
    /// A project's memories that answer the words.
    MemorySearch {
        project: String,
        query: String,
    },
    /// Keep the person's memory in a project; its text is the draft sent.
    MemoryAdd {
        project: String,
        text: String,
    },
    /// A project's roles to give.
    Palette(String),
    /// A change to the board's model (a tag, a rule, a plan, a file, an
    /// agent started on a card); what it touched is read again after.
    BoardAct {
        project: String,
        request: Box<Request>,
    },
    /// Every project's open cards, for To-do, and which ask this is.
    Todo(remote::Ask),
    /// A plan written; its answer opens it. `save` is the number the
    /// draft it was written from knows it by.
    PlanSave {
        save: u64,
        request: Box<Request>,
    },
    /// One plan in full.
    PlanGet(String),
    /// A project file's bytes, written to a private temporary folder and
    /// opened with the system's app for it.
    FileOpen(String),
    /// A file from disk kept in the project, linked to a card when named.
    FileUpload {
        project: String,
        path: std::path::PathBuf,
        task: Option<agentdocker_core::TaskId>,
    },
    /// The projects that are paused, and why.
    Pauses,
    /// The person tells a project's agents to hold, with the reason.
    Pause {
        request: PauseRequest,
        reason: String,
    },
    /// The person lifts a project's pause.
    ResumeProject(PauseRequest),
    SessionLog(String, remote::Ask),
    /// Ask which daemon serves: its version and the executable it runs.
    Ping,
    /// Give a live session the name a person typed.
    Rename(String, String),
    /// Restart the daemon through the CLI beside this app, which starts
    /// the installed release.
    RestartDaemon,
    /// Register the person at the keyboard, so agents can address them.
    Me,
    Questions,
    Answer(MessageId, String),
    /// The options picked on a question, by label, and the person's own
    /// words for its Other, sent as written.
    AnswerChoices(MessageId, Vec<String>, Option<String>),
    SecretReviews,
    /// Where each agent's restart stands, read for this generation of the
    /// app's restart views.
    Restarts(u64),
    SecretAnswer(String, agentdocker_core::secret::SecretAnswers),
    SecretCancel(String),
    DismissMessages(Vec<MessageId>),
    Adopt(u32),
    AdoptAll,
    Stop(String),
    ResumeProvider(String, chrono::DateTime<Utc>),
    /// Start a session's bound input receiver again after the daemon gave up.
    RetryController(String),
    Setup(Vec<String>),
    Desktop(Vec<String>),
    UpdateCheck,
    /// Any `agentdocker` command, so the window is not limited to the
    /// few actions that have buttons.
    Console(String, Option<std::path::PathBuf>),
    Launch(Box<agentdocker_core::AgentSpec>),
    /// An ended session brought back under its own record: the daemon
    /// checks the launch against the record and keeps the queue.
    Resume(String, Box<agentdocker_core::AgentSpec>),
    SessionSend(String, String),
    /// The words sent with an accepted denial, to the agent that asked:
    /// their own send, so the composer's pending send is never theirs.
    DenyNote(MessageId, String, String),
    /// Text from the person to every agent in a project, receipted under
    /// the agent whose conversation it was typed in.
    ProjectSend(String, String, String),
    /// The person's conversations, in one project (a selector) or everywhere.
    Conversations(Option<String>),
    /// The newest page of one conversation's archive, in an archive epoch:
    /// a reply from before a prune is not applied after it.
    History(String, u64),
    /// The page of a conversation's archive before an archive seq.
    HistoryBefore(String, u64, u64),
    /// One root and every reply, paged through by the worker.
    Thread(MessageId, u64),
    /// The person read a conversation through an archive seq.
    MarkRead(String, u64),
    /// Text from the person into a conversation: `draft` is the composer it
    /// came from (the conversation, or `<conversation>#<root>` in a thread,
    /// which is where the receipt goes), `to` the destination the
    /// conversation stands for, `reply_to` the thread root.
    ConversationSend {
        draft: String,
        to: String,
        text: String,
        reply_to: Option<MessageId>,
    },
}

/// A bounded, read-only log snapshot. No console command is constructed, and
/// a stalled stream cannot occupy the request worker indefinitely.
fn read_session_log(client: &crate::client::Client, agent: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    use std::io::{BufRead, BufReader, Read};
    let stream = client
        .open_with_read_timeout(
            &Request::Logs {
                agent: agent.into(),
                follow: false,
                tail: 100,
            },
            Some(Duration::from_millis(100)),
        )
        .context("opening session log")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut reader = BufReader::new(stream);
    let mut result = String::new();
    let mut frame = Vec::new();
    const LIMIT: usize = 128 * 1024;
    loop {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "session log timed out"
        );
        // Preserve partial bytes (including incomplete UTF-8) across the fixed
        // read timeout. The total deadline never restarts, and no socket option
        // is changed after the request or after a fast peer closes.
        let received = reader
            .by_ref()
            .take((LIMIT + 1 - frame.len()) as u64)
            .read_until(b'\n', &mut frame);
        anyhow::ensure!(frame.len() <= LIMIT, "session log exceeded its size limit");
        match received {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            other => anyhow::ensure!(
                other.context("reading session log")? > 0 && frame.ends_with(b"\n"),
                "session log ended early"
            ),
        }
        match serde_json::from_slice::<Response>(&frame)? {
            Response::Log { line } => {
                if result.len() + line.len() + 1 > LIMIT {
                    result.push_str("\n[Log snapshot truncated]");
                    return Ok(result);
                }
                result.push_str(&line);
                result.push('\n');
            }
            Response::End => return Ok(result),
            Response::Error { message, .. } => anyhow::bail!("{message}"),
            _ => anyhow::bail!("unexpected session log response"),
        }
        frame.clear();
    }
}

/// What comes back to the window.
enum Msg {
    Agents(Vec<AgentRecord>, BTreeMap<String, String>),
    Leases(Vec<Lease>),
    Runtimes(Vec<RuntimeInfo>),
    Connector(Option<agentdocker_host::connector::Serving>),
    ConnectorEnabled(Result<(), String>),
    Discovered(Vec<DiscoveredProcess>),
    Journal(String, Option<u64>, Vec<JournalEntry>),
    Inbox(Vec<agentdocker_core::Envelope>),
    Activity(Vec<AgentActivity>),
    /// Where one of the person's messages stands, or why it could not be read.
    Delivery(
        agentdocker_core::MessageId,
        Result<Vec<agentdocker_core::delivery::Recipient>, String>,
    ),
    /// The board of the project asked for.
    /// The board read for a project: its cards and whether the page
    /// cut the board short, or why it could not be read.
    Tasks(
        String,
        u64,
        Result<
            (
                Vec<agentdocker_core::Task>,
                bool,
                Vec<agentdocker_core::CardTimes>,
            ),
            String,
        >,
    ),
    /// A filing's outcome, for the draft that made it.
    TaskCreated(String, u64, Result<(), String>),
    /// The usage report read for a project, or why it could not be.
    Usage(
        String,
        remote::Ask,
        Result<agentdocker_core::usage::report::Report, String>,
    ),
    /// Every agent's tokens over the last day, or why they could not be read.
    AgentTokens(Result<agentdocker_core::usage::report::Report, String>),
    /// An agent's branch reviewed, or why it could not be.
    BranchReview(
        String,
        remote::Ask,
        Result<agentdocker_core::review::Review, String>,
    ),
    /// A merge made (into which branch, as which commit), or why not.
    BranchMerged(String, Result<(String, String), String>),
    /// A worktree removed (with its branch?), or why not.
    WorktreeRemoved(String, Result<(bool, Option<String>), String>),
    /// A change to the board, done (the board is read again) or refused.
    TaskChanged(Result<(), String>),
    /// A card edit went through or not, with what it sent.
    CardEdited(
        agentdocker_core::TaskId,
        CardChange,
        Option<u64>,
        Result<(), String>,
    ),
    /// One card in full, or why it could not be read.
    TaskDetail(
        agentdocker_core::TaskId,
        remote::Ask,
        Result<Box<CardDetail>, String>,
    ),
    Workspace(String, Result<Box<Workspace>, String>),
    MemorySearched(
        String,
        String,
        Result<Vec<agentdocker_core::memory::Memory>, String>,
    ),
    MemoryAdded(String, String, Result<(), String>),
    /// What reading a project's roles came back with.
    Palette(String, PaletteRead),
    BoardActed(String, Result<(), String>),
    Todo(remote::Ask, Result<Vec<agentdocker_core::Task>, String>),
    Plan(Result<Box<(agentdocker_core::Plan, Vec<agentdocker_core::Task>)>, String>),
    /// What became of a save of the plan in the editor: the plan as the
    /// daemon kept it with its cards, or why it was not kept.
    PlanSaved(
        u64,
        Result<Box<(agentdocker_core::Plan, Vec<agentdocker_core::Task>)>, String>,
    ),
    /// A project's boards, or why they could not be read.
    Boards(String, Result<Vec<agentdocker_core::Board>, String>),
    Pauses(Vec<agentdocker_core::Pause>),
    /// The pause or resume the person asked for a project, done or
    /// refused; the project says which form or control it answers.
    Paused(
        PauseRequest,
        Result<Option<agentdocker_core::SendReadiness>, String>,
    ),
    SessionLog(String, remote::Ask, Result<String, String>),
    Questions(Vec<Question>),
    SecretReviews(Vec<agentdocker_core::secret::SecretReview>),
    /// The daemon's restart outlooks for the generation that asked, or
    /// `None` where it could not say (an older daemon, a refused read),
    /// which shows nothing rather than "none pending".
    Restarts(
        u64,
        Option<BTreeMap<agentdocker_core::AgentId, agentdocker_core::restart::Outlook>>,
    ),
    SecretCompleted,
    /// An answer came back: `Ok` means it was delivered, `Err` carries
    /// why it was not, so what the person typed is not thrown away.
    Answered(MessageId, Result<(), String>),
    MessagesDismissed(Vec<MessageId>, Result<(), String>),
    Event(Box<Event>),
    /// The link came up, by whoever says so (`link::Report`).
    Connected(link::Report),
    /// The link went down, by whoever says so, and why.
    Disconnected(link::Report, String),
    Status(String),
    Setup(Result<serde_json::Value, String>),
    Desktop(Result<serde_json::Value, String>),
    UpdateChecked(Result<serde_json::Value, String>),
    /// Which daemon answered the last ping.
    /// Which daemon answered a ping, and the connection it was asked on.
    Daemon(link::Connection, DaemonInfo),
    /// A Connect's outcome for that process: the session's name, or why not.
    Adopted(u32, Result<String, String>),
    /// How a restart of the daemon went.
    DaemonRestarted(Result<(), String>),
    Console(String),
    Launched(Result<String, String>),
    /// An ended session is back under its own id with the process the
    /// daemon started (its id and that process's start), or why it is not.
    Reconnected(Result<(String, Option<chrono::DateTime<chrono::Utc>>), String>),
    SessionSent(String, Result<QueuedSend, String>),
    DenyNoteSent(MessageId, Result<(), shell::NoteFailure>),
    /// `Err` when the daemon does not know conversations at all.
    /// The conversations, or `invalid` from a daemon without them, and
    /// the connection that was asked.
    Conversations(
        link::Connection,
        Result<Vec<agentdocker_core::ConversationSummary>, String>,
    ),
    History(String, u64, Vec<agentdocker_core::ArchivedMessage>),
    /// An earlier page, complete when it is shorter than a page.
    HistoryEarlier(String, u64, Vec<agentdocker_core::ArchivedMessage>),
    Thread(
        u64,
        agentdocker_core::ArchivedMessage,
        Vec<agentdocker_core::ArchivedMessage>,
    ),
    /// The daemon no longer has this thread's root: it was pruned.
    ThreadGone(MessageId, u64),
    /// The draft the words came from, and the receipt or error.
    ConversationSent(String, Result<QueuedSend, String>),
}

#[derive(Debug)]
struct QueuedSend {
    message: MessageId,
    readiness: Option<agentdocker_core::SendReadiness>,
}

#[cfg(test)]
impl From<MessageId> for QueuedSend {
    fn from(message: MessageId) -> Self {
        Self {
            message,
            readiness: None,
        }
    }
}

pub struct App {
    shell: shell::State,
    /// The window's draggable columns.
    panes: panes::Panes,
    wake: Wake,
    worker_stop: Arc<std::sync::atomic::AtomicBool>,
    desktop: crate::desktop::Panel,
    smoke: Option<crate::smoke::Smoke>,
    setup_plan: Option<serde_json::Value>,
    setup_health: Option<serde_json::Value>,
    setup_history: Vec<serde_json::Value>,
    setup_busy: bool,
    /// When [`App::status`] was last set, so it can stop being news.
    status_at: Instant,
    /// Console commands sent and not yet answered.
    ///
    /// The console runs on a lane of its own now, so a command that
    /// takes its whole twenty seconds no longer freezes anything — which
    /// also means nothing on the screen moves while it runs. Counted, so
    /// the prompt can say so.
    console_running: usize,
    /// The agent whose Stop button is armed, and when it was armed.
    ///
    /// Stopping is the one thing this window does that a person cannot
    /// take back, and the button for it sits in a dense table row next
    /// to Attach. So it asks once. Arming rather than a modal, because a
    /// dialog over a live table is worse than a button that changes its
    /// mind, and it disarms itself so a click forgotten five minutes ago
    /// cannot be completed by accident.
    confirm_stop: Option<(String, Instant)>,
    tx: CommandSender,
    rx: Receiver<Msg>,
    screen: Screen,
    agents: Vec<AgentRecord>,
    aliases: BTreeMap<String, String>,
    leases: Vec<Lease>,
    runtimes: Vec<RuntimeInfo>,
    /// The remote connector serving on this machine, when one is.
    connector: Option<agentdocker_host::connector::Serving>,
    connector_busy: Option<ConnectorTunnel>,
    connector_error: Option<String>,
    discovered: Vec<DiscoveredProcess>,
    journal: Vec<JournalEntry>,
    journal_project: Option<String>,
    /// The read of that project's journal was refused by the request
    /// queue: asked again at the next look at the project's context. Kept
    /// apart from `journal_project`, which is also what says the project
    /// on view has changed.
    journal_due: bool,
    inbox: Vec<agentdocker_core::Envelope>,
    /// What the person can read, as the daemon lists it. Whether the
    /// daemon keeps conversations at all is its connection's to say
    /// (`link`).
    conversations: Vec<agentdocker_core::ConversationSummary>,
    /// The conversations the app leaves to the CLI (`#all`, channels,
    /// contested rooms) and the archive seq each was last asked to be read
    /// through, so a refresh asks once per new message, not every sweep.
    hidden_reads: BTreeMap<String, u64>,
    /// Whether the form for a direct message the person is starting is
    /// open.
    new_conversation: bool,
    /// A notification's message to scroll to once its conversation's
    /// archive has it.
    /// Archived history per conversation, oldest first, as last fetched.
    history: BTreeMap<String, Vec<agentdocker_core::ArchivedMessage>>,
    /// Where each of the person's newest messages in the open conversation
    /// stands with each agent it went to, by message id.
    deliveries: BTreeMap<agentdocker_core::MessageId, Vec<agentdocker_core::delivery::Recipient>>,
    /// Conversations whose earliest archived message is on view.
    history_complete: BTreeSet<String>,
    /// Advanced when the daemon prunes; archive replies from an earlier
    /// epoch are dropped rather than bring pruned rows back.
    history_epoch: u64,
    /// The open thread: its root and replies.
    thread: Option<(
        agentdocker_core::ArchivedMessage,
        Vec<agentdocker_core::ArchivedMessage>,
    )>,
    /// The link to the background service, and what the daemon on it said
    /// of itself (`link::Link`).
    link: link::Link,
    /// The highest event sequence taken, so a reconnect's replay is not
    /// shown or acted on twice. Live-only events carry `0` and always pass.
    last_seq: u64,
    status: String,
    last_refresh: Instant,
    last_runtimes: Instant,
    client: Option<Arc<Client>>,
    terminal: Option<Terminal>,
    console_input: String,
    console_output: String,
    console_truncated: bool,
    /// What has been typed here before, oldest first, and where the up
    /// arrow currently is in it. `None` is the live line.
    console_history: Vec<String>,
    console_recall: Option<usize>,
    /// What the reader has chosen about how this looks, and where it is
    /// kept between runs.
    settings: crate::theme::Settings,
    home: std::path::PathBuf,
    /// Open questions put to the human; saved answer text lives in the shell.
    questions: Vec<Question>,
    secrets: secret_reviews::State,
    /// Each agent's restart outlook, keyed by id, from the last `restarts`
    /// answer of the current generation, joined to a record by its run.
    /// An `agent_restart_changed` never installs a view here: it is not
    /// ordered against an answer, so it only drops the agent's outlook
    /// (unknown) and owes a fresh read.
    restarts: BTreeMap<String, agentdocker_core::restart::Outlook>,
    /// Bumped by every invalidation and connection change: an answer is
    /// installed only for the generation still current.
    restarts_generation: u64,
    /// A read is owed for the current generation, not yet sent: kept
    /// through a refused enqueue and a read already in flight.
    restarts_owed: bool,
    /// The generation of the read in flight, if one is: one at a time, so
    /// invalidations coalesce.
    restarts_in_flight: Option<u64>,
    /// What each agent is doing, keyed by id. Derived by the daemon, so
    /// it is read rather than computed here.
    activity: BTreeMap<String, Activity>,
    held_cards: BTreeMap<String, Vec<agentdocker_core::wait::HeldCard>>,
    /// The daemon's three-part answer for each agent — state, status, what
    /// it waits for — with its evidence; absent from a daemon predating it.
    identity: BTreeMap<String, agentdocker_core::IdentityStatus>,
    /// The board on view.
    tasks: remote::Remote<Board>,
    /// The usage report on view: which project's, and the report — kept
    /// as last read when a read fails, with the failure said beside it.
    usage: remote::About<String, agentdocker_core::usage::report::Report>,
    /// What each agent's provider reported over the last day, by agent id,
    /// and when it was last asked for: at most once a minute, as the agent
    /// list refreshes.
    agent_tokens: BTreeMap<String, agentdocker_core::usage::report::Tokens>,
    /// Each session's latest context use, by agent id, read with the
    /// tokens and shown where they are.
    agent_context: BTreeMap<String, agentdocker_core::usage::context::Context>,
    agent_tokens_asked: Option<std::time::Instant>,
    /// The selected session's branch read against the main folder's, by
    /// agent id; a merge on its way, and the last merge's outcome.
    branch_review: remote::About<String, agentdocker_core::review::Review>,
    merging: Option<String>,
    merge_outcome: Option<(String, Result<String, String>)>,
    /// A worktree removal on its way, by agent id.
    removing_worktree: Option<String>,
    /// The window and grouping of the usage read that is out, so that an
    /// identical refresh shares it. `None` once the link has gone: that
    /// read is not waited for, and the next is asked afresh.
    usage_out: Option<(&'static str, agentdocker_core::usage::report::Group)>,
    /// Board asks on their way, by number: which project's, and from
    /// what offset. A reply answers one ask; a reply to none — an ask
    /// cancelled by a later refresh, or made for a project no longer on
    /// view — moves nothing.
    board_asks: BTreeMap<u64, (String, usize, Option<remote::Ask>)>,
    /// Filings so far, numbering each so its reply is told apart.
    task_requests: u64,
    /// The last number given to a save of the plan in the editor.
    plan_saves: u64,
    /// A card whose acceptance text is open.
    task_open: Option<agentdocker_core::TaskId>,
    /// The open card in full: its board, comments and history.
    card: remote::Remote<CardDetail>,
    /// Each project's boards, by project root.
    boards: BTreeMap<String, Vec<agentdocker_core::Board>>,
    /// Each project's tags, rules, plans and files, by project root.
    workspaces: BTreeMap<String, Workspace>,
    /// Each project's roles to give, by project root, read for every project
    /// an agent on view works in: `None` from a daemon without a palette
    /// (no role controls then), `Some` once read, empty included. The
    /// roots asked for, answered or not, so a list refresh asks only anew.
    palettes: BTreeMap<String, Option<Vec<agentdocker_core::RoleDef>>>,
    palettes_asked: BTreeSet<String>,
    /// Every project's open cards, for To-do; `None` until read.
    todo: remote::Remote<Vec<agentdocker_core::Task>>,
    /// The projects told to hold, and why.
    pauses: Vec<agentdocker_core::Pause>,
    /// The pause being written, while its form is open: bound to the
    /// project it was opened for, whichever is selected by the time it
    /// is sent.
    pause_states: BTreeMap<String, PauseControl>,
    queued_inputs: BTreeMap<String, usize>,
    /// Whether any activity snapshot has arrived. Before the first one
    /// every queue count is unknown, and unknown must not read as "holding
    /// messages" for every ended session on each launch.
    activity_seen: bool,
    /// The installed release this window runs from, when it runs from one.
    own_release: Option<String>,
    daemon_restarting: bool,
    /// Per agent, the queued inputs no current receipt covers.
    awaiting_receipt: BTreeMap<String, usize>,
    session_log: remote::About<String, String>,
    /// Answers on their way to the daemon, so the same one is not sent
    /// twice while it is in flight.
    sending: std::collections::BTreeSet<MessageId>,
    dismissing: std::collections::BTreeSet<MessageId>,
}

impl App {
    pub fn with_smoke(mut self, smoke: Option<crate::smoke::Smoke>) -> Self {
        self.smoke = smoke;
        self
    }

    /// Start with the main window hidden when AgentDocker's dock or the
    /// menu-bar item keeps the app alive without an open window.
    pub fn with_background(mut self, background: bool) -> Self {
        if background && self.keeps_running_when_closed() {
            self.shell.hidden = true;
            self.shell.unfocused = true;
        }
        self
    }

    /// Label the dock as test data (and keep it beneath normal windows unless
    /// floating verification is requested). Used only for isolated fixtures.
    pub fn with_dock_test_mode(mut self, mode: crate::agent_dock::model::DockTestMode) -> Self {
        self.shell.dock_ui.test_mode = mode;
        self
    }

    pub fn new() -> Self {
        // Clean up temporary copies of project files opened more than 24h ago.
        agentdocker_host::dirs::clean_app_temp_files(
            &agentdocker_host::dirs::app_temp_files_dir(),
            Some(Duration::from_secs(24 * 60 * 60)),
        );
        let wake = Wake::default();
        let client = Arc::new(Client::from_env());
        // The same directory the daemon uses, so a throwaway
        // AGENTDOCKER_HOME gets its own appearance too rather than
        // rewriting the one the real window uses.
        let home = agentdocker_host::dirs::home();
        let (cmd_tx, cmd_rx) = queue::channel();
        let (msg_tx, msg_rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let worker_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The worker reads the link's connection as it starts each call,
        // so an answer says which connection it was asked on.
        let link = link::Link::default();
        spawn_worker(
            client.clone(),
            cmd_rx,
            msg_tx.clone(),
            wake.clone(),
            worker_stop.clone(),
            link.watch(),
        );
        spawn_events(client.clone(), msg_tx, wake.clone());
        // The window is a person being present, so the person is an
        // agent for as long as it is open.
        for cmd in [
            Cmd::Me,
            Cmd::Agents,
            Cmd::Leases,
            Cmd::Discovered,
            Cmd::Runtimes,
            Cmd::Connector,
            Cmd::Questions,
            Cmd::SecretReviews,
            Cmd::Restarts(0),
            Cmd::Activity,
        ] {
            let _ = cmd_tx.send(cmd);
        }
        let mut shell = shell::State::load(&home);
        let screen = if let Some(entry) = shell.catalog.selected() {
            shell.conversation = Some(format!("everyone:{}", entry.project.id()));
            shell.inbox_open = true;
            Screen::Chat
        } else {
            Screen::Agents
        };
        let settings = shell
            .catalog
            .appearance
            .clone()
            .unwrap_or_else(|| crate::theme::Settings::load(&home))
            .clamped();
        let panes = panes::Panes::new(
            shell.catalog.panes,
            shell.width.max(1180.0) / (settings.text_size / 14.0),
        );
        Self {
            shell,
            panes,
            wake,
            worker_stop,
            desktop: Default::default(),
            tx: cmd_tx,
            rx: msg_rx,
            screen,
            agents: Vec::new(),
            aliases: BTreeMap::new(),
            leases: Vec::new(),
            runtimes: Vec::new(),
            connector: None,
            connector_busy: None,
            connector_error: None,
            discovered: Vec::new(),
            journal: Vec::new(),
            journal_project: None,
            journal_due: false,
            inbox: Vec::new(),
            conversations: Vec::new(),
            hidden_reads: BTreeMap::new(),
            new_conversation: false,
            history: BTreeMap::new(),
            deliveries: BTreeMap::new(),
            history_complete: BTreeSet::new(),
            history_epoch: 0,
            thread: None,
            smoke: None,
            setup_plan: None,
            setup_health: None,
            setup_history: Vec::new(),
            setup_busy: false,
            status_at: Instant::now(),
            console_running: 0,
            confirm_stop: None,
            link,
            last_seq: 0,
            status: String::new(),
            last_refresh: Instant::now(),
            last_runtimes: Instant::now(),
            client: Some(client),
            terminal: None,
            console_input: String::new(),
            console_output: String::new(),
            console_truncated: false,
            console_history: Vec::new(),
            console_recall: None,
            settings,
            home,
            questions: Vec::new(),
            secrets: secret_reviews::State::default(),
            restarts: BTreeMap::new(),
            restarts_generation: 0,
            restarts_owed: false,
            restarts_in_flight: Some(0),
            sending: std::collections::BTreeSet::new(),
            dismissing: std::collections::BTreeSet::new(),
            activity: BTreeMap::new(),
            held_cards: BTreeMap::new(),
            identity: BTreeMap::new(),
            tasks: remote::Remote::default(),
            usage: remote::About::default(),
            agent_tokens: BTreeMap::new(),
            agent_context: BTreeMap::new(),
            agent_tokens_asked: None,
            branch_review: remote::About::default(),
            merging: None,
            merge_outcome: None,
            removing_worktree: None,
            usage_out: None,
            task_requests: 0,
            plan_saves: 0,
            board_asks: BTreeMap::new(),
            task_open: None,
            card: remote::Remote::default(),
            boards: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            palettes: BTreeMap::new(),
            palettes_asked: BTreeSet::new(),
            todo: remote::Remote::default(),
            pauses: Vec::new(),
            pause_states: BTreeMap::new(),
            queued_inputs: BTreeMap::new(),
            activity_seen: false,
            own_release: None,
            daemon_restarting: false,
            awaiting_receipt: BTreeMap::new(),
            session_log: remote::About::default(),
        }
    }

    /// The window's state without a window or a daemon, for tests.
    #[cfg(test)]
    fn bare(tx: CommandSender, rx: Receiver<Msg>) -> Self {
        Self {
            shell: Default::default(),
            panes: panes::Panes::new(panes::Widths::default(), 1180.0),
            wake: Wake::default(),
            worker_stop: Default::default(),
            desktop: Default::default(),
            tx,
            rx,
            screen: Screen::Agents,
            agents: Vec::new(),
            aliases: BTreeMap::new(),
            leases: Vec::new(),
            runtimes: Vec::new(),
            connector: None,
            connector_busy: None,
            connector_error: None,
            discovered: Vec::new(),
            journal: Vec::new(),
            journal_project: None,
            journal_due: false,
            inbox: Vec::new(),
            conversations: Vec::new(),
            hidden_reads: BTreeMap::new(),
            new_conversation: false,
            history: BTreeMap::new(),
            deliveries: BTreeMap::new(),
            history_complete: BTreeSet::new(),
            history_epoch: 0,
            thread: None,
            smoke: None,
            setup_plan: None,
            setup_health: None,
            setup_history: Vec::new(),
            setup_busy: false,
            status_at: Instant::now(),
            console_running: 0,
            confirm_stop: None,
            link: link::Link::up(),
            last_seq: 0,
            status: String::new(),
            last_refresh: Instant::now(),
            last_runtimes: Instant::now(),
            client: None,
            terminal: None,
            console_input: String::new(),
            console_output: String::new(),
            console_truncated: false,
            console_history: Vec::new(),
            console_recall: None,
            settings: crate::theme::Settings::default(),
            home: std::path::PathBuf::new(),
            questions: Vec::new(),
            secrets: secret_reviews::State::default(),
            restarts: BTreeMap::new(),
            restarts_generation: 0,
            restarts_owed: false,
            restarts_in_flight: None,
            sending: std::collections::BTreeSet::new(),
            activity: BTreeMap::new(),
            held_cards: BTreeMap::new(),
            identity: BTreeMap::new(),
            tasks: remote::Remote::default(),
            usage: remote::About::default(),
            agent_tokens: BTreeMap::new(),
            agent_context: BTreeMap::new(),
            agent_tokens_asked: None,
            branch_review: remote::About::default(),
            merging: None,
            merge_outcome: None,
            removing_worktree: None,
            usage_out: None,
            task_requests: 0,
            plan_saves: 0,
            board_asks: BTreeMap::new(),
            task_open: None,
            card: remote::Remote::default(),
            boards: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            palettes: BTreeMap::new(),
            palettes_asked: BTreeSet::new(),
            todo: remote::Remote::default(),
            pauses: Vec::new(),
            pause_states: BTreeMap::new(),
            queued_inputs: BTreeMap::new(),
            activity_seen: false,
            own_release: None,
            daemon_restarting: false,
            awaiting_receipt: BTreeMap::new(),
            session_log: remote::About::default(),
            dismissing: std::collections::BTreeSet::new(),
        }
    }

    fn session_draft_key(&self, agent: &str) -> String {
        if self.shell.session_drafts.contains_key(agent) {
            return agent.to_owned();
        }
        self.shell
            .session_drafts
            .keys()
            .find(|key| self.canonical_agent(key) == agent)
            .cloned()
            .unwrap_or_else(|| agent.to_owned())
    }

    fn send(&mut self, cmd: Cmd) {
        if let Err(queue::Rejected { command, reason }) = self.tx.send(cmd) {
            self.rejected(*command, reason);
        }
    }

    /// An agent's restart outlook (or every one) is no longer known: drop
    /// it, end the generation every earlier answer belongs to, and owe a
    /// fresh read, sent now unless one is already in flight.
    pub(super) fn invalidate_restarts(&mut self, agent: Option<&str>) {
        match agent {
            Some(agent) => {
                self.restarts.remove(agent);
            }
            None => self.restarts.clear(),
        }
        self.restarts_generation += 1;
        self.restarts_owed = true;
        self.ask_restarts();
    }

    /// Send the owed read, one at a time: a read in flight is answered
    /// first, and its answer, of an older generation, asks again.
    pub(super) fn ask_restarts(&mut self) {
        if !self.restarts_owed || self.restarts_in_flight.is_some() || !self.link.is_up() {
            return;
        }
        self.restarts_owed = false;
        self.restarts_in_flight = Some(self.restarts_generation);
        self.send(Cmd::Restarts(self.restarts_generation));
    }

    /// An answer to a read: installed whole only for the generation still
    /// current; an older one is dropped and the owed read sent.
    fn restarts_answered(
        &mut self,
        generation: u64,
        outlooks: Option<BTreeMap<agentdocker_core::AgentId, agentdocker_core::restart::Outlook>>,
    ) {
        if self.restarts_in_flight == Some(generation) {
            self.restarts_in_flight = None;
        }
        // An older answer is dropped. The invalidation that ended its
        // generation already owes the read that replaces it, sent once
        // nothing is in flight.
        if generation == self.restarts_generation {
            self.restarts = outlooks
                .unwrap_or_default()
                .into_iter()
                .map(|(id, outlook)| (id.to_string(), outlook))
                .collect();
        }
        self.ask_restarts();
    }

    /// A command the worker queue would not take. It never reaches the
    /// daemon and no answer to it will come, so whatever was waiting for
    /// one is told here, or it would wait for good.
    ///
    /// Every command is named: no arm stands for "the rest", so a command
    /// added later does not compile until it says here what a refusal of
    /// it gives back. There are three kinds. What a person started has
    /// its control given back and the reason said. A read the app makes
    /// by itself is dropped without a word, since it is asked again on
    /// the next tick, event or refresh. And a few say it in their own
    /// place (the answer's card, the diff, the session log) and not in
    /// the status line.
    fn rejected(&mut self, command: Cmd, reason: &'static str) {
        match command {
            // Refused, the read is still owed: the next tick sends it.
            Cmd::Restarts(_) => {
                self.restarts_in_flight = None;
                self.restarts_owed = true;
                return;
            }
            Cmd::SecretAnswer(..) | Cmd::SecretCancel(_) => {
                self.say("Temporary input action was not queued. Edits were cleared; cancel this request rather than submitting it again.");
                return;
            }
            Cmd::Answer(id, _) | Cmd::AnswerChoices(id, ..) => {
                self.sending.remove(&id);
                if self.shell.pending_answer_reveal.as_ref() == Some(&id) {
                    self.shell.pending_answer_reveal = None;
                }
                // The card says why, after the toast has gone.
                self.shell.answer_errors.insert(id, reason.to_owned());
            }
            Cmd::DismissMessages(ids) => {
                self.dismissing.retain(|id| !ids.contains(id));
            }
            // A read of a conversation the app leaves to the CLI is
            // asked again on the next refresh.
            Cmd::MarkRead(conversation, _) => {
                self.hidden_reads.remove(&conversation);
                return;
            }
            Cmd::Pause { request, .. } | Cmd::ResumeProject(request) => {
                self.complete_pause(request, Err(reason.into()));
            }
            Cmd::ConnectorEnable(_) => {
                self.connector_busy = None;
                self.connector_error = Some(reason.into());
            }
            Cmd::Setup(_) => self.setup_busy = false,
            Cmd::RestartDaemon => self.daemon_restarting = false,
            Cmd::Desktop(_) => self.desktop.receive(Err(reason.into())),
            Cmd::Console(_, _) => {
                self.console_running = self.console_running.saturating_sub(1);
                self.append_console(&format!("Command not queued: {reason}\n"));
            }
            // A start that was never sent is not out: the form, or the
            // session's own button, is usable again. Each gives back only
            // its own, so neither frees the other's.
            Cmd::Launch(_) => {
                if self.shell.launching() {
                    self.shell.start = None;
                }
            }
            Cmd::Resume(session, _) => {
                if self.shell.reconnecting(&session) {
                    self.shell.start = None;
                }
            }
            // A merge or a removal that was never sent: its button is
            // usable again, and the reason is where its outcome would be.
            Cmd::MergeBranch { agent, .. } => {
                if self.merging.as_deref() == Some(agent.as_str()) {
                    self.merging = None;
                }
                self.merge_outcome = Some((agent, Err(reason.into())));
            }
            Cmd::WorktreeRemove(agent) => {
                if self.removing_worktree.as_deref() == Some(agent.as_str()) {
                    self.removing_worktree = None;
                }
                self.merge_outcome = Some((agent, Err(reason.into())));
            }
            // The name the person typed was taken out of the field to be
            // sent: it goes back, to be sent again.
            Cmd::Rename(agent, name) => {
                if self.shell.renaming.is_none() {
                    self.shell.renaming = Some((agent, name));
                }
            }
            Cmd::SessionSend(id, _) | Cmd::ProjectSend(id, _, _) => {
                if let Some(entry) = self.shell.session_drafts.get_mut(&id) {
                    entry.draft.complete(Err(reason.into()));
                }
            }
            // Never queued, so certainly not sent: the note goes to the
            // message box, which says so itself.
            Cmd::DenyNote(question, ..) => {
                if let Some(note) = self.shell.deny_notes.get_mut(&question) {
                    note.failed = Some(shell::NoteFailure {
                        reason: reason.into(),
                        certain: true,
                    });
                }
                self.place_failed_notes();
                return;
            }
            // A conversation draft that could not be queued is told so,
            // or it would stay "sending" and never be retried.
            Cmd::ConversationSend { draft, .. } => {
                self.shell
                    .conversation_drafts
                    .entry(draft)
                    .or_default()
                    .complete(Err(reason.into()));
            }
            // A filing that could not be queued is told so, or it
            // would stay "Filing…" for good; a move, a hand or an
            // archive says so in the status.
            Cmd::TaskCreate {
                project, request, ..
            } => {
                if let Some(draft) = self.shell.task_drafts.get_mut(&project)
                    && draft.sending == Some(request)
                {
                    draft.sending = None;
                    draft.error = Some(reason.into());
                }
            }
            // Usage that could not be asked for: the reason stands on its
            // page, beside the report as last read.
            Cmd::Usage {
                project, request, ..
            } => {
                self.usage.answer(&project, request, Err(reason.into()));
                return;
            }
            Cmd::Tasks {
                project,
                request,
                offset,
                ..
            } => {
                let asked = self.board_asks.remove(&request);
                if offset == 0 {
                    // A read of the board that could not be asked: said
                    // on the board, beside the board as last read.
                    if let Some((_, _, Some(ask))) = asked {
                        self.tasks.answer(ask, Err(reason.into()));
                    }
                    return;
                }
                if let Some(board) = self.tasks.value_mut().filter(|b| b.project == project)
                    && board.pending_more == Some(request)
                {
                    board.pending_more = None;
                }
            }
            Cmd::Adopt(pid) => {
                self.shell.adopting.remove(&pid);
            }
            Cmd::Palette(project) => {
                self.palettes_asked.remove(&project);
            }
            // A save that could not be queued never reaches the daemon
            // and no answer to it will come: the draft that sent it is
            // told so, or it would wait for one for good, with Save off.
            // What the person wrote and its revision stay, unsaved.
            Cmd::PlanSave { save, .. } => {
                self.shell.plan.refused(save);
            }
            // A plan the person asked to open, never asked of the daemon:
            // the pane stops waiting for it and says why. A read of a
            // plan already open is the app's own, asked again when the
            // plan next changes.
            Cmd::PlanGet(plan) => {
                if !matches!(&self.shell.plan, shell::PlanPane::Opening(wanted) if *wanted == plan)
                {
                    return;
                }
                self.shell.plan = shell::PlanPane::Closed;
            }
            // Not sent: the draft stays, and Keep is offered again.
            Cmd::MemoryAdd { project, .. } => {
                if let Some(form) = self.shell.memory.get_mut(&project) {
                    form.adding = None;
                }
            }
            // Not sent: asked again on a later tick, once there is room.
            Cmd::MemorySearch { project, .. } => {
                if let Some(form) = self.shell.memory.get_mut(&project) {
                    form.search_due = true;
                }
                return;
            }
            // The session's log, asked for by opening its delivery review:
            // the reason stands where the log would.
            Cmd::SessionLog(agent, ask) => {
                self.session_log.answer(&agent, ask, Err(reason.into()));
                return;
            }
            // A session's changes against the main folder. Asked for by
            // the person and again by the app after a merge or a removal:
            // the reason stands above the diff, and a review of that
            // session already on view stays beside it.
            Cmd::ReviewBranch(agent, ask) => {
                self.branch_review.answer(&agent, ask, Err(reason.into()));
                return;
            }
            // The thread a person is opening, never asked of the daemon: its
            // pane stops waiting and says why. A thread already on view is
            // read again by the app when its conversation next moves.
            Cmd::Thread(root, _) => {
                let opening = self.shell.thread.as_ref() == Some(&root)
                    && !self
                        .thread
                        .as_ref()
                        .is_some_and(|(shown, _)| shown.envelope.id == root);
                if !opening {
                    return;
                }
                self.shell.thread = None;
            }
            // An open card's detail: the reason stands on the card, beside
            // the detail as last read.
            Cmd::TaskDetail(_, ask) => {
                self.card.answer(ask, Err(reason.into()));
                return;
            }
            // The To-do list: the reason stands on its page, beside the
            // list as last read, where a read that failed is said.
            Cmd::Todo(ask) => {
                self.todo.answer(ask, Err(reason.into()));
                return;
            }
            // A project's plans, files and memory, asked for by opening the
            // project. With nothing of them read it is said; what is on view
            // is read again when one of them next changes.
            Cmd::Workspace(project) => {
                if self.workspaces.contains_key(&project)
                    || self.selected_project_root().as_deref() != Some(project.as_str())
                {
                    return;
                }
            }
            // A project's journal is read once, when the project is chosen
            // or the daemon comes back. Refused, the read is marked as
            // still owed and asked again at the next look at the project's
            // context, which every tick makes: nothing is said, since
            // nothing is left waiting. The project on view is who it was:
            // the mark is not the one that says it changed.
            Cmd::Journal(project, _) => {
                if self.journal_project.as_deref() == Some(project.as_str()) {
                    self.journal_due = true;
                }
                return;
            }
            // What a person did that leaves nothing waiting: it was not
            // done, and the status line says so. The page before the oldest
            // message shown is one of them: its place is not kept, so it is
            // asked for again by asking again.
            Cmd::HistoryBefore(..)
            | Cmd::TaskMove { .. }
            | Cmd::TaskEdit { .. }
            | Cmd::TaskArchive(_)
            | Cmd::TaskComment { .. }
            | Cmd::Boards(_)
            | Cmd::BoardSave { .. }
            | Cmd::BoardCreate { .. }
            | Cmd::TaskArchiveLane { .. }
            | Cmd::BoardAct { .. }
            | Cmd::FileOpen(_)
            | Cmd::FileUpload { .. }
            | Cmd::AdoptAll
            | Cmd::Stop(_)
            | Cmd::ResumeProvider(..)
            | Cmd::RetryController(_) => {}
            // Reads the app repeats on its own timer, so a full queue may
            // drop one and nothing is said: the lists and the inbox every
            // refresh, deliveries with them, the runtimes and each agent's
            // tokens on their own intervals. A conversation's newest page
            // is among them: every answer to the conversations' list asks
            // for the open one's again.
            Cmd::Agents
            | Cmd::Leases
            | Cmd::Discovered
            | Cmd::Questions
            | Cmd::SecretReviews
            | Cmd::Activity
            | Cmd::Inbox
            | Cmd::Delivery(_)
            | Cmd::Runtimes
            | Cmd::AgentTokens
            | Cmd::Conversations(_)
            | Cmd::History(..) => return,
            // Reads made when the daemon is first reached, or comes back,
            // and again when what they show changes. The queue is all but
            // empty then; one dropped all the same is read at the next
            // connection or event, and nothing is said. The update check
            // is sent past this handler by its own caller.
            Cmd::Ping | Cmd::Me | Cmd::Pauses | Cmd::Connector | Cmd::UpdateCheck => return,
        }
        self.say(reason);
    }

    fn pause_readiness_notice(report: &agentdocker_core::SendReadiness) -> Option<String> {
        if report.needs_attention == 0 {
            return None;
        }
        if let [recipient] = report.details.as_slice()
            && report.omitted() == 0
        {
            let action = recipient
                .decision()
                .and_then(|d| d.person_action(&recipient.runtime, &recipient.name))
                .unwrap_or_else(|| recipient.hint().to_owned());
            return Some(format!(
                "Paused · {} has not been told ({}) — {}",
                recipient.name,
                recipient.label(),
                action
            ));
        }
        let names: Vec<String> = report
            .details
            .iter()
            .take(3)
            .map(|r| format!("{} ({})", r.name, r.label()))
            .collect();
        if names.is_empty() {
            return Some(format!(
                "Paused · {} sessions have not been told.",
                report.needs_attention
            ));
        }
        Some(format!(
            "Paused · {} sessions have not been told: {}.",
            report.needs_attention,
            names.join(", ")
        ))
    }

    /// Responses identify the exact operation, not just the selected project.
    /// A delayed pause/resume completion must not consume a later draft or request.
    fn complete_pause(
        &mut self,
        request: PauseRequest,
        result: Result<Option<agentdocker_core::SendReadiness>, String>,
    ) {
        let Some(control) = self.pause_states.get_mut(&request.project) else {
            return;
        };
        if control.pending.as_ref() != Some(&request) {
            return;
        }
        control.pending = None;
        match result {
            Ok(readiness) => {
                control.error = None;
                self.shell.dock_ui.pause_pending.remove(&request.project);
                self.shell.dock_ui.pause_errors.remove(&request.project);
                if request.action == PauseAction::Pause {
                    control.draft = None;
                }
                if control.draft.is_none() {
                    self.pause_states.remove(&request.project);
                }
                if let Some(notice) = readiness.as_ref().and_then(Self::pause_readiness_notice) {
                    self.say(notice);
                }
                self.send(Cmd::Pauses);
            }
            Err(error) => {
                self.shell.dock_ui.pause_pending.remove(&request.project);
                self.shell
                    .dock_ui
                    .pause_errors
                    .insert(request.project.clone(), error.clone());
                control.error = Some(error);
            }
        }
    }

    fn submit_pause(&mut self, project: String, action: PauseAction) {
        if !self.link.is_up() {
            return;
        }
        if !self.pause_states.contains_key(&project) && self.pause_states.len() >= PAUSE_CONTROLS {
            self.say("Finish or cancel an existing pause draft first.");
            return;
        }
        let control = self.pause_states.entry(project.clone()).or_default();
        if control.pending.is_some() {
            return;
        }
        let reason = if action == PauseAction::Pause {
            let Some(reason) = &control.draft else { return };
            if reason.trim().is_empty() || reason.chars().count() > 400 {
                control.error = Some("Enter a reason of 1–400 characters.".into());
                return;
            }
            Some(reason.trim().to_owned())
        } else {
            None
        };
        let request = PauseRequest {
            id: MessageId::generate(),
            project,
            action,
        };
        control.pending = Some(request.clone());
        control.error = None;
        self.send(match reason {
            Some(reason) => Cmd::Pause { request, reason },
            None => Cmd::ResumeProject(request),
        });
    }

    /// Say the last thing that happened, and remember when.
    fn say(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.status_at = Instant::now();
    }

    /// How long a copy button keeps its in-control `"Copied"` confirmation
    /// before its one-shot timer resets it.
    pub(super) const COPIED_FEEDBACK_MS: u64 = 1800;

    /// Whether the control with `control_id` is currently showing its
    /// in-control `"Copied"` confirmation.
    pub(super) fn is_copied(&self, control_id: &str) -> bool {
        self.shell
            .copied
            .as_ref()
            .is_some_and(|(id, _)| id == control_id)
    }

    /// Record that `control_id` just copied to the clipboard and arm a single
    /// generation-numbered one-shot timer to clear it (zero polling; a newer
    /// copy supersedes any earlier timer).
    pub(super) fn mark_copied(&mut self, control_id: impl Into<String>) -> iced::Task<Message> {
        self.shell.copied_seq = self.shell.copied_seq.wrapping_add(1);
        let seq = self.shell.copied_seq;
        self.shell.copied = Some((control_id.into(), seq));
        iced::Task::perform(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(Self::COPIED_FEEDBACK_MS))
                    .await;
            },
            move |()| Message::ClearCopied(seq),
        )
    }

    /// Take everything the threads sent since the last frame.
    fn drain(&mut self) {
        self.secrets.expire(Utc::now());
        // Long enough ago that it is no longer what just happened.
        if !self.status.is_empty() && self.status_at.elapsed() >= STATUS_FOR {
            self.status.clear();
        }
        for _ in 0..MESSAGE_CAPACITY {
            let Ok(msg) = self.rx.try_recv() else { break };
            match msg {
                Msg::Agents(agents, aliases) => {
                    self.aliases = aliases;
                    if let Some(selected) = self.shell.selected.clone() {
                        let now = self.canonical_agent(&selected).to_owned();
                        if now != selected {
                            // The session on view under the id it stands
                            // for now: its changes are read under that one.
                            self.shell.selected = Some(now.clone());
                            self.request_review(&now);
                        }
                    }
                    self.agents = agents;
                    self.check_recovery();
                    self.request_agent_tokens();
                    self.ask_palettes();
                    // A reconnected session's pane opens when the list shows
                    // the process the daemon started; an older list, from
                    // before the reconnect, says nothing about it and the
                    // request waits for the next one.
                    if let Some((id, generation)) = &self.shell.attach_when_listed {
                        // A launch knows the agent, not yet its process: any
                        // generation of it will do.
                        let listed = self.agents.iter().find(|a| {
                            a.id.as_str() == id
                                && a.managed
                                && a.spec.tty
                                && (generation.is_none() || a.process_started_at == *generation)
                        });
                        if let Some(listed) = listed {
                            let running = listed.status.is_live();
                            let id = id.clone();
                            self.shell.attach_when_listed = None;
                            if running {
                                // The person's launch or reconnect, finished:
                                // a move of theirs, which Back undoes.
                                let wake = self.wake.clone();
                                self.navigating(true, |app| {
                                    app.attach(id, wake);
                                    app.screen = Screen::Terminal;
                                });
                            }
                        }
                    }
                }
                Msg::Leases(leases) => self.leases = leases,
                Msg::Runtimes(runtimes) => self.runtimes = runtimes,
                Msg::Connector(serving) => self.connector = serving,
                Msg::ConnectorEnabled(result) => {
                    self.connector_busy = None;
                    self.connector_error = result.err();
                    self.send(Cmd::Connector);
                }
                Msg::Inbox(inbox) => {
                    // An unfolded message folds when it is gone from
                    // wherever it was shown: the inbox, an archive, a thread.
                    if self.shell.message_detail.as_ref().is_some_and(|id| {
                        !inbox.iter().any(|message| &message.id == id) && !self.archived_on_view(id)
                    }) {
                        self.shell.message_detail = None;
                    }
                    self.inbox = inbox;
                }
                Msg::MessagesDismissed(ids, result) => {
                    self.dismissing.retain(|id| !ids.contains(id));
                    match result {
                        Ok(()) => {
                            self.inbox.retain(|message| !ids.contains(&message.id));
                            if self
                                .shell
                                .message_detail
                                .as_ref()
                                .is_some_and(|id| ids.contains(id))
                            {
                                self.shell.message_detail = None;
                            }
                            if self
                                .shell
                                .route
                                .message()
                                .is_some_and(|id| ids.contains(id))
                            {
                                self.shell.route.end();
                            }
                        }
                        Err(reason) => self.say(reason),
                    }
                }
                Msg::Discovered(found) => self.discovered = found,
                Msg::Journal(project, head_seq, entries) => {
                    if self.journal_project.as_deref() == Some(project.as_str()) {
                        // An in-flight snapshot may predate live events. Merge
                        // by sequence so a late reply cannot roll the view back.
                        let mut merged: BTreeMap<_, _> = entries
                            .into_iter()
                            .map(|entry| (entry.seq, entry))
                            .collect();
                        // The durable head also makes an empty post-prune
                        // snapshot authoritative. An older daemon has no such
                        // boundary, so use its snapshot without guessing.
                        merged.extend(
                            self.journal
                                .drain(..)
                                .filter(|entry| head_seq.is_some_and(|head| entry.seq > head))
                                .map(|entry| (entry.seq, entry)),
                        );
                        self.journal = merged.into_values().rev().take(JOURNAL_WINDOW).collect();
                        self.journal.reverse();
                        self.shell.motion.journal_refreshed();
                    }
                }
                // The session whose log was asked for last, and the
                // latest ask of it: a late answer about another is let go.
                Msg::SessionLog(agent, ask, result) => {
                    self.session_log.answer(&agent, ask, result);
                }
                Msg::Tasks(project, request, result) => {
                    // Only a reply to an ask still standing, for the
                    // project on view, moves the board.
                    let Some((asked_for, offset, ask)) = self.board_asks.remove(&request) else {
                        continue;
                    };
                    if let Some(board) = self.tasks.value_mut().filter(|b| b.project == project)
                        && board.pending_more == Some(request)
                    {
                        board.pending_more = None;
                    }
                    if asked_for != project
                        || self.selected_project_root().as_deref() != Some(project.as_str())
                    {
                        continue;
                    }
                    match result {
                        // A first page is the board anew, keeping a later
                        // page still on its way; a later page is appended
                        // only where it was asked for.
                        Ok((tasks, more, times)) if offset == 0 => {
                            let pending_more = self
                                .tasks
                                .value()
                                .filter(|b| b.project == project)
                                .and_then(|b| b.pending_more);
                            let board = Board {
                                project,
                                cards: tasks,
                                times,
                                more,
                                pending_more,
                            };
                            if let Some(ask) = ask {
                                self.tasks.answer(ask, Ok(board));
                            }
                        }
                        Ok((tasks, more, times)) => {
                            if let Some(board) =
                                self.tasks.value_mut().filter(|b| b.project == project)
                                && board.cards.len() == offset
                            {
                                board.cards.extend(tasks);
                                board.times.extend(times);
                                board.more = more;
                            }
                        }
                        // The board as last read stays on view, and the
                        // board says why it is not newer. A further page
                        // that failed is said at the window's foot: the
                        // board itself was read.
                        Err(error) => match ask {
                            Some(ask) => {
                                self.tasks.answer(ask, Err(error));
                            }
                            None => {
                                self.say(format!("More of the board could not be read: {error}"));
                            }
                        },
                    }
                    self.fill_card_draft();
                }
                // Only the latest ask's answer, about the project last
                // asked about: a later window or grouping supersedes the
                // old read, even for the same project. A failure is kept
                // beside the report as last read.
                Msg::Usage(project, request, result) => {
                    self.usage.answer(&project, request, result);
                }
                Msg::BranchReview(agent, ask, result) => {
                    // Only the session whose changes were asked for last,
                    // and the latest ask of them: a late answer about
                    // another, or an older one, is let go. A read that
                    // failed keeps the changes as last read beside it.
                    self.branch_review.answer(&agent, ask, result);
                }
                Msg::WorktreeRemoved(agent, result) => {
                    self.removing_worktree = None;
                    // The daemon reports the branch Git actually removed or
                    // retained. Never reconstruct this from a stale review.
                    let said = result.map(|(removed, note)| {
                        let outcome = if removed {
                            "Worktree and branch removed."
                        } else {
                            "Worktree removed; its branch was not deleted."
                        };
                        match note.filter(|note| !note.trim().is_empty()) {
                            Some(note) => format!("{outcome} {note}"),
                            None => outcome.to_owned(),
                        }
                    });
                    self.merge_outcome = Some((agent.clone(), said));
                    self.send(Cmd::Agents);
                    self.request_review(&agent);
                }
                Msg::BranchMerged(agent, result) => {
                    self.merging = None;
                    let said = result.map(|(target, commit)| {
                        let short: String = commit.chars().take(7).collect();
                        format!("Merged into {target} as {short}.")
                    });
                    self.merge_outcome = Some((agent.clone(), said));
                    self.request_review(&agent);
                }
                Msg::AgentTokens(result) => {
                    // A failed read keeps the last counts: tokens are a
                    // footnote on a row, not worth a message of their own.
                    if let Ok(report) = result {
                        self.agent_tokens = report.tokens();
                        self.agent_context = report.context;
                    }
                }
                Msg::TaskCreated(project, request, result) => {
                    // Only the filing this reply answers: a draft typed
                    // since, after a refusal, keeps its text.
                    if let Some(draft) = self.shell.task_drafts.get_mut(&project)
                        && draft.sending == Some(request)
                    {
                        draft.sending = None;
                        match result {
                            Ok(()) => {
                                draft.title.clear();
                                draft.acceptance.clear();
                                draft.error = None;
                                self.shell.drafts.changed();
                            }
                            Err(error) => draft.error = Some(error),
                        }
                    }
                    self.request_tasks();
                }
                Msg::TaskChanged(result) => match result {
                    Ok(()) => {
                        self.request_tasks();
                        if let Some(open) = self.task_open.clone() {
                            self.request_card(open);
                        }
                    }
                    Err(error) => self.say(error),
                },
                Msg::CardEdited(task, change, draft, result) => match result {
                    Ok(()) => {
                        if let Some(draft) = draft {
                            self.card_saved(&task, &change, draft);
                        }
                        self.request_tasks();
                        if let Some(open) = self.task_open.clone() {
                            self.request_card(open);
                        }
                    }
                    Err(error) => self.say(error),
                },
                // The card says a read that failed, beside its detail as
                // last read. An answer about a card no longer open, or to
                // an ask that is no longer the latest, is let go.
                Msg::TaskDetail(task, ask, result) => {
                    if self.task_open.as_ref() == Some(&task) {
                        self.card.answer(ask, result.map(|detail| *detail));
                    }
                }
                Msg::Boards(project, result) => match result {
                    Ok(boards) => {
                        self.boards.insert(project, boards);
                    }
                    Err(error) => self.say(format!("The boards could not be read: {error}")),
                },
                Msg::Workspace(project, result) => match result {
                    Ok(mut workspace) => {
                        // A read of the memory that failed keeps what was
                        // shown; the card says it could not be read again.
                        if matches!(workspace.memory, MemoryRead::Failed(_))
                            && let Some(before) = self.workspaces.get(&project)
                        {
                            workspace.memories = before.memories.clone();
                        }
                        // A project read again is on view: its saved search,
                        // if any, is asked again with it.
                        if let Some(form) = self.shell.memory.get_mut(&project)
                            && !form.query.trim().is_empty()
                        {
                            form.search_due = true;
                        }
                        self.workspaces.insert(project, *workspace);
                        self.ask_due_memory_search();
                    }
                    Err(error) => self.say(error),
                },
                Msg::MemorySearched(project, query, result) => {
                    let form = self.shell.memory.entry(project).or_default();
                    // Only the answer to the words on view now.
                    if form.query.trim() == query {
                        match result {
                            Ok(found) => form.results = Some((query, found)),
                            Err(error) => {
                                self.say(format!("Memory could not be searched: {error}"))
                            }
                        }
                    }
                }
                Msg::MemoryAdded(project, text, result) => {
                    let form = self.shell.memory.entry(project.clone()).or_default();
                    form.adding = None;
                    match result {
                        // The draft goes only once kept, and only if it is
                        // still what was sent.
                        Ok(()) => {
                            if form.draft.trim() == text {
                                form.draft.clear();
                            }
                            self.send(Cmd::Workspace(project));
                        }
                        Err(error) => self.say(format!("The memory was not kept: {error}")),
                    }
                }
                Msg::Palette(project, read) => match read {
                    PaletteRead::Roles(roles) => {
                        self.palettes.insert(project, Some(roles));
                    }
                    PaletteRead::Unsupported => {
                        self.palettes.insert(project, None);
                    }
                    // Kept as it was, and asked again with the next list.
                    PaletteRead::Failed => {
                        self.palettes_asked.remove(&project);
                    }
                },
                Msg::BoardActed(project, result) => {
                    if let Err(error) = result {
                        self.say(error);
                    }
                    if self.palettes.contains_key(&project) {
                        self.send(Cmd::Palette(project.clone()));
                    }
                    self.send(Cmd::Workspace(project));
                    self.request_tasks();
                    if let Some(open) = self.task_open.clone() {
                        self.request_card(open);
                    }
                    if let shell::PlanPane::Open(open) = &self.shell.plan {
                        let open = open.plan.id.clone();
                        self.send(Cmd::PlanGet(open));
                    }
                    if self.screen == Screen::Todo {
                        self.request_todo();
                    }
                }
                // The page says a read that failed, beside the list as
                // last read; an answer to an ask that is no longer the
                // latest is let go.
                Msg::Todo(ask, result) => {
                    self.todo.answer(ask, result);
                }
                Msg::PlanSaved(save, result) => {
                    // Only the draft that sent a save takes its answer. A
                    // draft that has taken its place since (a new plan
                    // begun, another plan opened, this one opened anew) is
                    // a different one: a late answer must not give it
                    // another plan's id and revision, under which its next
                    // save would overwrite that plan, nor free it from a
                    // save of its own that is still out.
                    match result {
                        // Kept by the daemon for a draft that is no longer
                        // in the editor, what is there now is left alone.
                        Ok(plan) => {
                            let (plan, tasks) = *plan;
                            self.shell.plan.kept(save, plan, tasks);
                        }
                        // Said, and nothing read in its place: what the
                        // person wrote stays in the editor, on the revision
                        // it was written from, until they save it again or
                        // open the plan anew. A refusal of a draft that is
                        // gone is said too, and touches nothing.
                        Err(error) => {
                            self.shell.plan.refused(save);
                            self.say(error);
                        }
                    }
                }
                Msg::Plan(result) => match result {
                    // Taken by the pane that is waiting for this plan or
                    // is on it, and by no other: not one the person has
                    // since asked another plan of, and not a new plan's.
                    Ok(plan) => {
                        let (plan, tasks) = *plan;
                        self.shell.plan.read(plan, tasks);
                    }
                    Err(error) => self.say(error),
                },
                Msg::Pauses(pauses) => self.pauses = pauses,
                Msg::Paused(request, result) => self.complete_pause(request, result),
                Msg::Activity(activity) => {
                    self.activity_seen = true;
                    self.held_cards.clear();
                    self.queued_inputs = activity
                        .iter()
                        .filter_map(|a| a.queued_inputs.map(|count| (a.agent.to_string(), count)))
                        .collect();
                    self.awaiting_receipt = activity
                        .iter()
                        .filter_map(|a| {
                            a.awaiting_receipt.map(|count| (a.agent.to_string(), count))
                        })
                        .collect();
                    self.identity = activity
                        .iter()
                        .filter_map(|a| a.identity().map(|status| (a.agent.to_string(), status)))
                        .collect();
                    let fresh: BTreeMap<String, Activity> = activity
                        .into_iter()
                        .map(|a| {
                            let id = a.agent.to_string();
                            if self.link.is_up() && !a.held_cards.is_empty() {
                                self.held_cards.insert(id.clone(), a.held_cards);
                            }
                            (id, a.activity)
                        })
                        .collect();
                    self.note_completions(&fresh);
                    self.activity = fresh;
                }
                Msg::SecretReviews(reviews) => {
                    if self.link.is_up() {
                        self.secrets.refresh(reviews, Utc::now());
                    }
                }
                Msg::SecretCompleted => {
                    self.send(Cmd::SecretReviews);
                }
                Msg::Restarts(generation, outlooks) => {
                    self.restarts_answered(generation, outlooks);
                }
                Msg::Questions(questions) => {
                    if self
                        .shell
                        .file_review
                        .as_ref()
                        .is_some_and(|id| !questions.iter().any(|q| &q.id == id))
                    {
                        self.shell.file_review = None;
                    }
                    // Forget drafts for questions nobody is waiting on any
                    // more, so the map does not grow with the session — but
                    // not one still in flight, whose question the daemon
                    // has already forgotten.
                    let before = self.shell.answers.len();
                    self.shell.answers.retain(|id, _| {
                        self.sending.contains(id) || questions.iter().any(|q| q.id == *id)
                    });
                    if self.shell.answers.len() != before {
                        self.shell.drafts.changed();
                    }
                    self.shell.forms.retain(|id, draft| questions.iter().any(|q| q.id == *id
                        && !q.expired(Utc::now()) && matches!(&q.presentation,
                            Some(agentdocker_core::QuestionPresentation::McpForm { schema, .. }) if schema == &draft.schema)));
                    // A failed answer's reason is shown beside its question;
                    // once the question is gone there is nowhere to show it.
                    self.shell.answer_errors.retain(|id, _| {
                        self.sending.contains(id) || questions.iter().any(|q| q.id == *id)
                    });
                    self.questions = questions;
                }
                Msg::Answered(id, result) => {
                    self.sending.remove(&id);
                    match result {
                        Ok(()) => {
                            // A denial written with words: they go to the
                            // agent now the denial is accepted.
                            let mut note_send = None;
                            let note = self
                                .shell
                                .answers
                                .get(&id)
                                .map(|note| note.trim().to_owned())
                                .filter(|note| !note.is_empty());
                            let denied = self
                                .shell
                                .chosen_answers
                                .get(&id)
                                .is_some_and(|chosen| chosen.eq_ignore_ascii_case("deny"));
                            if denied
                                && let Some(note) = note
                                && let Some(question) = self
                                    .questions
                                    .iter()
                                    .find(|q| q.id == id && q.presentation.is_some())
                            {
                                // It opens with what did not happen, so the
                                // words read rightly however late they land.
                                let refused = match &question.presentation {
                                    Some(
                                        agentdocker_core::QuestionPresentation::CodexCommand {
                                            command,
                                            ..
                                        },
                                    ) => format!("Denied `{command}`"),
                                    Some(agentdocker_core::QuestionPresentation::CodexFiles {
                                        ..
                                    }) => "Denied the file changes".to_owned(),
                                    _ => "Denied".to_owned(),
                                };
                                // Kept until the daemon takes it, so a
                                // refusal after the denial loses nothing.
                                let text = format!("{refused}: {note}");
                                self.shell.deny_notes.insert(
                                    id.clone(),
                                    shell::DenyNote {
                                        agent: question.from.clone(),
                                        text: text.clone(),
                                        failed: None,
                                    },
                                );
                                note_send =
                                    Some(Cmd::DenyNote(id.clone(), question.from.clone(), text));
                            }
                            self.shell.forms.remove(&id);
                            self.shell.picked.remove(&id);
                            if self.shell.answers.remove(&id).is_some() {
                                self.shell.drafts.changed();
                            }
                            if self.shell.file_review.as_ref() == Some(&id) {
                                self.shell.file_review = None;
                            }
                            self.questions.retain(|q| q.id != id);
                            if self.shell.pending_answer_reveal.as_ref() == Some(&id) {
                                self.shell.pending_answer_reveal = None;
                                self.shell.reveal_next_question = true;
                            }
                            // The answer is on screen; the note goes to its
                            // agent after it.
                            if let Some(cmd) = note_send {
                                self.send(cmd);
                            }
                        }
                        // The draft stays exactly where it was, so nothing
                        // typed is lost to a daemon that was not listening.
                        Err(reason) => {
                            if self.shell.pending_answer_reveal.as_ref() == Some(&id) {
                                self.shell.pending_answer_reveal = None;
                            }
                            self.shell.answer_errors.insert(id, reason.clone());
                            self.say(reason);
                        }
                    }
                }
                Msg::Event(event) => self.on_event(*event),
                Msg::Connected(from) => {
                    // A new connection, to another daemon perhaps: what
                    // the last one said of itself is asked again
                    // (`Link::connected`), and so is everything it serves.
                    // A call asked on an earlier connection does not make
                    // one.
                    if self.link.connected(from) {
                        // Every palette is asked again with the next list,
                        // kept until it answers.
                        self.palettes_asked.clear();
                        for cmd in [
                            Cmd::Ping,
                            Cmd::Me,
                            Cmd::Agents,
                            Cmd::Leases,
                            Cmd::Discovered,
                            Cmd::Runtimes,
                            Cmd::Connector,
                            Cmd::Questions,
                            Cmd::SecretReviews,
                            Cmd::Activity,
                            Cmd::Inbox,
                            Cmd::Pauses,
                        ] {
                            self.send(cmd);
                        }
                        // Whether this daemon keeps conversations is its
                        // own to say: a window taken through an upgrade
                        // asks the new one, and leaves the legacy Inbox
                        // when it answers.
                        self.send(Cmd::Conversations(self.conversation_scope()));
                        // Another daemon, perhaps: whatever the last one said
                        // is dropped and asked again, and a read still in
                        // flight on the old connection is not waited for.
                        self.restarts_in_flight = None;
                        self.invalidate_restarts(None);
                        if let Some(project) = &self.journal_project {
                            self.request_journal(project.clone());
                        }
                        // A usage screen opened while the daemon was away
                        // has asked nothing; it asks now.
                        if self.screen == Screen::Usage {
                            self.request_usage();
                        }
                        // And what a page on view read from the last
                        // connection is read from this one.
                        if self.screen == Screen::Todo {
                            self.request_todo();
                        }
                        if let Some(open) = self.task_open.clone() {
                            self.request_card(open);
                        }
                        if let Some(selected) = self.shell.selected.clone() {
                            self.request_review(&selected);
                            // Its log too, while its delivery review is
                            // open: the read that was out was given up.
                            if self.shell.review_delivery {
                                self.request_session_log(selected);
                            }
                        }
                        if self.screen == Screen::Board {
                            self.request_tasks();
                        }
                    }
                }
                // A call asked on an earlier connection failed against
                // the daemon of that time: it says nothing of this one.
                Msg::Disconnected(from, reason) => {
                    if self.link.lost(from, reason) {
                        self.check_recovery();
                        self.secrets.disconnect();
                        self.held_cards.clear();
                        // Nothing the lost connection said, or still owes,
                        // is installed after it: every generation in flight
                        // ends.
                        self.restarts.clear();
                        self.restarts_generation += 1;
                        self.restarts_owed = false;
                        self.restarts_in_flight = None;
                        // A page asked for will not come: a notification's
                        // search ends rather than wait on it, and nothing
                        // that was being read is waited for either. Usage's
                        // next request is not deduplicated against the read
                        // that was out.
                        self.shell.route.end_search();
                        self.give_up_reads();
                        self.usage_out = None;
                    }
                }
                Msg::Status(text) => self.say(text),
                Msg::Desktop(result) => self.desktop.receive(result),
                Msg::Adopted(pid, result) => {
                    self.shell.adopting.remove(&pid);
                    match result {
                        Ok(_) => {}
                        Err(error) => self.say(format!("Could not connect that session: {error}")),
                    }
                }
                Msg::Daemon(asked, info) => {
                    if self.own_release.is_none() {
                        self.own_release = agentdocker_host::procinfo::executable_path()
                            .ok()
                            .and_then(|path| installed_release(&path));
                    }
                    // The daemon that answers says who it is. A ping asked
                    // on another connection was answered by the daemon of
                    // that time, replaced since perhaps: it is not this
                    // one's.
                    if let Some(service) = self.link.answering(asked) {
                        service.info = Some(info);
                    }
                }
                Msg::DaemonRestarted(result) => {
                    self.daemon_restarting = false;
                    match result {
                        Ok(()) => {
                            // Ask again now, so the notice clears without
                            // waiting for a reconnect to notice.
                            self.send(Cmd::Ping);
                        }
                        Err(error) => {
                            self.say(format!("Could not restart the background service: {error}"))
                        }
                    }
                }
                Msg::UpdateChecked(result) => {
                    if self.desktop.prefix.trim().is_empty() {
                        self.desktop.receive_update(result);
                    } else {
                        self.desktop.checking_updates = false;
                    }
                }
                Msg::Setup(result) => {
                    self.setup_busy = false;
                    match result {
                        Ok(value) if value.get("daemon_reachable").is_some() => {
                            self.setup_health = Some(value)
                        }
                        Ok(value) if value.get("plans").is_some() => {
                            if let Some(count) = value["skipped_receipts"]
                                .as_u64()
                                .filter(|count| *count > 0)
                            {
                                self.say(format!(
                                    "{count} saved setup receipt(s) could not be read; the files were preserved"
                                ));
                            }
                            self.setup_history =
                                value["plans"].as_array().cloned().unwrap_or_default();
                        }
                        Ok(value) => {
                            self.setup_plan = Some(value);
                            self.send(Cmd::Runtimes);
                        }
                        Err(error) => {
                            self.shell.setup_error = Some(error.clone());
                            self.say(error);
                        }
                    }
                }
                Msg::Console(text) => {
                    self.console_running = self.console_running.saturating_sub(1);
                    // Appended, not replaced: a terminal keeps what it
                    // said, and the command that produced this is
                    // already above it.
                    self.append_console(text.trim_end());
                    self.append_console("\n");
                }
                Msg::Launched(result) => {
                    self.shell.start = None;
                    match result {
                        Ok(id) => {
                            self.shell.launch = false;
                            // The new session comes on view as any other
                            // does: selected, its changes asked for, the
                            // open menu and the last session's panels
                            // closed (`select_session`).
                            self.select_session(id.clone());
                            // What it was asked to do is its first message:
                            // queued now, delivered when it takes input.
                            let prompt = std::mem::take(&mut self.shell.launch_prompt);
                            if !prompt.trim().is_empty() {
                                self.send(Cmd::SessionSend(id.clone(), prompt));
                            }
                            // Its terminal opens once it is listed: what it
                            // asks before it starts (Claude's folder trust and
                            // channel consent) is answered there, and nothing
                            // else would show it.
                            self.shell.attach_when_listed = Some((id, None));
                            self.send(Cmd::Agents);
                        }
                        Err(error) => self.shell.alerts.raise(Source::Launch, error),
                    }
                }
                Msg::Reconnected(result) => {
                    self.shell.start = None;
                    match result {
                        Ok((id, generation)) => {
                            self.select_session(id.clone());
                            self.shell.attach_when_listed = Some((id, generation));
                            self.send(Cmd::Agents);
                        }
                        Err(error) => self.shell.alerts.raise(Source::Reconnect, error),
                    }
                }
                // Asked on another connection: neither the list nor
                // what the daemon keeps is this one's, which is asked
                // its own.
                Msg::Conversations(asked, _) if self.link.answering(asked).is_none() => {}
                Msg::Conversations(asked, result) => match result {
                    Ok(conversations) => {
                        self.answer_conversations(asked, true);
                        self.conversations = conversations;
                        self.read_hidden_conversations();
                        // A thread opened before the daemon answered (a
                        // notification at launch) names its conversation now.
                        if self.shell.inbox_open && self.shell.conversation.is_none() {
                            self.adopt_inbox_thread();
                        } else if let Some(open) = self.shell.conversation.clone()
                            && matches!(self.screen, Screen::Questions | Screen::Chat)
                        {
                            // Reading the open conversation as its history
                            // arrives marks it read; a conversation that
                            // gained unread words while open is fetched again.
                            self.send(Cmd::History(open, self.history_epoch));
                        }
                    }
                    // `invalid`, which a daemon that has never heard of the
                    // request answers. From one that has listed
                    // conversations on this connection it is about that
                    // one request, not about what the daemon keeps, and
                    // the screen stays as it is: it used to turn Messages
                    // off for the rest of the window's life.
                    Err(error) => {
                        let known = self.link.conversations();
                        if known != link::Capability::Answered(true) {
                            if known.shown().is_none() {
                                eprintln!("conversations unavailable, the inbox stays: {error}");
                            }
                            self.answer_conversations(asked, false);
                        }
                    }
                },
                Msg::Delivery(message, result) => {
                    // An older daemon has no `delivery`: nothing is shown,
                    // rather than a failure under every message.
                    if let Ok(recipients) = result {
                        self.deliveries.insert(message, recipients);
                    }
                }
                Msg::History(conversation, epoch, messages) => {
                    if epoch != self.history_epoch {
                        continue;
                    }
                    let open = self.shell.conversation.as_deref() == Some(conversation.as_str());
                    // Reading is seeing: only the pane on view marks read, never
                    // the list a narrow window shows instead of it.
                    if open
                        && self.conversation_pane_visible()
                        && let Some(last) = messages.last()
                        && self
                            .conversations
                            .iter()
                            .any(|c| c.conversation.as_str() == conversation && c.unread > 0)
                    {
                        self.send(Cmd::MarkRead(conversation.clone(), last.seq));
                    }
                    // A short newest page is the whole archive; a full one
                    // says nothing about what came before it.
                    if messages.len() < HISTORY_PAGE {
                        self.history_complete.insert(conversation.clone());
                    } else {
                        self.history_complete.remove(&conversation);
                    }
                    // Earlier pages already shown stay in front of the newest.
                    let mut merged: Vec<_> = self
                        .history
                        .remove(&conversation)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| messages.first().is_none_or(|first| m.seq < first.seq))
                        .collect();
                    merged.extend(messages);
                    self.keep_history(conversation.clone(), merged);
                    if let Some(seek) = self.shell.route.seek_mut()
                        && seek.conversation == conversation
                    {
                        seek.refresh_pending = false;
                    }
                    self.seek_archived(&conversation);
                }
                Msg::HistoryEarlier(conversation, epoch, earlier) => {
                    if epoch != self.history_epoch {
                        continue;
                    }
                    if earlier.len() < HISTORY_PAGE {
                        self.history_complete.insert(conversation.clone());
                    }
                    let mut shown = self.history.remove(&conversation).unwrap_or_default();
                    let first = shown.first().map(|m| m.seq);
                    let mut merged: Vec<_> = earlier
                        .into_iter()
                        .filter(|m| first.is_none_or(|f| m.seq < f))
                        .collect();
                    merged.append(&mut shown);
                    self.keep_history(conversation.clone(), merged);
                    self.seek_archived(&conversation);
                }
                Msg::Thread(epoch, root, replies) => {
                    if epoch == self.history_epoch
                        && self.shell.thread.as_ref() == Some(&root.envelope.id)
                    {
                        self.thread = Some((root, replies));
                    }
                }
                Msg::ThreadGone(root, epoch) => {
                    // Pruned under the person: the thread closes rather than
                    // stay on view as if it were still there.
                    if epoch == self.history_epoch && self.shell.thread.as_ref() == Some(&root) {
                        self.shell.thread = None;
                        self.thread = None;
                    }
                }
                Msg::ConversationSent(key, result) => {
                    let (conversation, _) = split_draft_key(&key);
                    let conversation = conversation.to_owned();
                    let draft = self.shell.conversation_drafts.entry(key).or_default();
                    match result {
                        Ok(receipt) => {
                            draft.complete(Ok(()));
                            draft.readiness = receipt.readiness;
                            self.send(Cmd::History(conversation, self.history_epoch));
                            if let Some(root) = self.shell.thread.clone() {
                                self.send(Cmd::Thread(root, self.history_epoch));
                            }
                            self.send(Cmd::Conversations(self.conversation_scope()));
                        }
                        Err(error) => draft.complete(Err(error)),
                    }
                    self.shell.drafts.changed();
                }
                Msg::SessionSent(id, result) => {
                    if let Some(entry) = self.shell.session_drafts.get_mut(&id) {
                        match result {
                            Ok(receipt) => {
                                entry.queued = Some(receipt.message);
                                entry.draft.readiness = receipt.readiness;
                                entry.draft.complete(Ok(()));
                            }
                            Err(error) => entry.draft.complete(Err(error)),
                        }
                    }
                    self.shell.drafts.changed();
                    // A note that waited for this send to finish goes into
                    // the message box now.
                    self.place_failed_notes();
                }
                Msg::DenyNoteSent(question, result) => match result {
                    Ok(()) => {
                        // Its saved copy goes with it; the note is in the
                        // conversation, nothing more to say.
                        if self.shell.deny_notes.remove(&question).is_some() {
                            self.shell.drafts.changed();
                        }
                    }
                    Err(error) => {
                        if let Some(note) = self.shell.deny_notes.get_mut(&question) {
                            note.failed = Some(error);
                        }
                        self.place_failed_notes();
                    }
                },
            }
        }
        // Nothing is asked of a daemon that is not there: each request
        // would wait out its start timeout, and the queue would outrun the
        // worker. Coming back re-reads everything anyway.
        if self.link.is_up() && self.last_refresh.elapsed() >= REFRESH {
            self.last_refresh = Instant::now();
            // Asked on every connection until its daemon says no: a
            // window taken through an upgrade asks the new one.
            if self.link.conversations().ask() {
                self.send(Cmd::Conversations(self.conversation_scope()));
            }
            for cmd in [
                Cmd::Agents,
                Cmd::Leases,
                Cmd::Discovered,
                Cmd::Questions,
                Cmd::SecretReviews,
                Cmd::Activity,
                Cmd::Inbox,
            ] {
                self.send(cmd);
            }
            self.request_deliveries();
        }
        if self.link.is_up() && self.last_runtimes.elapsed() >= RUNTIMES_REFRESH {
            self.last_runtimes = Instant::now();
            self.send(Cmd::Runtimes);
            // Git observations arrive after a commit's event. Reconcile
            // only a displayed board with work, never preempt another page.
            if self.screen == Screen::Board
                && self.board_asks.is_empty()
                && self
                    .tasks
                    .value()
                    .is_some_and(|b| b.cards.iter().any(|t| t.open() && t.assignee.is_some()))
            {
                self.request_tasks();
            }
        }
    }

    /// Keep the screens current from the stream instead of polling. A
    /// reconnect replays recent events so nothing produced while the
    /// window was disconnected is missed; anything already taken is not
    /// taken again.
    fn on_event(&mut self, event: Event) {
        if event.seq != 0 {
            if event.seq <= self.last_seq {
                return;
            }
            self.last_seq = event.seq;
        }
        // The session on view committed, moved or was merged: its Changes
        // are read again.
        if let EventKind::AgentVcsChanged { agent, .. }
        | EventKind::Committed { agent, .. }
        | EventKind::BranchMerged { agent, .. } = &event.kind
            && self.shell.selected.as_deref() == Some(agent.as_str())
        {
            let agent = agent.to_string();
            self.request_review(&agent);
        }
        match &event.kind {
            EventKind::AgentCreated { .. }
            | EventKind::AgentStarted { .. }
            | EventKind::AgentStopping { .. }
            | EventKind::AgentExited { .. }
            | EventKind::AgentRemoved { .. }
            | EventKind::AgentReconciled { .. }
            | EventKind::HumanLocationChanged { .. }
            | EventKind::AgentVcsChanged { .. }
            | EventKind::AgentTeamChanged { .. }
            | EventKind::AdapterContactReported { .. } => {
                self.send(Cmd::Agents);
                if let EventKind::AgentExited { agent, .. } = &event.kind {
                    let agent = agent.to_string();
                    self.invalidate_restarts(Some(&agent));
                }
            }
            EventKind::InputRetained { .. }
            | EventKind::InputRetentionCleared { .. }
            | EventKind::InputDeliveryReported { .. }
            | EventKind::InputBoundaryMissed { .. }
            | EventKind::InputBoundaryCleared { .. }
            | EventKind::AgentPtyChannelUpdated { .. }
            | EventKind::InputHeldForTyping { .. }
            | EventKind::InputBound { .. }
            | EventKind::CodexQueueRecovered { .. }
            | EventKind::InputUnbound { .. }
            | EventKind::InputControllerEnded { .. }
            | EventKind::InputControllerLaunched { .. }
            | EventKind::InputControllerLaunchFailed { .. }
            | EventKind::InputRestartsExhausted { .. }
            | EventKind::InputRestartsReset { .. }
            | EventKind::InputControllerUpgraded { .. }
            | EventKind::InputResumed { .. }
            | EventKind::SessionResumed { .. }
            | EventKind::SessionDuplicatesFolded { .. } => {
                self.send(Cmd::Agents);
                self.send(Cmd::Activity);
            }
            EventKind::TaskCreated { task, .. }
            | EventKind::TaskPulled { task, .. }
            | EventKind::TaskMoved { task, .. }
            | EventKind::TaskUpdated { task, .. }
            | EventKind::TaskArchived { task, .. }
            | EventKind::TaskUnarchived { task, .. }
            | EventKind::TaskCommented { task, .. }
            | EventKind::TaskUnblocked { task, .. }
            | EventKind::TaskCommentChanged { task, .. } => {
                if matches!(
                    &event.kind,
                    EventKind::TaskPulled { .. }
                        | EventKind::TaskMoved { .. }
                        | EventKind::TaskUpdated { .. }
                        | EventKind::TaskArchived { .. }
                        | EventKind::TaskUnarchived { .. }
                ) {
                    self.send(Cmd::Activity);
                }
                // An archived card is no place to go back to.
                if let EventKind::TaskArchived { task, .. } = &event.kind {
                    self.shell.history.forget_card(task);
                }
                if self.task_open.as_ref() == Some(task) {
                    self.request_card(task.clone());
                }
                self.request_tasks();
                if self.screen == Screen::Todo {
                    self.request_todo();
                }
            }
            EventKind::BoardChanged { .. } => {
                if let Some(project) = self.selected_project_root() {
                    self.send(Cmd::Boards(project));
                }
            }
            // The event names a project by id, not root: every palette
            // read is read again, a handful of small reads.
            // A read still on its way may hold the old roles; asked again
            // after it, the newer read is the one that lands.
            EventKind::RoleChanged { .. } => {
                let projects: BTreeSet<String> = self
                    .palettes
                    .keys()
                    .chain(self.palettes_asked.iter())
                    .cloned()
                    .collect();
                for project in projects {
                    self.send(Cmd::Palette(project));
                }
            }
            EventKind::RuleChanged { .. }
            | EventKind::TagChanged { .. }
            | EventKind::PlanChanged { .. }
            | EventKind::ProjectFileChanged { .. }
            | EventKind::MemoryAdded { .. }
            | EventKind::MemoryForgotten { .. }
            | EventKind::MemoryRetired { .. } => {
                // Every saved search may now answer differently: each is asked
                // again when its project is on view, this one at once.
                if matches!(
                    event.kind,
                    EventKind::MemoryAdded { .. }
                        | EventKind::MemoryForgotten { .. }
                        | EventKind::MemoryRetired { .. }
                ) {
                    for form in self.shell.memory.values_mut() {
                        if !form.query.trim().is_empty() {
                            form.search_due = true;
                        }
                    }
                    self.ask_due_memory_search();
                }
                if let Some(project) = self.selected_project_root() {
                    self.send(Cmd::Workspace(project));
                }
                if let EventKind::PlanChanged { plan, .. } = &event.kind
                    && matches!(&self.shell.plan, shell::PlanPane::Open(open) if open.plan.id == *plan)
                {
                    self.send(Cmd::PlanGet(plan.clone()));
                }
                if let Some(open) = self.task_open.clone() {
                    self.request_card(open);
                }
            }
            EventKind::RuleFired { .. } => {}
            // Collection moved: the report on view is read again, only
            // while it is on view.
            EventKind::UsageRecorded { .. }
            | EventKind::UsageReconciled { .. }
            | EventKind::UsageJoined { .. }
            | EventKind::UsageEmissionRecorded { .. } => {
                if self.screen == Screen::Usage {
                    self.request_usage();
                }
            }
            EventKind::ProjectPaused { .. } | EventKind::ProjectResumed { .. } => {
                self.send(Cmd::Pauses);
            }
            EventKind::ProviderAvailabilityReported {
                agent,
                availability,
                ..
            } => {
                if let Some(record) = self.agents.iter_mut().find(|a| a.id == *agent) {
                    record.provider_availability = Some(availability.clone());
                }
                let blocked: Vec<_> = self
                    .agents
                    .iter()
                    .filter(|a| agentdocker_core::provider_block(a, &self.agents).is_some())
                    .map(|a| a.id.to_string())
                    .collect();
                self.shell.unviewed_done.retain(|id| !blocked.contains(id));
                self.send(Cmd::Agents);
                self.send(Cmd::Activity);
            }
            EventKind::InboxAcknowledged { .. } | EventKind::MessagesCaughtUp { .. } => {
                self.send(Cmd::Activity)
            }
            EventKind::AgentActivityReported { agent, observation } => {
                // Routine Working heartbeats for an agent already known to be
                // live and Working do not change standing or dock state; keep
                // its timestamp current in place instead of triggering two
                // daemon refreshes and extra software-renderer repaints.
                let same_working = observation.activity
                    == agentdocker_core::ReportedActivity::Working
                    && observation.reason.is_none()
                    && observation.detail.is_none()
                    && matches!(
                        self.activity.get(agent.as_str()),
                        Some(Activity::Working { .. })
                    )
                    && self
                        .agents
                        .iter()
                        .any(|a| a.id == *agent && a.status.is_live());
                if same_working {
                    self.activity.insert(
                        agent.to_string(),
                        Activity::Working {
                            since: observation.observed_at,
                        },
                    );
                } else {
                    self.send(Cmd::Agents);
                    self.send(Cmd::Activity);
                }
            }
            EventKind::AgentJudgedNeedsYou { .. } | EventKind::AgentJudgmentCleared { .. } => {
                self.send(Cmd::Agents);
                self.send(Cmd::Activity);
            }
            // The three-part answer changed, a word that expired on the
            // daemon's tick included: its chips are read again.
            EventKind::AgentStatusChanged { .. } => self.send(Cmd::Activity),
            EventKind::RoleSet { .. }
            | EventKind::AgentRenamed { .. }
            | EventKind::AgentModelReported { .. }
            | EventKind::AgentLaunchedBy { .. } => self.send(Cmd::Agents),
            EventKind::LeaseClaimed { lease, .. }
            | EventKind::LeaseRenewed { lease, .. }
            | EventKind::LeaseReleased { lease, .. }
            | EventKind::LeaseExpired { lease, .. }
            | EventKind::LeaseTransferred { lease, .. } => {
                self.send(Cmd::Leases);
                if lease.resource.kind() == "task" {
                    self.send(Cmd::Activity);
                }
                if self.screen == Screen::Board {
                    self.request_tasks();
                }
            }
            EventKind::CodeVerdictGiven { .. }
            | EventKind::CodeVerdictSuperseded { .. }
            | EventKind::AuthorshipRecorded { .. }
            | EventKind::WorktreeWitnessed { .. }
            | EventKind::WorktreeRemoved { .. }
                if self.screen == Screen::Board =>
            {
                self.request_tasks()
            }
            EventKind::AgentDiscovered { .. } | EventKind::AgentVanished { .. } => {
                self.send(Cmd::Discovered);
            }
            // A question is worth showing the moment it is asked, not on
            // the next two-second sweep: somebody is blocked on it.
            EventKind::MessageSent { kind, .. } if kind == "question" || kind == "answer" => {
                self.send(Cmd::Questions);
                self.on_conversation_activity();
            }
            EventKind::MessageSent { .. }
            | EventKind::ConversationRead { .. }
            | EventKind::ChannelInvited { .. }
            | EventKind::ChannelOpened { .. }
            | EventKind::ChannelJoined { .. }
            | EventKind::ChannelLeft { .. }
            | EventKind::ChannelClosed { .. } => self.on_conversation_activity(),
            // What the daemon pruned must not live on here: the archives
            // are dropped and the open one read again.
            EventKind::MessagesPruned { .. } => {
                self.history_epoch += 1;
                self.history.clear();
                self.history_complete.clear();
                self.thread = None;
                // A notification's search starts over from the newest
                // page: the page it was waiting for is of the old archive.
                if let Some(seek) = self.shell.route.seek().cloned() {
                    self.start_archive_reveal(seek.conversation, seek.message);
                }
                self.on_conversation_activity();
            }
            EventKind::SecretReviewChanged { .. } => self.send(Cmd::SecretReviews),
            // Where a restart stands moved: its outlook is unknown until
            // read again. The event's own view is not installed; it is not
            // ordered against an answer, and could roll one back.
            EventKind::AgentRestartChanged { agent, .. }
            | EventKind::AgentRestartsExhausted { agent, .. }
            | EventKind::AgentRestartCleared { agent, .. }
            | EventKind::AgentRestarted { agent, .. } => {
                let agent = agent.to_string();
                self.invalidate_restarts(Some(&agent));
            }
            EventKind::QuestionClosed { .. }
            | EventKind::QuestionCancelled { .. }
            | EventKind::QuestionStale { .. } => self.send(Cmd::Questions),
            EventKind::JournalAppended { entry }
                if self.journal_project.as_deref() == Some(entry.project.as_str())
                    && self.journal.last().is_none_or(|last| last.seq < entry.seq) =>
            {
                self.journal.push(entry.clone());
                self.shell.motion.journal_refreshed();
                let excess = self.journal.len().saturating_sub(JOURNAL_WINDOW);
                self.journal.drain(..excess);
            }
            _ => {}
        }
    }

    /// A turn just finished: an agent that was working or blocked is now
    /// idle or gone. That is the observed state; whether anyone saw it is
    /// a separate question, answered here once and then only by the user.
    /// A completion on the screen the user is looking at, in a focused
    /// window, is viewed as it happens; every other one waits for them.
    /// A session that stops for the person in its own terminal while the
    /// window is not in front is told as well.
    fn note_completions(&mut self, fresh: &BTreeMap<String, Activity>) {
        let telling = self.shell.unfocused && self.settings.notify_finished && self.smoke.is_none();
        for (id, now) in fresh {
            if telling
                && matches!(now, Activity::Waiting { .. })
                && !matches!(self.activity.get(id), Some(Activity::Waiting { .. }))
                && self
                    .agents
                    .iter()
                    .any(|a| a.id.as_str() == id && a.status.is_live())
            {
                self.shell.wait_notices.push((id.clone(), Instant::now()));
            }
            let was_busy = matches!(
                self.activity.get(id),
                Some(Activity::Working { .. } | Activity::Blocked { .. })
            );
            if !was_busy || !matches!(now, Activity::Idle { .. } | Activity::Finished) {
                continue;
            }
            if self
                .agents
                .iter()
                .any(|a| a.id.as_str() == id && self.delivery_needs_you(a))
            {
                continue;
            }
            let on_screen = matches!(self.screen, Screen::Agents | Screen::Chat)
                && !self.shell.unfocused
                && self.agents.iter().any(|a| {
                    a.id.as_str() == id
                        && a.project.as_ref().map(|p| p.root.as_path()) == self.selected_root()
                });
            if !on_screen {
                self.shell.unviewed_done.insert(id.clone());
                // Away from the window altogether: say so, quietly, unless
                // a message from them already waits for it: it goes on to
                // that next, and "finished" would be stale on arrival.
                let has_next = self.queued_inputs.get(id).is_some_and(|queued| *queued > 0);
                if telling && !has_next {
                    self.shell.finish_notices.push(id.clone());
                }
            }
        }
        // A session that started working again, or left, is no longer a
        // finished-and-unviewed one.
        self.shell.unviewed_done.retain(|id| {
            matches!(
                fresh.get(id),
                Some(Activity::Idle { .. } | Activity::Finished)
            )
        });
    }

    fn canonical_agent<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map(String::as_str).unwrap_or(id)
    }

    fn name_of(&self, id: &str) -> String {
        // The daemon writes its own notices (overlap rooms, receipts) as
        // `agentd`; that author is AgentDocker, not an unknown session.
        if id == "agentd" {
            return "AgentDocker".to_owned();
        }
        let id = self.canonical_agent(id);
        self.agents
            .iter()
            .find(|a| a.id.as_str() == id)
            .map(|a| self.display_name(a))
            // Not knowing the record does not prove the session ended.
            .unwrap_or_else(|| "an unknown session".to_owned())
    }

    /// The name a person reads for an agent: the tool, with the session's
    /// own id once the project holds another session of that tool
    /// (*Claude Code · 6f1c2a9b*), or the name somebody chose. See `naming`.
    fn display_name(&self, agent: &AgentRecord) -> String {
        self.naming().display(agent)
    }

    /// Whether a live agent is stopped for the person in its own terminal
    /// (a permission prompt, a question dialog), by its adapter's report.
    fn waits_for_person(&self, agent: &AgentRecord) -> bool {
        agent.status.is_live()
            && matches!(
                self.activity.get(agent.id.as_str()),
                Some(Activity::Waiting { .. })
            )
    }

    /// Whether an agent has a terminal to go to: the in-app one for an
    /// agent AgentDocker started with a terminal, its own for one it did
    /// not. Clicking such an agent goes there; any other opens its details.
    fn terminal_reachable(agent: &AgentRecord) -> bool {
        agent.status.is_live()
            && agent.spec.runtime != "human"
            && if agent.managed {
                agent.spec.tty
            } else {
                agent.pid.is_some() && agent.process_started_at.is_some()
            }
    }

    /// Where an agent's terminal is, for a person: *in Terminal
    /// (ttys005)*, *in tmux:%3*, *in AgentDocker*. `None` where nothing
    /// says.
    fn whereabouts(agent: &AgentRecord) -> Option<String> {
        if agent.managed {
            return agent.spec.tty.then(|| "in AgentDocker".to_owned());
        }
        match (&agent.session, Self::other_app(agent)) {
            (Some(session), _) => Some(format!("in {}", session.describe())),
            (None, Some(host)) => Some(format!("in {}", host.describe())),
            (None, None) => None,
        }
    }

    /// The action that goes to an agent's terminal, named for where it is.
    fn terminal_action(agent: &AgentRecord) -> String {
        if agent.managed {
            return "Open terminal".to_owned();
        }
        match (&agent.session, Self::other_app(agent)) {
            (Some(session), _) if session.kind == "tmux" || session.kind == "herdr" => {
                format!("Go to {} pane", session.kind)
            }
            (_, Some(host)) => format!("Go to {}", host.name),
            _ => "Open original terminal".to_owned(),
        }
    }

    /// The application an agent recorded its terminal in, unless that
    /// names AgentDocker itself: a record kept from before the walk passed
    /// over AgentDocker's own programs may, and the person is already
    /// here. Going there finds the terminal afresh.
    fn other_app(agent: &AgentRecord) -> Option<&agentdocker_core::terminal::Host> {
        agent
            .terminal
            .as_ref()
            .filter(|host| !host.is_agentdocker())
    }

    /// The live session the app runs with a terminal of its own whose
    /// process is `pid`, born at `started_at`: where an agent found under
    /// AgentDocker itself shows. A record of another process given the
    /// same number since is not it.
    fn in_app_session(
        &self,
        pid: u32,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Option<String> {
        self.agents
            .iter()
            .find(|a| {
                a.managed
                    && a.spec.tty
                    && a.status.is_live()
                    && a.pid == Some(pid)
                    && a.process_started_at == Some(started_at)
            })
            .map(|a| a.id.to_string())
    }

    /// The names of the current snapshot of records.
    pub(crate) fn naming(&self) -> naming::Naming<'_> {
        naming::Naming::new(&self.agents, &self.aliases)
    }

    /// Journal lines name agents as they registered; show them as people
    /// read them. The author is found by id, never by name: two records can
    /// share a name and only one of them wrote the line.
    fn journal_author(&self, entry: &JournalEntry) -> String {
        let agent = entry.agent.as_ref().and_then(|id| {
            let id = self.canonical_agent(id.as_str());
            self.agents.iter().find(|a| a.id.as_str() == id)
        });
        let name = agent
            .map(|a| self.display_name(a))
            .unwrap_or_else(|| entry.agent_name.clone());
        agentdocker_core::journal::escape_line(&name)
    }

    // ----- screens -------------------------------------------------------

    /// Open a session's terminal in the window. Every way one opens
    /// comes through here: the session's own **Open**, the native
    /// terminal's answer that the session runs under AgentDocker, and the
    /// terminal the window opens later for a launched or reconnected
    /// session. So this is where a terminal that could not be opened
    /// before stops being said: its terminal is open.
    fn attach(&mut self, agent: String, ctx: Wake) {
        self.shell.alerts.clear(Source::Terminal);
        if let Some(client) = &self.client {
            self.terminal = Some(Terminal::attach(client.clone(), agent, ctx));
        }
    }

    fn project_selector(&self, id: &str) -> String {
        self.agents
            .iter()
            .filter_map(|a| a.project.as_ref())
            .chain(self.shell.catalog.projects.iter().map(|e| &e.project))
            .find(|p| p.id().as_str() == id)
            .map_or_else(|| id.to_owned(), |p| p.root.to_string_lossy().into_owned())
    }
    /// Read the selected project's board, when there is one and the
    /// daemon is there: as many cards as are on view, so a board
    /// expanded past its first page stays expanded through a refresh.
    /// Read the open card's detail: the cards around it, the talk on it
    /// and what happened to it.
    pub(crate) fn request_card(&mut self, task: agentdocker_core::TaskId) {
        let ask = self.card.ask();
        self.send(Cmd::TaskDetail(task, ask));
    }

    /// The service went: every read gives up the ask it has out and the
    /// failure it shows (`Remote::give_up`). The rail says the service is
    /// away, so no page says it a second time; what each read last
    /// brought stays on view, and what is on view is asked for again when
    /// the service is back (`Msg::Connected`).
    fn give_up_reads(&mut self) {
        self.tasks.give_up();
        // The board's asks that are out go with its read. A further page
        // is taken through `board_asks` and added to the board as read,
        // not through the read's own answer, so it is retired here: a
        // page that answers late is not added and its failure is not
        // said, and **Show more** is not left waiting for it.
        self.board_asks.clear();
        if let Some(board) = self.tasks.value_mut() {
            board.pending_more = None;
        }
        self.todo.give_up();
        self.card.give_up();
        self.branch_review.give_up();
        self.session_log.give_up();
        self.usage.give_up();
    }

    /// Read every project's open cards, for To-do.
    pub(crate) fn request_todo(&mut self) {
        let ask = self.todo.ask();
        self.send(Cmd::Todo(ask));
    }

    /// Read a session's branch against the main folder's.
    ///
    /// Only the selected session's: the changes on view are one read
    /// about one session, and a read of another's would take its place.
    /// A merge or a removal that finishes after the person has moved on
    /// asks for the changes of a session no longer on view; that one is
    /// read when it is next selected.
    pub(crate) fn request_review(&mut self, agent: &str) {
        if !self.link.is_up() || self.shell.selected.as_deref() != Some(agent) {
            return;
        }
        let ask = self.branch_review.ask(agent.to_owned());
        match self.tx.send(Cmd::ReviewBranch(agent.to_owned(), ask)) {
            Ok(queue::Sent::Queued) => {}
            // A read of this session's changes is already waiting, and
            // answers for both: its ask is the one awaited, as the queue
            // kept it.
            Ok(queue::Sent::Merged(waiting)) => {
                if let Some(waiting) = waiting {
                    self.branch_review.merged(waiting);
                }
            }
            Err(queue::Rejected { command, reason }) => self.rejected(*command, reason),
        }
    }

    /// Read a session's log, for its delivery review.
    pub(crate) fn request_session_log(&mut self, agent: String) {
        let ask = self.session_log.ask(agent.clone());
        self.send(Cmd::SessionLog(agent, ask));
    }

    /// Ask for every agent's tokens over the last day, at most once a
    /// minute: the rows show them, and the agent list refreshes far more
    /// often than they change.
    fn request_agent_tokens(&mut self) {
        let now = std::time::Instant::now();
        if self
            .agent_tokens_asked
            .is_some_and(|at| now.duration_since(at) < std::time::Duration::from_secs(60))
        {
            return;
        }
        self.agent_tokens_asked = Some(now);
        self.send(Cmd::AgentTokens);
    }

    /// Ask where the person's newest messages in the open conversation
    /// stand, on the same beat as the rest of the screen. One whose every
    /// recipient answered or can no longer take it is not asked again, and
    /// what is no longer on view is let go.
    fn request_deliveries(&mut self) {
        const FOLLOWED: usize = 5;
        let mine: Vec<agentdocker_core::MessageId> = self
            .shell
            .conversation
            .as_ref()
            .and_then(|open| self.history.get(open))
            .map(|history| {
                history
                    .iter()
                    .rev()
                    .filter(|m| self.is_human(m.envelope.from.as_str()))
                    .take(FOLLOWED)
                    .map(|m| m.envelope.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.deliveries.retain(|id, _| mine.contains(id));
        for message in mine {
            let settled = self.deliveries.get(&message).is_some_and(|recipients| {
                !recipients.is_empty() && recipients.iter().all(|r| r.state.settled())
            });
            if !settled {
                self.send(Cmd::Delivery(message));
            }
        }
    }

    /// Read the selected project's usage as the screen is set: its
    /// window and grouping.
    pub(crate) fn request_usage(&mut self) {
        if self.link.is_up()
            && let Some(project) = self.selected_project_root()
        {
            let since = if self.shell.usage_since.is_empty() {
                usage::DEFAULT_SINCE
            } else {
                self.shell.usage_since
            };
            let by = self.shell.usage_by;
            // An identical read already out answers for this one.
            if self.usage_out == Some((since, by))
                && matches!(
                    self.usage.of(project.as_str()),
                    remote::Seen::Reading { .. }
                )
            {
                return;
            }
            let request = self.usage.ask(project.clone());
            self.usage_out = Some((since, by));
            self.send(Cmd::Usage {
                project,
                request,
                since,
                by,
            });
        }
    }

    pub(crate) fn request_tasks(&mut self) {
        if self.link.is_up()
            && let Some(project) = self.selected_project_root()
        {
            // A refresh supersedes every ask still on its way for this
            // board — earlier refreshes and a page alike: were a page to
            // land first, the refresh, sized to what was on view when it
            // was asked, would fold the board back; were an earlier
            // refresh to land last, it would overwrite the newer read.
            self.board_asks.retain(|_, (p, _, _)| *p != project);
            // Another project's board is not this one's to show while
            // this one is read.
            if self.tasks.value().is_some_and(|b| b.project != project) {
                self.tasks.forget();
            }
            let on_view = match self.tasks.value_mut() {
                Some(board) => {
                    board.pending_more = None;
                    board.cards.len()
                }
                None => 0,
            };
            let limit = on_view.clamp(agentdocker_core::protocol::TASKS_LIMIT, BOARD_KEEP);
            if !self.boards.contains_key(&project) {
                self.send(Cmd::Boards(project.clone()));
            }
            let ask = self.tasks.ask();
            let request = self.next_board_ask(&project, 0, Some(ask));
            self.send(Cmd::Tasks {
                project,
                request,
                offset: 0,
                limit,
            });
        }
    }

    /// The next page of the board on view, appended to it, up to what
    /// the window keeps. Not while any ask for this board is on its way:
    /// a page appended now would be to a board a refresh is about to
    /// replace, or would double one already asked for.
    pub(crate) fn request_more_tasks(&mut self) {
        if self.link.is_up()
            && let Some(project) = self.selected_project_root()
            && !self.board_asks.values().any(|(p, _, _)| *p == project)
            && self
                .tasks
                .value()
                .is_some_and(|b| b.project == project && b.more && b.cards.len() < BOARD_KEEP)
        {
            let offset = self.tasks.value().map_or(0, |b| b.cards.len());
            let limit = agentdocker_core::protocol::TASKS_LIMIT.min(BOARD_KEEP - offset);
            let request = self.next_board_ask(&project, offset, None);
            if let Some(board) = self.tasks.value_mut() {
                board.pending_more = Some(request);
            }
            self.send(Cmd::Tasks {
                project,
                request,
                offset,
                limit,
            });
        }
    }

    /// Number a board ask and remember what it was for. Asks are few
    /// and answered or refused in order; the map stays small, and is
    /// cleared with the board when another project is chosen.
    fn next_board_ask(&mut self, project: &str, offset: usize, ask: Option<remote::Ask>) -> u64 {
        self.task_requests += 1;
        let request = self.task_requests;
        self.board_asks
            .insert(request, (project.to_owned(), offset, ask));
        request
    }

    /// The id of the project the sidebar is scoped to, when one is.
    pub(crate) fn selected_project_id(&self) -> Option<String> {
        let root = self.shell.catalog.selected.as_deref()?;
        self.shell
            .catalog
            .projects
            .iter()
            .map(|e| &e.project)
            .chain(self.agents.iter().filter_map(|a| a.project.as_ref()))
            .find(|p| p.root == root)
            .map(|p| p.id().as_str().to_owned())
    }
    /// The project the sidebar is scoped to, as a selector, or none for
    /// everywhere.
    pub(crate) fn conversation_scope(&self) -> Option<String> {
        self.shell
            .catalog
            .selected()
            .map(|entry| entry.project.dir().display().to_string())
    }

    /// Whether an archived message is in a history or the thread on view.
    pub(crate) fn archived_on_view(&self, id: &MessageId) -> bool {
        self.history
            .values()
            .flatten()
            .any(|m| &m.envelope.id == id)
            || self.thread.as_ref().is_some_and(|(root, replies)| {
                &root.envelope.id == id || replies.iter().any(|m| &m.envelope.id == id)
            })
    }

    /// Whether the open conversation's pane is on the screen: the Messages
    /// screen, and in a compact layout the conversation rather than the list.
    pub(crate) fn conversation_pane_visible(&self) -> bool {
        self.shell.conversation.is_some()
            && match self.screen {
                Screen::Chat => !self.messages_compact() || self.shell.thread.is_none(),
                Screen::Questions => {
                    !self.messages_compact()
                        || (self.shell.inbox_open && self.shell.thread.is_none())
                }
                _ => false,
            }
    }

    pub(crate) fn is_human(&self, id: &str) -> bool {
        id == agentdocker_core::HUMAN
            || self
                .agents
                .iter()
                .any(|a| a.id.as_str() == id && a.spec.runtime == agentdocker_core::HUMAN_RUNTIME)
    }

    /// Where a message typed into a conversation goes: the destination the
    /// conversation stands for, or none for the daemon's own notices and
    /// for what the app leaves to the CLI (`#all`, channels), which is
    /// never written from here.
    pub(crate) fn conversation_destination(&self, conversation: &str) -> Option<String> {
        use agentdocker_core::{ConversationId, ConversationKind};
        let id = ConversationId::from(conversation);
        match id.kind()? {
            ConversationKind::Everyone => id
                .everyone_project()
                .map(|p| format!("project:{}", p.as_str())),
            ConversationKind::All | ConversationKind::Channel | ConversationKind::Collision => None,
            // Only a direct conversation the person is in can be written
            // to; one between two agents is theirs to read here.
            ConversationKind::Dm => {
                let (a, b) = id.dm_parties()?;
                if self.is_human(a) {
                    Some(b.to_owned())
                } else if self.is_human(b) {
                    Some(a.to_owned())
                } else {
                    None
                }
            }
            ConversationKind::Notices => None,
        }
    }

    /// Something was said or read: the sidebar and the open conversation
    /// are fetched again, if this daemon has conversations at all.
    /// Keep one conversation's archive within the window's bound: the
    /// newest rows stay, and once the earliest have gone they can be paged
    /// in again.
    /// How far back a notification's message is looked for: pages of the
    /// archive, past the newest one.
    const REVEAL_PAGES: usize = 5;

    /// A notification needs a fresh answer before cached history can say
    /// its message is missing. A new epoch rejects already queued responses,
    /// including one for the same conversation from before the click.
    fn start_archive_reveal(&mut self, conversation: String, message: MessageId) {
        self.shell.route.end_search();
        self.history_epoch += 1;
        if self.queue_reveal_page(Cmd::History(conversation.clone(), self.history_epoch)) {
            self.shell.route.start_seek(Seek {
                conversation,
                message,
                pages: 0,
                before: None,
                refresh_pending: true,
            });
        }
    }

    /// Unlike a periodic refresh, a refused notification lookup must finish
    /// with an error: there will be no page response to advance its cursor.
    fn queue_reveal_page(&mut self, command: Cmd) -> bool {
        if let Err(queue::Rejected { reason, .. }) = self.tx.send(command) {
            self.shell.route.end_search();
            self.say(reason);
            false
        } else {
            true
        }
    }

    /// A page of a conversation arrived: if a notification's message is
    /// wanted there, it is either on view now — the next tick scrolls to
    /// it — or further back, and the page before is asked for, up to a
    /// bound; past that the person is told what was searched, and the
    /// conversation stays open at its newest. One page is in flight at a
    /// time: a refresh of the newest page while an earlier one is on its
    /// way asks for nothing more, so the bound counts pages, not
    /// refreshes. The seek is the open conversation's: navigation away
    /// ends it.
    fn seek_archived(&mut self, conversation: &str) {
        let Some(seek) = self.shell.route.seek().cloned() else {
            return;
        };
        if seek.conversation != conversation {
            return;
        }
        if self.shell.conversation.as_deref() != Some(conversation) {
            self.shell.route.end_search();
            return;
        }
        if seek.refresh_pending {
            return;
        }
        // No page yet: the one asked for is still on its way.
        let Some(messages) = self.history.get(conversation) else {
            return;
        };
        if messages.iter().any(|m| m.envelope.id == seek.message) {
            self.shell.route.found();
            self.shell.pending_answer_reveal = None;
            return;
        }
        let first = messages.first().map(|m| m.seq);
        let loaded = messages.len();
        // The archive's start is here and the message is not: it was
        // pruned, and no page can bring it. An empty page before the one
        // asked for says the same, so this comes before the cursor is
        // looked at. Nor can a page come while disconnected.
        let ended = if self.history_complete.contains(conversation) || first.is_none() {
            Some(format!(
                "This notification's message is no longer in this conversation's archive ({loaded} messages here)."
            ))
        } else if !self.link.is_up() {
            Some(format!(
                "This notification's message is not in the {loaded} messages loaded, and the daemon is not connected."
            ))
        } else {
            None
        };
        if let Some(text) = ended {
            self.shell.route.end_search();
            self.say(text);
            return;
        }
        // The page before the one asked for has not arrived: this is a
        // refresh of what is already here, not an answer.
        if let (Some(asked), Some(first)) = (seek.before, first)
            && first >= asked
        {
            return;
        }
        // What the window keeps is bounded, and a conversation at that
        // bound drops the page it is given before it is read — so Show
        // earlier messages cannot help there either, and is not offered.
        if loaded + HISTORY_PAGE > HISTORY_KEEP {
            self.shell.route.end_search();
            self.say(format!(
                "This notification's message is not among the {loaded} messages this window keeps of a conversation."
            ));
            return;
        }
        if seek.pages >= Self::REVEAL_PAGES {
            self.shell.route.end_search();
            self.say(format!(
                "This notification's message is not in the {loaded} messages loaded; Show earlier messages reads further back."
            ));
            return;
        }
        let first = first.expect("checked");
        if self.queue_reveal_page(Cmd::HistoryBefore(
            conversation.to_owned(),
            first,
            self.history_epoch,
        )) {
            self.shell.route.start_seek(Seek {
                pages: seek.pages + 1,
                before: Some(first),
                ..seek
            });
        }
    }

    fn keep_history(
        &mut self,
        conversation: String,
        mut messages: Vec<agentdocker_core::ArchivedMessage>,
    ) {
        if messages.len() > HISTORY_KEEP {
            let drop = messages.len() - HISTORY_KEEP;
            messages.drain(..drop);
            self.history_complete.remove(&conversation);
        }
        self.history.insert(conversation, messages);
        while self.history.len() > HISTORY_CONVERSATIONS
            && let Some(oldest) = self
                .history
                .keys()
                .find(|k| Some(k.as_str()) != self.shell.conversation.as_deref())
                .cloned()
        {
            self.history.remove(&oldest);
            self.history_complete.remove(&oldest);
        }
    }

    /// What reaches the person in a conversation the app leaves to the
    /// CLI — `#all`, a channel, a contested room — is read through its
    /// newest message as each list arrives: nobody can read it here, so it
    /// must not pile up in the person's queue (a read acknowledges what it
    /// covers) or stand as unread nobody can clear. Each head is asked for
    /// once; a refused ask is asked again on the next list.
    fn read_hidden_conversations(&mut self) {
        let listed: BTreeSet<&str> = self
            .conversations
            .iter()
            .map(|s| s.conversation.as_str())
            .collect();
        self.hidden_reads
            .retain(|conversation, _| listed.contains(conversation.as_str()));
        let heads: Vec<(String, u64)> = self
            .conversations
            .iter()
            .filter(|s| messages::hidden_kind(s.kind) && s.unread > 0)
            .filter_map(|s| {
                let seq = s.last_seq?;
                let conversation = s.conversation.as_str();
                (self.hidden_reads.get(conversation) < Some(&seq))
                    .then(|| (conversation.to_owned(), seq))
            })
            .collect();
        if heads.is_empty() || !self.link.is_up() {
            return;
        }
        for (conversation, seq) in heads {
            self.hidden_reads.insert(conversation.clone(), seq);
            self.send(Cmd::MarkRead(conversation, seq));
        }
    }

    fn on_conversation_activity(&mut self) {
        if !self.link.conversations().ask() {
            return;
        }
        self.send(Cmd::Conversations(self.conversation_scope()));
        if let Some(open) = self.shell.conversation.clone() {
            self.send(Cmd::History(open, self.history_epoch));
        }
        if let Some(root) = self.shell.thread.clone() {
            self.send(Cmd::Thread(root, self.history_epoch));
        }
    }

    fn request_journal(&mut self, id: String) {
        let selector = self.project_selector(&id);
        self.send(Cmd::Journal(id, selector));
    }

    fn remember_console_command(&mut self, line: &str) {
        self.console_recall = None;
        // Never save a truncated command for later execution.
        if line.len() > CONSOLE_HISTORY_BYTES
            || self.console_history.last().is_some_and(|last| last == line)
        {
            return;
        }
        self.console_history.push(line.to_owned());
        let mut bytes: usize = self.console_history.iter().map(String::len).sum();
        while self.console_history.len() > CONSOLE_HISTORY_COMMANDS || bytes > CONSOLE_HISTORY_BYTES
        {
            bytes -= self.console_history.remove(0).len();
        }
    }

    /// Retain a UTF-8 tail without growing the window's buffer with each reply.
    fn append_console(&mut self, text: &str) {
        fn boundary(text: &str, mut at: usize) -> usize {
            while !text.is_char_boundary(at) {
                at += 1;
            }
            at
        }
        if text.len() >= CONSOLE_BYTES {
            let at = boundary(text, text.len() - CONSOLE_BYTES);
            self.console_output = text[at..].to_owned();
            self.console_truncated = true;
            return;
        }
        let excess = (self.console_output.len() + text.len()).saturating_sub(CONSOLE_BYTES);
        if excess > 0 {
            let at = boundary(&self.console_output, excess);
            self.console_output.drain(..at);
            self.console_truncated = true;
        }
        self.console_output.push_str(text);
        // String::drain retains capacity. Also release any previously oversized
        // allocation, rather than merely hiding its bytes from the UI.
        if self.console_output.capacity() > CONSOLE_BYTES * 2 {
            self.console_output.shrink_to(CONSOLE_BYTES);
        }
    }

    /// Step back and forward through what has been typed, as a shell does.
    fn recall(&mut self, back: bool) {
        if self.console_history.is_empty() {
            return;
        }
        let last = self.console_history.len() - 1;
        self.console_recall = match (self.console_recall, back) {
            (None, true) => Some(last),
            (Some(0), true) => Some(0),
            (Some(at), true) => Some(at - 1),
            (Some(at), false) if at >= last => None,
            (Some(at), false) => Some(at + 1),
            (None, false) => None,
        };
        self.console_input = match self.console_recall {
            Some(at) => self.console_history[at].clone(),
            None => String::new(),
        };
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.worker_stop
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// A composer's draft key: the conversation, or `<conversation>#<root>`
/// for the composer of a thread, so a thread never takes the words typed
/// for the conversation itself.
pub(crate) fn draft_key(conversation: &str, root: Option<&MessageId>) -> String {
    match root {
        Some(root) => format!("{conversation}#{root}"),
        None => conversation.to_owned(),
    }
}

pub(crate) fn split_draft_key(key: &str) -> (&str, Option<MessageId>) {
    match key.split_once('#') {
        Some((conversation, root)) => (conversation, Some(MessageId::from(root.to_owned()))),
        None => (key, None),
    }
}

/// Where the person running this window is working, if that can be
/// said at all.
///
/// `me` follows the person to wherever they are, which is right when
/// the window is started from a shell inside a checkout and wrong when
/// it is started any other way. An app opened from the Dock or the app
/// switcher inherits `/` as its working directory, and reporting that
/// moves the human's record out of whatever project they were in and
/// into the filesystem root — where `commit`, `journal` and everything
/// else that needs a checkout then has nothing to work with.
///
/// So: a directory is only reported when it could plausibly be work.
/// `None` leaves the record alone, which is the right answer when we
/// have nothing to say rather than a reason to say `/`.
fn launched_in() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    // The filesystem root: a Dock launch, not a choice.
    cwd.parent()?;
    if std::env::var_os("HOME").is_some_and(|home| cwd == std::path::Path::new(&home)) {
        return None; // the home directory: a launcher's default, not a choice
    }
    Some(cwd)
}

/// "45s", "3m", "2h".
/// A health check's status in the colour the runtimes table gives the
/// same thing, so the two panels above and below the separator do not
/// say it two different ways.
/// The inbox split into rooms and everything else.
///
/// Route by the envelope's destination, including ordinary string payloads.
/// A payload field cannot move a message to a different room. Prefer the
/// inbox's authoritative envelope when it overlaps a local send receipt.
type Grouped<'a> = (
    BTreeMap<String, Vec<&'a agentdocker_core::Envelope>>,
    Vec<&'a agentdocker_core::Envelope>,
);

fn by_room<'a>(inbox: impl IntoIterator<Item = &'a agentdocker_core::Envelope>) -> Grouped<'a> {
    let mut said: BTreeMap<String, Vec<&agentdocker_core::Envelope>> = BTreeMap::new();
    let mut direct = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for message in inbox {
        if !seen.insert(&message.id) {
            continue;
        }
        match &message.to {
            agentdocker_core::Destination::Channel(room) => {
                said.entry(room.to_string()).or_default().push(message)
            }
            _ => direct.push(message),
        }
    }
    for messages in said.values_mut() {
        messages.sort_by_key(|message| (message.sent_at, &message.id));
    }
    (said, direct)
}

/// What the window asks for when it reads the conversation.
///
/// Named so the one thing that matters about it can be asserted: a
/// window that polls every couple of seconds must never drain the inbox
/// it is showing, or it deletes the conversation out from under whoever
/// is reading it.
fn inbox_request() -> Request {
    Request::Inbox {
        agent: agentdocker_core::HUMAN.to_owned(),
        drain: false,
    }
}

fn span(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

// ----- threads ---------------------------------------------------------------

/// Shell commands keep their order without delaying daemon requests. Each
/// window owns three fixed workers, each with at most four queued jobs.
const SHELL_QUEUE_CAPACITY: usize = 4;

fn lane<T: Send + 'static>(
    tx: SyncSender<Msg>,
    ctx: Wake,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    mut work: impl FnMut(T) -> Msg + Send + 'static,
) -> (SyncSender<T>, std::thread::JoinHandle<()>) {
    let (lane, jobs) = sync_channel::<T>(SHELL_QUEUE_CAPACITY);
    let worker = std::thread::spawn(move || {
        while let Ok(job) = jobs.recv() {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            if tx.send(work(job)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    (lane, worker)
}

fn submit<T>(lane: &SyncSender<T>, job: T, rejected: impl FnOnce(String) -> Msg) -> Option<Msg> {
    use std::sync::mpsc::TrySendError;
    match lane.try_send(job) {
        Ok(()) => None,
        Err(TrySendError::Full(_)) => Some(rejected(
            "Command not queued: this worker's queue is full; try again after it catches up."
                .into(),
        )),
        Err(TrySendError::Disconnected(_)) => Some(rejected(
            "Command not queued: this worker stopped; reopen agentdocker.".into(),
        )),
    }
}

fn spawn_worker(
    client: Arc<Client>,
    rx: CommandReceiver,
    tx: SyncSender<Msg>,
    ctx: Wake,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    link: link::Watch,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (consoles, console_worker) = lane(
            tx.clone(),
            ctx.clone(),
            cancelled.clone(),
            |(line, cwd): (String, Option<std::path::PathBuf>)| {
                Msg::Console(console(&line, cwd.as_deref()))
            },
        );
        let (setups, setup_worker) = lane(
            tx.clone(),
            ctx.clone(),
            cancelled.clone(),
            |args: Vec<String>| Msg::Setup(setup(&args)),
        );
        let (desktops, desktop_worker) = lane(
            tx.clone(),
            ctx.clone(),
            cancelled.clone(),
            |args: Vec<String>| Msg::Desktop(desktop(&args)),
        );
        let (connectors, connector_worker) = lane(
            tx.clone(),
            ctx.clone(),
            cancelled.clone(),
            |tunnel: ConnectorTunnel| Msg::ConnectorEnabled(enable_connector(tunnel)),
        );
        let (updates, update_worker) =
            lane(tx.clone(), ctx.clone(), cancelled.clone(), |(): ()| {
                Msg::UpdateChecked(check_update())
            });
        let (restarts, restart_worker) =
            lane(tx.clone(), ctx.clone(), cancelled.clone(), |(): ()| {
                Msg::DaemonRestarted(restart_daemon())
            });
        while let Ok(cmd) = rx.recv() {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            // Admission never waits behind a subprocess. A rejected job
            // returns the usual completion shape to clear the UI's busy state.
            let rejected = match cmd {
                Cmd::Console(line, cwd) => submit(&consoles, (line, cwd), Msg::Console),
                Cmd::ConnectorEnable(tunnel) => submit(&connectors, tunnel, |error| {
                    Msg::ConnectorEnabled(Err(error))
                }),
                Cmd::Setup(args) => submit(&setups, args, |error| Msg::Setup(Err(error))),
                Cmd::Desktop(args) => submit(&desktops, args, |error| Msg::Desktop(Err(error))),
                Cmd::UpdateCheck => submit(&updates, (), |error| Msg::UpdateChecked(Err(error))),
                Cmd::RestartDaemon => {
                    submit(&restarts, (), |error| Msg::DaemonRestarted(Err(error)))
                }
                daemon => {
                    let answer = match &daemon {
                        Cmd::Answer(id, _) | Cmd::AnswerChoices(id, ..) => Some(id.clone()),
                        _ => None,
                    };
                    let launch = matches!(&daemon, Cmd::Launch(_) | Cmd::Resume(..));
                    let dismissal = match &daemon {
                        Cmd::DismissMessages(id) => Some(id.clone()),
                        _ => None,
                    };
                    let session = match &daemon {
                        Cmd::SessionSend(id, _) | Cmd::ProjectSend(id, _, _) => Some(id.clone()),
                        _ => None,
                    };
                    let conversation_draft = match &daemon {
                        Cmd::ConversationSend { draft, .. } => Some(draft.clone()),
                        _ => None,
                    };
                    let pause = match &daemon {
                        Cmd::Pause { request, .. } | Cmd::ResumeProject(request) => {
                            Some(request.clone())
                        }
                        _ => None,
                    };
                    // The connection this call is asked on, read before
                    // it starts: what it brings back says so, and the
                    // link takes it only while that is still its
                    // connection. Read after the call, it would name
                    // whatever connection the answer arrived on.
                    let asked = link.now();
                    let outcome = run(&client, daemon, asked);
                    let disconnected = outcome
                        .as_ref()
                        .err()
                        .is_some_and(|error| error.downcast_ref::<RemoteError>().is_none());
                    let msg = match outcome {
                        Ok(Some(msg)) => msg,
                        Ok(None) => continue,
                        Err(err) => {
                            if let Some(request) = pause
                                && tx.send(Msg::Paused(request, Err(format!(
                                    "The result was not confirmed. Check the project status before retrying: {err:#}"
                                )))).is_err()
                            {
                                break;
                            }
                            if let Some(id) = session
                                && tx
                                    .send(Msg::SessionSent(
                                        id,
                                        Err(format!("Queue acceptance was not confirmed: {err:#}")),
                                    ))
                                    .is_err()
                            {
                                break;
                            }
                            if let Some(draft) = conversation_draft
                                && tx
                                    .send(Msg::ConversationSent(draft, Err(format!("{err:#}"))))
                                    .is_err()
                            {
                                break;
                            }
                            if let Some(id) = dismissal
                                && tx
                                    .send(Msg::MessagesDismissed(id, Err(format!("{err:#}"))))
                                    .is_err()
                            {
                                break;
                            }
                            if launch && tx.send(Msg::Launched(Err(format!("{err:#}")))).is_err() {
                                break;
                            }
                            if let Some(id) = answer {
                                // Preserve the draft even when no daemon reply arrived.
                                if tx.send(Msg::Answered(id, Err(format!("{err:#}")))).is_err() {
                                    break;
                                }
                            }
                            failure_message(err, asked)
                        }
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                    if !disconnected && tx.send(Msg::Connected(link::Report::Call(asked))).is_err()
                    {
                        break;
                    }
                    ctx.request_repaint();
                    continue;
                }
            };
            if let Some(message) = rejected {
                if tx.send(message).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        }
        // Closing a window must not run its remaining queued installations.
        // In-flight subprocesses keep their existing deadlines; joining happens
        // on this background worker, never on the UI thread.
        cancelled.store(true, std::sync::atomic::Ordering::Release);
        // Every lane's sender, dropped before its worker is joined: a lane
        // missing here keeps its worker waiting and the join below never
        // returns. Add a lane to both lists.
        drop((consoles, setups, desktops, updates, restarts, connectors));
        for worker in [
            console_worker,
            setup_worker,
            desktop_worker,
            update_worker,
            restart_worker,
            connector_worker,
        ] {
            let _ = worker.join();
        }
    })
}

fn failure_message(error: anyhow::Error, asked: link::Connection) -> Msg {
    if error.downcast_ref::<RemoteError>().is_none() {
        Msg::Disconnected(link::Report::Call(asked), format!("{error:#}"))
    } else {
        Msg::Status(format!("{error:#}"))
    }
}

/// One command against the daemon; `Ok(None)` when there is nothing to
/// show for it.
/// A search of a project's memory as the app makes it: as the person, who
/// reads every memory, a role's included.
fn memory_search(project: &str, query: &str) -> Request {
    Request::MemorySearch {
        from: Some(agentdocker_core::HUMAN.into()),
        project: Some(project.to_owned()),
        query: query.to_owned(),
        limit: Some(MEMORY_PAGE),
        as_of: None,
        include_superseded: false,
        min_score: None,
    }
}

fn run(client: &Client, cmd: Cmd, asked: link::Connection) -> anyhow::Result<Option<Msg>> {
    Ok(match cmd {
        Cmd::Agents => match client.call(&Request::List {
            all: true,
            project: None,
            labels: BTreeMap::new(),
        })? {
            Response::Agents { agents, aliases } => Some(Msg::Agents(
                agents,
                aliases
                    .into_iter()
                    .map(|(old, current)| (old.to_string(), current.to_string()))
                    .collect(),
            )),
            _ => None,
        },
        Cmd::Leases => match client.call(&Request::Leases {
            agent: None,
            resource: None,
        })? {
            Response::Leases { leases } => Some(Msg::Leases(leases)),
            _ => None,
        },
        Cmd::Runtimes => match client.call(&Request::Runtimes)? {
            Response::Runtimes { runtimes } => Some(Msg::Runtimes(runtimes)),
            _ => None,
        },
        // A file under the state home, not a daemon question: the
        // connector is its own process and the daemon does not know it.
        Cmd::Connector => Some(Msg::Connector(agentdocker_host::connector::serving(
            &agentdocker_host::dirs::home(),
        ))),
        Cmd::Discovered => match client.call(&Request::Discover)? {
            Response::Processes { processes } => Some(Msg::Discovered(processes)),
            _ => None,
        },
        Cmd::Journal(project, selector) => match client.call(&Request::Journal {
            project: selector,
            since_seq: None,
            until_seq: None,
            agent: None,
            branch: None,
            kind: None,
            path: None,
            grep: None,
            limit: JOURNAL_WINDOW,
            digest: None,
        })? {
            Response::Journal {
                entries, head_seq, ..
            } => Some(Msg::Journal(project, head_seq, entries)),
            _ => None,
        },
        // A rename that took says nothing: the name on the row changes.
        Cmd::Rename(agent, name) => match client.call(&Request::Rename { agent, name })? {
            Response::Agent { .. } => None,
            Response::Error { message, .. } => Some(Msg::Status(format!(
                "Could not rename: {}",
                crate::client::explain(&message)
            ))),
            other => Some(Msg::Status(unexpected_reply(&other))),
        },
        Cmd::Ping => match client.call(&Request::Ping)? {
            Response::Pong {
                version,
                executable,
                ..
            } => Some(Msg::Daemon(
                asked,
                DaemonInfo {
                    version,
                    executable,
                },
            )),
            _ => None,
        },
        Cmd::Me => match client.call(&Request::Me {
            workdir: launched_in(),
        })? {
            Response::Agent { .. } => None,
            _ => None,
        },
        Cmd::SessionLog(agent, ask) => {
            let result = read_session_log(client, &agent).map_err(|error| format!("{error:#}"));
            Some(Msg::SessionLog(agent, ask, result))
        }
        Cmd::Tasks {
            project,
            request,
            offset,
            limit,
        } => {
            let result = match client.call(&Request::Tasks {
                project: Some(project.clone()),
                column: None,
                archived: false,
                offset,
                limit,
                board: None,
                lane: None,
                assignee: None,
                agent: None,
                open: false,
                query: None,
                tag: None,
            }) {
                Ok(Response::Tasks { tasks, more, times }) => Ok((tasks, more, times)),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Tasks(project, request, result))
        }
        Cmd::ReviewBranch(agent, ask) => {
            let result = match client.call(&Request::ReviewBranch {
                agent: agent.clone(),
            }) {
                Ok(Response::BranchReview { review }) => Ok(review),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::BranchReview(agent, ask, result))
        }
        Cmd::WorktreeRemove(agent) => {
            let result = match client.call(&Request::WorktreeRemove {
                agent: agent.clone(),
            }) {
                Ok(Response::WorktreeRemoved {
                    branch_removed,
                    note,
                    ..
                }) => Ok((branch_removed, note)),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::WorktreeRemoved(agent, result))
        }
        Cmd::MergeBranch { agent, head } => {
            let result = match client.call(&Request::MergeBranch {
                from: agentdocker_core::HUMAN.into(),
                agent: agent.clone(),
                head,
            }) {
                Ok(Response::BranchMerged { target, commit }) => Ok((target, commit)),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::BranchMerged(agent, result))
        }
        Cmd::AgentTokens => {
            let result = match client.call(&Request::Usage {
                project: None,
                agent: None,
                since: Some("24h".to_owned()),
                until: None,
                by: agentdocker_core::usage::report::Group::Agent,
            }) {
                Ok(Response::Usage { report }) => Ok(report),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::AgentTokens(result))
        }
        Cmd::Delivery(message) => {
            let result = match client.call(&Request::Delivery {
                message: message.clone(),
            }) {
                Ok(Response::Delivery { recipients, .. }) => Ok(recipients),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Delivery(message, result))
        }
        Cmd::Usage {
            project,
            request,
            since,
            by,
        } => {
            let result = match client.call(&Request::Usage {
                project: Some(project.clone()),
                agent: None,
                since: Some(since.to_owned()),
                until: None,
                by,
            }) {
                Ok(Response::Usage { report }) => Ok(report),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Usage(project, request, result))
        }
        Cmd::TaskCreate {
            project,
            request,
            title,
            acceptance,
            column,
            lane,
            board,
        } => {
            let result = match client.call(&Request::TaskCreate {
                from: agentdocker_core::HUMAN.into(),
                project: Some(project.clone()),
                title,
                acceptance,
                column: Some(column),
                links: Vec::new(),
                board,
                lane,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            }) {
                Ok(Response::Task { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskCreated(project, request, result))
        }
        Cmd::TaskMove {
            task,
            to,
            before,
            comment,
        } => {
            let result = match client.call(&Request::TaskMove {
                agent: agentdocker_core::HUMAN.into(),
                task: task.to_string(),
                column: None,
                to: Some(to),
                after: None,
                before: before.map(|b| b.to_string()),
                comment,
            }) {
                Ok(Response::Task { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskChanged(result))
        }
        Cmd::TaskEdit {
            task,
            change,
            draft,
        } => {
            let sent = change.clone();
            let result = match client.call(&Request::TaskUpdate {
                agent: agentdocker_core::HUMAN.into(),
                task: task.to_string(),
                title: change.title,
                acceptance: change.acceptance,
                assignee: change.assignee,
                links: None,
                description: change.description,
                priority: change.priority,
                size: change.size,
                due: change.due,
                external_blocker: change.external_blocker,
                parent: None,
                blocked_by: None,
                tags: change.tags,
                plan: None,
                expected_updated_at: None,
            }) {
                Ok(Response::Task { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::CardEdited(task, sent, draft, result))
        }
        Cmd::TaskArchive(task) => {
            let result = match client.call(&Request::TaskArchive {
                agent: agentdocker_core::HUMAN.into(),
                task: task.to_string(),
            }) {
                Ok(Response::Ok) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskChanged(result))
        }
        Cmd::TaskComment { task, body } => {
            let result = match client.call(&Request::TaskComment {
                from: agentdocker_core::HUMAN.into(),
                task: task.to_string(),
                body,
                reply_to: None,
            }) {
                Ok(Response::Comment { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskChanged(result))
        }
        Cmd::TaskDetail(task, ask) => {
            let result = match client.call(&Request::TaskGet {
                task: task.to_string(),
            }) {
                Ok(Response::TaskDetail {
                    task: card,
                    board,
                    comments,
                    history,
                    blockers,
                    children,
                    plan,
                    files,
                    times,
                    ..
                }) => Ok(Box::new(CardDetail {
                    task: card,
                    board,
                    comments,
                    history,
                    blockers,
                    children,
                    plan,
                    files,
                    times,
                })),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskDetail(task, ask, result))
        }
        Cmd::Workspace(project) => {
            let read = || -> Result<Workspace, String> {
                let call = |request: Request| match client.call(&request) {
                    Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                    Ok(response) => Ok(response),
                    Err(error) => Err(format!("{error:#}")),
                };
                let mut workspace = Workspace::default();
                if let Response::Tags { tags } = call(Request::Tags {
                    project: Some(project.clone()),
                })? {
                    workspace.tags = tags;
                }
                if let Response::Rules { rules } = call(Request::Rules {
                    project: Some(project.clone()),
                    board: None,
                })? {
                    workspace.rules = rules;
                }
                if let Response::Plans { plans } = call(Request::Plans {
                    project: Some(project.clone()),
                    archived: true,
                })? {
                    workspace.plans = plans;
                }
                if let Response::Files { files } = call(Request::Files {
                    project: Some(project.clone()),
                    task: None,
                })? {
                    workspace.files = files;
                }
                // The memory is read on its own: a daemon from before memory,
                // or a failure, leaves the rest of the workspace to show.
                // Read as the person, who reads every memory.
                workspace.memory = match client.call(&memory_search(&project, "")) {
                    Ok(Response::Memories { memories, .. }) => {
                        workspace.memories = memories;
                        MemoryRead::Loaded
                    }
                    Ok(Response::Error { code, message, .. }) if unsupported(code, &message) => {
                        MemoryRead::Unsupported
                    }
                    Ok(Response::Error { message, .. }) => {
                        MemoryRead::Failed(crate::client::explain(&message))
                    }
                    Ok(other) => MemoryRead::Failed(unexpected_reply(&other)),
                    Err(error)
                        if error
                            .downcast_ref::<crate::client::RemoteError>()
                            .is_some_and(|remote| unsupported(remote.code, &remote.message)) =>
                    {
                        MemoryRead::Unsupported
                    }
                    Err(error) => MemoryRead::Failed(format!("{error:#}")),
                };
                Ok(workspace)
            };
            let result = read().map(Box::new);
            Some(Msg::Workspace(project, result))
        }
        Cmd::Palette(project) => {
            let read = match client.call(&Request::RoleCatalog {
                project: Some(project.clone()),
            }) {
                Ok(Response::RoleCatalog { roles }) => PaletteRead::Roles(roles),
                // An older daemon cannot read the request at all; the client
                // hands its error reply back as a RemoteError.
                Err(error)
                    if error
                        .downcast_ref::<crate::client::RemoteError>()
                        .is_some_and(|remote| {
                            remote.code == agentdocker_core::protocol::ErrorCode::Invalid
                                && remote.message.starts_with("malformed request")
                        }) =>
                {
                    PaletteRead::Unsupported
                }
                _ => PaletteRead::Failed,
            };
            Some(Msg::Palette(project, read))
        }
        Cmd::BoardAct { project, request } => {
            let result = match client.call(&request) {
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(_) => Ok(()),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::BoardActed(project, result))
        }
        Cmd::Todo(ask) => {
            let result = match client.call(&Request::Tasks {
                project: None,
                column: None,
                archived: false,
                offset: 0,
                limit: agentdocker_core::protocol::TASKS_LIMIT_MAX,
                board: None,
                lane: None,
                assignee: None,
                agent: None,
                open: true,
                query: None,
                tag: None,
            }) {
                Ok(Response::Tasks { tasks, .. }) => Ok(tasks),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Todo(ask, result))
        }
        Cmd::MemorySearch { project, query } => {
            let result = match client.call(&memory_search(&project, &query)) {
                Ok(Response::Memories { memories, .. }) => Ok(memories),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::MemorySearched(project, query, result))
        }
        Cmd::MemoryAdd { project, text } => {
            let result = match client.call(&Request::MemoryAdd {
                from: agentdocker_core::HUMAN.into(),
                project: Some(project.clone()),
                text: text.clone(),
                links: Vec::new(),
                supersedes: None,
                standing: false,
                forget_after: None,
                roles: Vec::new(),
                valid_from: None,
            }) {
                Ok(Response::Memory { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::MemoryAdded(project, text, result))
        }
        Cmd::PlanSave { save, request } => {
            // An edit of an existing plan's text goes only to a daemon
            // that holds it to its revision: an older one would take it
            // and write it over whatever is there. Asked first.
            let replaces_text = matches!(
                &*request,
                Request::PlanSave {
                    plan: Some(_),
                    body: Some(_),
                    ..
                }
            );
            let held = !replaces_text
                || matches!(
                    client.call(&Request::Ping),
                    Ok(Response::Pong { features, .. }) if features
                        .iter()
                        .any(|f| f == agentdocker_core::protocol::FEATURE_PLAN_REVISION)
                );
            let result = if !held {
                Err(agentdocker_core::protocol::PLAN_REVISION_UNKNOWN.to_owned())
            } else {
                match client.call(&request) {
                    Ok(Response::Plan { plan, tasks }) => Ok(Box::new((plan, tasks))),
                    Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                    Ok(other) => Err(unexpected_reply(&other)),
                    Err(error) => Err(format!("{error:#}")),
                }
            };
            Some(Msg::PlanSaved(save, result))
        }
        Cmd::PlanGet(plan) => {
            let result = match client.call(&Request::PlanGet { plan }) {
                Ok(Response::Plan { plan, tasks }) => Ok(Box::new((plan, tasks))),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Plan(result))
        }
        Cmd::FileOpen(file) => {
            let result = (|| -> Result<(), String> {
                use base64::Engine;
                let (file, bytes) = match client.call(&Request::FileGet { file }) {
                    Ok(Response::FileContent { file, text, base64 }) => {
                        let bytes = match (text, base64) {
                            (Some(text), _) => text.into_bytes(),
                            (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
                                .decode(encoded)
                                .map_err(|_| "the file's bytes do not decode".to_owned())?,
                            (None, None) => Vec::new(),
                        };
                        (file, bytes)
                    }
                    Ok(Response::Error { message, .. }) => {
                        return Err(crate::client::explain(&message));
                    }
                    Ok(other) => return Err(unexpected_reply(&other)),
                    Err(error) => return Err(format!("{error:#}")),
                };
                // A private folder per file, named for the file: what the
                // system app opens is a copy, never the project's.
                let parent = agentdocker_host::dirs::app_temp_files_dir();
                let dir = parent.join(&file.id);
                #[cfg(unix)]
                {
                    agentdocker_host::dirs::ensure_private_dir(&parent)
                        .map_err(|e| e.to_string())?;
                    agentdocker_host::dirs::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
                }
                #[cfg(not(unix))]
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join(&file.name);
                std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
                open_with_system(&path)
            })();
            Some(Msg::BoardActed(String::new(), result))
        }
        Cmd::FileUpload {
            project,
            path,
            task,
        } => {
            let result = (|| -> Result<(), String> {
                use base64::Engine;
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                if bytes.len() > agentdocker_core::plan::FILE_BYTES {
                    return Err("A project file is at most 4 MiB.".to_owned());
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or("The path names no file")?;
                let (text, base64) = match String::from_utf8(bytes) {
                    Ok(text) => (Some(text), None),
                    Err(error) => (
                        None,
                        Some(base64::engine::general_purpose::STANDARD.encode(error.into_bytes())),
                    ),
                };
                match client.call(&Request::FilePut {
                    from: agentdocker_core::HUMAN.into(),
                    project: Some(project.clone()),
                    name,
                    media_type: None,
                    text,
                    base64,
                    task: task.map(|t| t.to_string()),
                }) {
                    Ok(Response::File { .. }) => Ok(()),
                    Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                    Ok(other) => Err(unexpected_reply(&other)),
                    Err(error) => Err(format!("{error:#}")),
                }
            })();
            Some(Msg::BoardActed(project, result))
        }
        Cmd::Boards(project) => {
            let result = match client.call(&Request::Boards {
                project: Some(project.clone()),
            }) {
                Ok(Response::Boards { boards }) => Ok(boards),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::Boards(project, result))
        }
        Cmd::BoardSave { project, board } => {
            let result = match client.call(&Request::BoardUpdate {
                from: agentdocker_core::HUMAN.into(),
                project: Some(project.clone()),
                board: board.slug.clone(),
                name: Some(board.name.clone()),
                lanes: Some(board.lanes.clone()),
                pull_source: Some(board.pull_source.clone()),
                pull_target: Some(board.pull_target.clone()),
            }) {
                Ok(Response::Board { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            match result {
                Ok(()) => Some(Msg::Boards(
                    project.clone(),
                    match client.call(&Request::Boards {
                        project: Some(project),
                    })? {
                        Response::Boards { boards } => Ok(boards),
                        other => Err(unexpected_reply(&other)),
                    },
                )),
                Err(error) => Some(Msg::TaskChanged(Err(error))),
            }
        }
        Cmd::BoardCreate {
            project,
            name,
            template,
        } => {
            let result = match client.call(&Request::BoardCreate {
                from: agentdocker_core::HUMAN.into(),
                project: Some(project.clone()),
                name,
                template,
            }) {
                Ok(Response::Board { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            match result {
                Ok(()) => Some(Msg::Boards(
                    project.clone(),
                    match client.call(&Request::Boards {
                        project: Some(project),
                    })? {
                        Response::Boards { boards } => Ok(boards),
                        other => Err(unexpected_reply(&other)),
                    },
                )),
                Err(error) => Some(Msg::TaskChanged(Err(error))),
            }
        }
        Cmd::TaskArchiveLane {
            project,
            board,
            lane,
        } => {
            let result = match client.call(&Request::TaskArchiveLane {
                from: agentdocker_core::HUMAN.into(),
                project: Some(project),
                board: Some(board),
                lane,
            }) {
                Ok(Response::Archived { .. }) => Ok(()),
                Ok(Response::Error { message, .. }) => Err(crate::client::explain(&message)),
                Ok(other) => Err(unexpected_reply(&other)),
                Err(error) => Err(format!("{error:#}")),
            };
            Some(Msg::TaskChanged(result))
        }
        Cmd::Pauses => match client.call(&Request::Pauses)? {
            Response::Pauses { pauses } => Some(Msg::Pauses(pauses)),
            _ => None,
        },
        Cmd::Pause { request, reason } => {
            let result = match client.call(&Request::Pause {
                from: agentdocker_core::HUMAN.into(),
                project: Some(request.project.clone()),
                reason,
            }) {
                Ok(Response::Pause { readiness, .. }) => Ok(readiness),
                Ok(other) => anyhow::bail!("{}", unexpected_reply(&other)),
                Err(error) if error.downcast_ref::<RemoteError>().is_some() => {
                    Err(format!("{error:#}"))
                }
                Err(error) => return Err(error),
            };
            Some(Msg::Paused(request, result))
        }
        Cmd::ResumeProject(request) => {
            let result = match client.call(&Request::ResumeProject {
                from: agentdocker_core::HUMAN.into(),
                project: Some(request.project.clone()),
            }) {
                Ok(Response::Ok) => Ok(None),
                Ok(other) => anyhow::bail!("{}", unexpected_reply(&other)),
                Err(error) if error.downcast_ref::<RemoteError>().is_some() => {
                    Err(format!("{error:#}"))
                }
                Err(error) => return Err(error),
            };
            Some(Msg::Paused(request, result))
        }
        Cmd::Activity => match client.call(&Request::Activity {
            agent: None,
            project: None,
            all: true,
        })? {
            Response::Activity { activity } => Some(Msg::Activity(activity)),
            _ => None,
        },
        // Never drained: this is a window looking, not a consumer
        // taking. Draining here would delete the conversation out from
        // under whoever is reading it.
        Cmd::Inbox => match client.call(&inbox_request())? {
            Response::Messages { messages } => Some(Msg::Inbox(messages)),
            _ => None,
        },
        Cmd::Questions => match client.call(&Request::Questions {
            agent: Some(agentdocker_core::HUMAN.to_owned()),
        })? {
            Response::Questions { questions } => Some(Msg::Questions(questions)),
            _ => None,
        },
        Cmd::Restarts(generation) => match client.call(&Request::Restarts { agent: None }) {
            Ok(Response::Restarts { outlooks }) => Some(Msg::Restarts(generation, Some(outlooks))),
            // A daemon that answered and cannot say (an older one refuses
            // the request): unknown, nothing shown, never "none".
            Ok(_) => Some(Msg::Restarts(generation, None)),
            Err(error) if error.downcast_ref::<RemoteError>().is_some() => {
                Some(Msg::Restarts(generation, None))
            }
            // No daemon answered: that is the link's to say, through the
            // worker's Disconnected; the read in flight ends with it.
            Err(error) => return Err(error),
        },
        Cmd::SecretReviews => {
            match client.call(&Request::SecretReviews {
                recipient: agentdocker_core::HUMAN.into(),
            }) {
                Ok(Response::SecretReviews { reviews }) => Some(Msg::SecretReviews(reviews)),
                Ok(_) => Some(Msg::SecretReviews(Vec::new())),
                Err(error)
                    if error.downcast_ref::<RemoteError>().is_some_and(|remote| {
                        remote.code == agentdocker_core::ErrorCode::Invalid
                    }) =>
                {
                    Some(Msg::SecretReviews(Vec::new()))
                }
                Err(error) => return Err(error),
            }
        }
        Cmd::SecretAnswer(review, answers) => {
            let response = client
                .call(&Request::AnswerSecretReview {
                    from: agentdocker_core::HUMAN.into(),
                    review,
                    answers,
                    retention_acknowledged: true,
                })
                .context("Temporary submission was not confirmed; do not resubmit it")?;
            anyhow::ensure!(
                matches!(response, Response::Ok),
                "Temporary submission was not confirmed; do not resubmit it"
            );
            Some(Msg::SecretCompleted)
        }
        Cmd::SecretCancel(review) => {
            let response = client.call(&Request::CancelSecretReview {
                from: agentdocker_core::HUMAN.into(),
                review,
            })?;
            anyhow::ensure!(
                matches!(response, Response::Ok),
                "Temporary request cancellation was not confirmed"
            );
            Some(Msg::SecretCompleted)
        }
        Cmd::Answer(message, text) => {
            client.call(&Request::Answer {
                from: None,
                message: message.clone(),
                text,
                choices: Vec::new(),
                other: None,
                note: None,
            })?;
            Some(Msg::Answered(message, Ok(())))
        }
        Cmd::AnswerChoices(message, choices, other) => {
            client.call(&Request::Answer {
                from: None,
                message: message.clone(),
                text: String::new(),
                choices,
                other,
                note: None,
            })?;
            Some(Msg::Answered(message, Ok(())))
        }
        Cmd::DismissMessages(message) => {
            let response = client.call(&Request::AckInbox {
                agent: agentdocker_core::HUMAN.to_owned(),
                messages: message.clone(),
            })?;
            anyhow::ensure!(
                matches!(response, Response::Ok),
                "The daemon did not confirm dismissal; messages were retained."
            );
            Some(Msg::MessagesDismissed(message, Ok(())))
        }
        Cmd::Adopt(pid) => {
            let result = match client.call(&Request::Adopt {
                pid,
                name: None,
                runtime: None,
            })? {
                Response::Agent { agent } => Ok(agent.spec.name),
                Response::Error { message, .. } => Err(crate::client::explain(&message)),
                other => Err(unexpected_reply(&other)),
            };
            Some(Msg::Adopted(pid, result))
        }
        Cmd::AdoptAll => {
            let Response::Processes { processes } = client.call(&Request::Discover)? else {
                return Ok(None);
            };
            for (adopted, process) in processes.into_iter().enumerate() {
                client
                    .call(&Request::Adopt {
                        pid: process.pid,
                        name: None,
                        runtime: None,
                    })
                    .with_context(|| {
                        format!(
                            "Connected {adopted} session{} before one could not be connected",
                            if adopted == 1 { "" } else { "s" }
                        )
                    })?;
            }
            // Connected sessions move into the list: nothing to say.
            None
        }
        Cmd::Stop(agent) => {
            client.call(&Request::Stop {
                agent,
                force: false,
            })?;
            None
        }
        Cmd::ResumeProvider(agent, blocked_at) => {
            let response = client.call(&Request::ResumeProvider { agent, blocked_at })?;
            anyhow::ensure!(
                matches!(response, Response::Ok),
                "Delivery could not be resumed: {}",
                refusal(&response)
            );
            None
        }
        Cmd::RetryController(agent) => {
            let response = client.call(&Request::RetryController { agent })?;
            anyhow::ensure!(
                matches!(response, Response::Ok),
                "Message delivery could not be started again: {}",
                refusal(&response)
            );
            None
        }
        Cmd::Launch(spec) => match client.call(&Request::Run { spec: *spec })? {
            Response::Agent { agent } => Some(Msg::Launched(Ok(agent.id.to_string()))),
            _ => Some(Msg::Launched(Err("Unexpected launch response".into()))),
        },
        Cmd::Resume(agent, spec) => {
            match client.call(&Request::ResumeSession { agent, spec: *spec })? {
                Response::Agent { agent } => Some(Msg::Reconnected(Ok((
                    agent.id.to_string(),
                    agent.process_started_at,
                )))),
                _ => Some(Msg::Reconnected(
                    Err("Unexpected reconnect response".into()),
                )),
            }
        }
        Cmd::Conversations(project) => match client.call(&Request::Conversations {
            project,
            reader: None,
        }) {
            Ok(Response::Conversations { conversations }) => {
                Some(Msg::Conversations(asked, Ok(conversations)))
            }
            Ok(_) => None,
            // An older daemon answers `invalid` for a request it has never
            // heard of; that is "no conversations here", not a failure.
            // Anything else (storage, transport) is a failure like any
            // other and leaves the screen as it is.
            Err(error)
                if error
                    .downcast_ref::<RemoteError>()
                    .is_some_and(|e| e.code == agentdocker_core::ErrorCode::Invalid) =>
            {
                Some(Msg::Conversations(asked, Err(error.to_string())))
            }
            Err(error) => return Err(error),
        },
        Cmd::History(conversation, epoch) => match client.call(&Request::History {
            conversation: agentdocker_core::ConversationId::from(conversation.clone()),
            before_seq: None,
            limit: HISTORY_PAGE,
        })? {
            Response::History { messages } => Some(Msg::History(conversation, epoch, messages)),
            _ => None,
        },
        Cmd::HistoryBefore(conversation, before, epoch) => match client.call(&Request::History {
            conversation: agentdocker_core::ConversationId::from(conversation.clone()),
            before_seq: Some(before),
            limit: HISTORY_PAGE,
        })? {
            Response::History { messages } => {
                Some(Msg::HistoryEarlier(conversation, epoch, messages))
            }
            _ => None,
        },
        Cmd::Thread(message, epoch) => {
            // A thread is read whole: page after page until one is short,
            // within the archive's own per-conversation cap. A root the
            // daemon no longer has was pruned.
            let mut after_seq = None;
            let mut replies = Vec::new();
            let root = loop {
                let page = client.call(&Request::Thread {
                    message: message.clone(),
                    after_seq,
                    limit: HISTORY_PAGE,
                });
                let (root, page) = match page {
                    Ok(Response::Thread { root, replies }) => (root, replies),
                    Ok(_) => return Ok(None),
                    Err(error)
                        if error
                            .downcast_ref::<RemoteError>()
                            .is_some_and(|e| e.code == agentdocker_core::ErrorCode::NotFound) =>
                    {
                        return Ok(Some(Msg::ThreadGone(message, epoch)));
                    }
                    Err(error) => return Err(error),
                };
                let short = page.len() < HISTORY_PAGE;
                after_seq = page.last().map(|m| m.seq);
                replies.extend(page);
                if short || replies.len() >= THREAD_CAP {
                    break root;
                }
            };
            Some(Msg::Thread(epoch, root, replies))
        }
        Cmd::MarkRead(conversation, through) => {
            client.call(&Request::MarkRead {
                conversation: agentdocker_core::ConversationId::from(conversation),
                through,
                reader: None,
            })?;
            None
        }
        Cmd::ConversationSend {
            draft,
            to,
            text,
            reply_to,
        } => {
            let response = client.call(&Request::Send {
                from: agentdocker_core::HUMAN.into(),
                to,
                kind: "message".into(),
                payload: serde_json::json!({ "text": text }),
                reply_to,
                links: Vec::new(),
                idempotency_key: None,
            })?;
            let result = match response {
                Response::Sent {
                    message,
                    recipient_readiness,
                    ..
                } => Ok(QueuedSend {
                    message,
                    readiness: recipient_readiness,
                }),
                other => Err(unexpected_reply(&other)),
            };
            Some(Msg::ConversationSent(draft, result))
        }
        Cmd::DenyNote(question, agent, text) => {
            let result = match client.call(&Request::Send {
                from: agentdocker_core::HUMAN.into(),
                to: agent,
                kind: "message".into(),
                payload: serde_json::Value::String(text),
                reply_to: None,
                links: Vec::new(),
                idempotency_key: None,
            }) {
                Ok(Response::Sent { .. }) => Ok(()),
                Ok(other) => Err(shell::NoteFailure {
                    reason: unexpected_reply(&other),
                    certain: false,
                }),
                // The daemon answered no: certainly not sent. Anything
                // else may have been committed before the answer was lost.
                Err(error) => Err(match error.downcast_ref::<crate::client::RemoteError>() {
                    Some(refused) => shell::NoteFailure {
                        reason: crate::client::explain(&refused.message),
                        certain: true,
                    },
                    None => shell::NoteFailure {
                        reason: format!("{error:#}"),
                        certain: false,
                    },
                }),
            };
            Some(Msg::DenyNoteSent(question, result))
        }
        Cmd::SessionSend(agent, text) => {
            let response = client.call(&Request::Send {
                from: agentdocker_core::HUMAN.into(),
                to: agent.clone(),
                kind: "message".into(),
                payload: serde_json::Value::String(text),
                reply_to: None,
                links: Vec::new(),
                idempotency_key: None,
            })?;
            let result = match response {
                Response::Sent {
                    message,
                    recipient_readiness,
                    ..
                } => Ok(QueuedSend {
                    message,
                    readiness: recipient_readiness,
                }),
                _ => Err("Unexpected message response".into()),
            };
            Some(Msg::SessionSent(agent, result))
        }
        Cmd::ProjectSend(agent, project, text) => {
            let response = client.call(&Request::Send {
                from: agentdocker_core::HUMAN.into(),
                to: format!("project:{project}"),
                kind: "message".into(),
                payload: serde_json::Value::String(text),
                reply_to: None,
                links: Vec::new(),
                idempotency_key: None,
            })?;
            let result = match response {
                Response::Sent {
                    message,
                    recipient_readiness,
                    ..
                } => Ok(QueuedSend {
                    message,
                    readiness: recipient_readiness,
                }),
                _ => Err("Unexpected message response".into()),
            };
            Some(Msg::SessionSent(agent, result))
        }
        Cmd::ConnectorEnable(tunnel) => Some(Msg::ConnectorEnabled(enable_connector(tunnel))),
        Cmd::Setup(args) => Some(Msg::Setup(setup(&args))),
        Cmd::Desktop(args) => Some(Msg::Desktop(desktop(&args))),
        Cmd::UpdateCheck => Some(Msg::UpdateChecked(check_update())),
        Cmd::RestartDaemon => Some(Msg::DaemonRestarted(restart_daemon())),
        Cmd::Console(line, cwd) => Some(Msg::Console(console(&line, cwd.as_deref()))),
    })
}

/// Any `agentdocker` command, run with the CLI beside this binary. The
/// command line is the complete surface and it keeps growing; a window
/// that mirrored it in widgets would always lag behind, so the window
/// runs the real thing and shows what it said.
fn console(line: &str, project: Option<&std::path::Path>) -> String {
    let words = match shell_words(line) {
        Some(words) if !words.is_empty() => words,
        Some(_) => return String::new(),
        None => return "unbalanced quotes".to_owned(),
    };
    // `agentdocker agentdocker ps` is a typo worth forgiving.
    let args: Vec<String> = match words.split_first() {
        Some((first, rest)) if first == "agentdocker" => rest.to_vec(),
        _ => words,
    };
    let cli = beside("agentdocker");
    let Some(cli) = cli.to_str().map(str::to_owned) else {
        return "the CLI path is not UTF-8".to_owned();
    };
    let argv: Vec<String> = std::iter::once(cli.clone()).chain(args).collect();
    let cwd = match project
        .map(std::path::Path::to_owned)
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
    {
        Ok(cwd) => cwd,
        Err(err) => return err.to_string(),
    };
    // Bounded, because several commands never finish on their own:
    // `watch`, `events` and `logs -f` stream until the connection closes.
    // Without a limit the first one typed would take the worker thread
    // with it and the window would stop answering.
    match agentdocker_host::command::run(&cwd, &argv, CONSOLE_TIMEOUT) {
        Ok(output) if output.text.trim().is_empty() => {
            format!("(exit {})", if output.success { 0 } else { 1 })
        }
        Ok(output) => output.text,
        Err(err) => format!("cannot run {cli}: {err}"),
    }
}

/// Split a command line on whitespace, honouring single and double
/// quotes, so a note or a summary can contain spaces.
fn shell_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if !word.is_empty() || any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            None => word.push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !word.is_empty() || any {
        words.push(word);
    }
    Some(words)
}

/// The sibling tool of this name, or the bare name for `PATH` to
/// resolve.
///
/// The identity check is the point. macOS volumes are case-insensitive
/// by default, so a bundle whose executable is `AgentDocker` answers
/// `is_file()` for `agentdocker` — and the window then runs *itself*
/// with a CLI argument and reports "unknown argument: setup" from every
/// button that shells out. Comparing against our own path costs one
/// `canonicalize` and rules that out however the bundle is laid out.
impl App {
    /// The serving daemon's version when it is behind this window.
    pub(crate) fn daemon_behind_now(&self) -> Option<&str> {
        daemon_behind(
            self.link.info()?,
            env!("CARGO_PKG_VERSION"),
            self.own_release.as_deref(),
        )
    }

    pub(crate) fn daemon_restarting(&self) -> bool {
        self.daemon_restarting
    }

    /// The daemon that answers says whether it keeps conversations, to
    /// something asked on `asked`. An answer to another connection's
    /// question is dropped: this one asks its own.
    fn answer_conversations(&mut self, asked: link::Connection, keeps: bool) {
        if let Some(service) = self.link.answering(asked) {
            service.conversations = link::Capability::Answered(keeps);
        }
    }

    /// The link up, with a daemon that has said whether it keeps
    /// conversations: what a test of Messages or of the Inbox starts
    /// from.
    #[cfg(test)]
    pub(crate) fn with_conversations(&mut self, keeps: bool) {
        self.link.open();
        self.answer_conversations(self.link.connection(), keeps);
    }
}

/// Which daemon answered: what it says it is and where it runs from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DaemonInfo {
    pub version: String,
    pub executable: Option<std::path::PathBuf>,
}

/// The installed release a path belongs to: the directory under the
/// managed installation's `desktop/versions/`. `None` for anything else, a
/// source build say, where only the version can be compared.
pub(crate) fn installed_release(path: &std::path::Path) -> Option<String> {
    let parts: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
    parts
        .windows(3)
        .find(|w| w[0] == "desktop" && w[1] == "versions")
        .and_then(|w| w[2].to_str())
        .map(str::to_owned)
}

/// A daemon older than this window: an older version, or another installed
/// release than the one this window runs from (two builds of one version
/// differ only there). Its version, for the notice, when it is behind.
pub(crate) fn daemon_behind<'a>(
    daemon: &'a DaemonInfo,
    own_version: &str,
    own_release: Option<&str>,
) -> Option<&'a str> {
    let older = match (
        semver::Version::parse(&daemon.version),
        semver::Version::parse(own_version),
    ) {
        (Ok(theirs), Ok(ours)) => theirs.cmp_precedence(&ours) == std::cmp::Ordering::Less,
        _ => false,
    };
    let other_release = own_release.is_some_and(|ours| {
        daemon
            .executable
            .as_deref()
            .and_then(installed_release)
            .is_some_and(|theirs| theirs != ours)
    });
    (older || other_release).then_some(daemon.version.as_str())
}

/// A reply this window did not expect, named by its kind, not dumped.
fn unexpected_reply(response: &Response) -> String {
    let kind = serde_json::to_value(response)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    format!("The background service gave an answer this app did not expect ({kind}).")
}

/// Why the daemon said no, in its words, or what it said instead.
fn refusal(response: &Response) -> String {
    match response {
        Response::Error { message, .. } => crate::client::explain(message),
        other => unexpected_reply(other),
    }
}

/// `agentdocker daemon restart` from the CLI beside this window: it asks the
/// serving daemon to stop, then starts the installed release.
fn restart_daemon() -> Result<(), String> {
    let cli = beside("agentdocker");
    let argv = vec![
        cli.to_str().ok_or("CLI path is not UTF-8")?.to_owned(),
        "daemon".into(),
        "restart".into(),
    ];
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let output = agentdocker_host::command::run(&cwd, &argv, Duration::from_secs(90))
        .map_err(|error| error.to_string())?;
    if output.success {
        Ok(())
    } else {
        Err(output
            .text
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("no reason given")
            .trim_start_matches("Error: ")
            .to_owned())
    }
}

fn beside(name: &str) -> std::path::PathBuf {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let me = agentdocker_host::procinfo::executable_path().ok();
    let real = |path: &std::path::Path| path.canonicalize().ok();
    me.as_deref()
        .and_then(|me| me.parent())
        .map(|dir| dir.join(&name))
        .filter(|sibling| sibling.is_file())
        .filter(|sibling| real(sibling) != me.as_deref().and_then(real))
        .unwrap_or_else(|| std::path::PathBuf::from(name))
}

/// Keep provider edits in the CLI; only its redacted plan/report crosses
/// into the window. Configuration snapshots stay in private setup receipts.
fn setup(args: &[String]) -> Result<serde_json::Value, String> {
    let cli = beside("agentdocker");
    let cli_arg = cli.to_str().ok_or("CLI path is not UTF-8")?;
    let mut argv = vec![cli_arg.to_owned(), "setup".into()];
    argv.extend_from_slice(args);
    argv.push("--json".into());
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let output = agentdocker_host::command::run(&cwd, &argv, Duration::from_secs(60))
        .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(format!("Setup failed: {}", output.text.trim()));
    }
    serde_json::from_str(&output.stdout).map_err(|error| format!("Invalid setup reply: {error}"))
}

/// Service startup has a separate bounded worker; it never blocks messages or
/// periodic daemon reads. The CLI refuses to overwrite different service setup.
fn enable_connector(tunnel: ConnectorTunnel) -> Result<(), String> {
    let cli = beside("agentdocker");
    let argv = vec![
        cli.to_str().ok_or("CLI path is not UTF-8")?.to_owned(),
        "connector".into(),
        "enable".into(),
        "--tunnel".into(),
        tunnel.argument().into(),
        "--allow-from".into(),
        "anthropic".into(),
        "--allow-from".into(),
        "openai".into(),
    ];
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let output = agentdocker_host::command::run(&cwd, &argv, Duration::from_secs(45))
        .map_err(|error| format!("Browser connection setup failed: {error}"))?;
    if !output.success {
        return Err(format!(
            "Browser connection setup failed: {}",
            output.text.trim()
        ));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if agentdocker_host::connector::serving(&agentdocker_host::dirs::home()).is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("The login service was installed, but the browser connection is not ready. Check that the tunnel is installed and signed in, then try again. Tailscale also needs Funnel enabled for this machine.".into())
}

/// Copying and OS signature verification run separately from socket refreshes.
fn desktop(args: &[String]) -> Result<serde_json::Value, String> {
    desktop_with_timeout(args, Duration::from_secs(600))
}

fn check_update() -> Result<serde_json::Value, String> {
    desktop_with_timeout(
        &["update".into(), "--check".into()],
        Duration::from_secs(45),
    )
}

fn desktop_with_timeout(args: &[String], timeout: Duration) -> Result<serde_json::Value, String> {
    let cli = beside("agentdocker");
    let mut argv = vec![
        cli.to_str().ok_or("CLI path is not UTF-8")?.to_owned(),
        "desktop".into(),
    ];
    argv.extend_from_slice(args);
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let output =
        agentdocker_host::command::run(&cwd, &argv, timeout).map_err(|error| error.to_string())?;
    if !output.success {
        return Err(desktop_failure(args, &output.text));
    }
    serde_json::from_str(&output.stdout)
        .map_err(|error| format!("Invalid installation reply: {error}"))
}

/// What a failed `agentdocker desktop …` says in the window: which operation
/// failed, and why in a sentence. A check that could not reach the network
/// is not an installation that failed, and curl's exit codes are not the
/// reason a person can act on. The CLI's own text is the fallback.
pub(crate) fn desktop_failure(args: &[String], output: &str) -> String {
    // The operation is the first bare word that is not a flag's value, so
    // `--prefix <dir>` (or a future `--channel preview`) is never taken for it.
    let mut words = args.iter().map(String::as_str);
    let mut operation = None;
    while let Some(arg) = words.next() {
        if let Some(flag) = arg.strip_prefix("--") {
            if !flag.contains('=')
                && matches!(
                    flag,
                    "prefix"
                        | "from"
                        | "feed"
                        | "keep"
                        | "channel"
                        | "expect-plan"
                        | "expect-release"
                        | "expect-current"
                )
            {
                words.next();
            }
            continue;
        }
        operation = Some(arg);
        break;
    }
    let checking = args.iter().any(|arg| arg == "--check");
    let what = match operation {
        Some("update") if checking => "Could not check for updates",
        Some("update") => "Could not download the update",
        Some("rollback") => "Could not roll back",
        Some("prune") => "Could not clean up old versions",
        Some("uninstall") => "Could not remove the installation",
        Some("status") => "Could not read the installation",
        _ => "Installation failed",
    };
    let offline = [
        "Could not resolve host",
        "Failed to connect",
        "Connection timed out",
        "Operation timed out",
        "Network is unreachable",
    ];
    if offline.iter().any(|needle| output.contains(needle)) {
        return format!(
            "{what}: GitHub could not be reached. Check the internet connection and try again."
        );
    }
    // The CLI prints `Error: <context>: <cause>`; the last line carries it.
    let reason = output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("no reason given")
        .trim_start_matches("Error: ");
    format!("{what}: {reason}")
}

fn spawn_events(client: Arc<Client>, tx: SyncSender<Msg>, ctx: Wake) {
    std::thread::spawn(move || {
        loop {
            let tx_events = tx.clone();
            let ctx_events = ctx.clone();
            let ready_tx = tx.clone();
            let ready_ctx = ctx.clone();
            let result = client.events(
                100,
                move || {
                    let _ = ready_tx.send(Msg::Connected(link::Report::Stream));
                    ready_ctx.request_repaint();
                },
                move |event| {
                    let sent = tx_events.send(Msg::Event(Box::new(event))).is_ok();
                    ctx_events.request_repaint();
                    sent
                },
            );
            let reason = match result {
                Ok(()) => "event stream ended".to_owned(),
                Err(err) => err.to_string(),
            };
            if tx
                .send(Msg::Disconnected(link::Report::Stream, reason))
                .is_err()
            {
                return;
            }
            ctx.request_repaint();
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// The label a tool is shown under, or its runtime id when the catalog
/// does not know it.
pub(crate) fn runtime_label(runtime: &str) -> String {
    agentdocker_core::runtime::spec(runtime)
        .map(|spec| spec.label.to_owned())
        .unwrap_or_else(|| runtime.to_owned())
}

/// The tool an agent's row names. An agent the remote connector registered
/// carries the browser extension's runtime, but whichever client of the
/// account calls it — the side panel, the web or desktop app, a terminal —
/// is unknown, so it is named for the account's connector, not the extension.
pub(crate) fn agent_tool_label(agent: &agentdocker_core::AgentRecord) -> String {
    if agent.via_connector() {
        return match agent.spec.runtime.as_str() {
            "claude-browser" => "Claude (connector)",
            "chatgpt-browser" => "ChatGPT (connector)",
            _ => "Connector",
        }
        .to_owned();
    }
    runtime_label(&agent.spec.runtime)
}

/// How many cards the window keeps of one board: five pages. Past that
/// the board says so; archiving done cards is how it gets shorter.
pub(crate) const BOARD_KEEP: usize = 500;

/// The board on view: which project's, its cards as read so far —
/// pages appended as asked for — and whether the daemon has more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Board {
    pub project: String,
    pub cards: Vec<agentdocker_core::Task>,
    /// Each card's time in its lanes, as the daemon folded it; a card
    /// without one came from a daemon from before.
    pub times: Vec<agentdocker_core::CardTimes>,
    pub more: bool,
    /// The page on its way, by ask; the control says so and asks for no
    /// other until it is answered, refused or superseded.
    pub pending_more: Option<u64>,
}

impl Board {
    pub fn loading_more(&self) -> bool {
        self.pending_more.is_some()
    }
}

/// A card being filed from the board.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskDraft {
    pub title: String,
    pub acceptance: String,
    /// The filing on its way, by number; typing waits for its reply.
    pub sending: Option<u64>,
    pub error: Option<String>,
}

impl TaskDraft {
    pub fn sending(&self) -> bool {
        self.sending.is_some()
    }
}

/// A card in full, as its open detail shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardDetail {
    pub task: agentdocker_core::Task,
    pub board: agentdocker_core::Board,
    pub comments: Vec<agentdocker_core::Comment>,
    pub history: Vec<agentdocker_core::TaskEntry>,
    pub blockers: Vec<agentdocker_core::Task>,
    pub children: Vec<agentdocker_core::Task>,
    pub plan: Option<agentdocker_core::Plan>,
    pub files: Vec<agentdocker_core::ProjectFile>,
    /// Its stays and time in each lane, from its whole history.
    pub times: Option<agentdocker_core::CardTimes>,
}

/// What reading a project's roles came back with: the roles, a daemon
/// that has no palette (it cannot read the request), or a read that
/// failed and is to be tried again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaletteRead {
    Roles(Vec<agentdocker_core::RoleDef>),
    Unsupported,
    Failed,
}

/// Memories read at once: the newest, or the best answers to a search.
pub(crate) const MEMORY_PAGE: usize = 100;

/// A project's tags, rules, plans (without bodies) and files.
#[derive(Clone, Debug, Default)]
pub(crate) struct Workspace {
    pub tags: Vec<agentdocker_core::Tag>,
    pub rules: Vec<agentdocker_core::Rule>,
    pub plans: Vec<agentdocker_core::Plan>,
    pub files: Vec<agentdocker_core::ProjectFile>,
    /// Its current memories, newest first, as last read.
    pub memories: Vec<agentdocker_core::memory::Memory>,
    /// How the last read of its memory went.
    pub memory: MemoryRead,
}

/// How reading a project's memory went: read, a daemon from before memory,
/// or a failure, which keeps the memories read before it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum MemoryRead {
    #[default]
    Loaded,
    Unsupported,
    Failed(String),
}

/// Whether an error says the daemon cannot read the request at all.
fn unsupported(code: agentdocker_core::protocol::ErrorCode, message: &str) -> bool {
    code == agentdocker_core::protocol::ErrorCode::Invalid
        && message.starts_with("malformed request")
}

/// What the person changes on a card: each field given is set; an
/// empty size, due or parent clears it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CardChange {
    pub title: Option<String>,
    pub acceptance: Option<String>,
    pub description: Option<String>,
    pub assignee: Option<String>,
    pub priority: Option<agentdocker_core::Priority>,
    pub size: Option<String>,
    pub due: Option<String>,
    pub external_blocker: Option<String>,
    pub tags: Option<Vec<String>>,
}

const PAUSE_CONTROLS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseAction {
    Pause,
    Resume,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PauseRequest {
    id: MessageId,
    project: String,
    action: PauseAction,
}

/// Drafts and in-flight operations remain with their project across navigation.
#[derive(Clone, Debug, Default)]
struct PauseControl {
    draft: Option<String>,
    pending: Option<PauseRequest>,
    error: Option<String>,
}

/// The one line under a browser extension's name: which browsers have
/// it, and that its sessions never appear here.
/// The one line under an in-browser runtime's name: where its extension
/// is, and whether its sessions reach here — through the connector when
/// one is serving, and what to do when none is.
pub(crate) fn in_browser_word(
    runtime: &agentdocker_core::runtime::RuntimeInfo,
    connected: usize,
    connector: Option<&agentdocker_host::connector::Serving>,
) -> String {
    let mut browsers: Vec<&str> = runtime
        .extensions
        .iter()
        .map(|e| e.browser.as_str())
        .collect();
    browsers.dedup();
    let installed = if browsers.is_empty() {
        "Not installed in a browser here".to_owned()
    } else {
        format!("Installed in {}", browsers.join(", "))
    };
    // A consent through the connector is the account's, not the
    // extension's: whichever client of the account calls — this extension,
    // the web or desktop app, a terminal — comes in as the agent it made.
    match (connected, connector) {
        (0, Some(_)) => format!(
            "{installed} · the connector is ready; add it to {} and its clients appear here",
            account_word(&runtime.name)
        ),
        (0, None) => {
            format!(
                "{installed} · its sessions reach here only through the connector, which is not running"
            )
        }
        (1, _) => format!(
            "{installed} · clients of {} reach here as one agent through the connector",
            account_word(&runtime.name)
        ),
        (n, _) => format!(
            "{installed} · clients of {} reach here as {n} agents through the connector",
            account_word(&runtime.name)
        ),
    }
}

/// The account an in-browser runtime's connector consent belongs to, as
/// the person calls it.
fn account_word(runtime: &str) -> &'static str {
    match runtime {
        "claude-browser" => "your Claude account",
        "chatgpt-browser" => "your ChatGPT account",
        _ => "the vendor account",
    }
}

/// Where a vendor's settings take a connector's MCP URL.
pub(crate) fn add_connector_words(runtime: &str) -> &'static str {
    match runtime {
        "claude-browser" => {
            "Claude › Settings › Connectors › Add custom connector › paste the MCP URL › Connect"
        }
        "chatgpt-browser" => {
            "ChatGPT › Settings › Connectors › Advanced › Developer mode › Create › paste the MCP URL, OAuth"
        }
        _ => "in the vendor's connector settings, paste the MCP URL",
    }
}

/// "Chrome · Work · 1.0.93": the browser, the profile when there are
/// several, the version when the manifest says one.
pub(crate) fn extension_words(extension: &agentdocker_core::runtime::InstalledExtension) -> String {
    let mut parts = vec![extension.browser.clone()];
    parts.extend(extension.profile.clone());
    parts.extend(extension.version.clone());
    parts.join(" · ")
}

/// What "needs setup" is missing, for the Tools row: the MCP entry, the
/// hooks, or the one or two hook events a release began to require. Hooks
/// an earlier version installed, with the MCP entry in place, are
/// outdated rather than missing: Set up adds what they lack.
pub(crate) fn missing_setup(runtime: &agentdocker_core::runtime::RuntimeInfo) -> String {
    use agentdocker_core::runtime::Wiring;
    let mut parts = Vec::new();
    if runtime.mcp == Wiring::Missing {
        parts.push("MCP entry".to_owned());
    }
    if runtime.hooks == Wiring::Missing {
        let missing = &runtime.hooks_missing;
        let required = agentdocker_host::runtimes::hook_events(&runtime.name).len();
        parts.push(match missing.len() {
            0 => "hooks".to_owned(),
            n if n == required => "hooks".to_owned(),
            1 => format!("{} hook", missing[0]),
            2 => format!("{} and {} hooks", missing[0], missing[1]),
            n => format!("{} and {} more hooks", missing[0], n - 1),
        });
    }
    match parts.as_slice() {
        [hooks] if runtime.hooks_outdated() => format!("Hooks outdated · missing {hooks}"),
        [] => "Needs setup".to_owned(),
        [one] => format!("Needs setup · missing {one}"),
        [a, b] => format!("Needs setup · missing {a} and {b}"),
        _ => "Needs setup".to_owned(),
    }
}

/// A notification's message being looked for in its conversation's
/// archive: the conversation, the message, how many pages back have
/// been asked for, and the seq the last page was asked before — so a
/// refresh of the newest page is not taken for the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seek {
    pub conversation: String,
    pub message: MessageId,
    pub pages: usize,
    pub before: Option<u64>,
    pub refresh_pending: bool,
}

/// Open a file with the system's app for it.
fn open_with_system(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("The file could not be opened: {e}"))
}

/// Open a URL in the browser, or a path with the system's app for it. An
/// agent writes a card's links, so a path that would run something when
/// opened (`runs_when_opened`) is shown in its folder instead.
pub(crate) fn open_target(target: &str) -> Result<(), String> {
    let is_web = target.starts_with("https://") || target.starts_with("http://");
    let path = std::path::Path::new(target);
    if !is_web && !path.exists() {
        return Err(format!("{target} is not on this machine"));
    }
    if !is_web && runs_when_opened(path) {
        return reveal(path);
    }
    open_with_system(path)
}

/// Whether opening a path would run something rather than show it: an app
/// bundle, a script, an installer or a shortcut by its kind, or a file
/// marked executable.
fn runs_when_opened(path: &std::path::Path) -> bool {
    // A link is judged by what it leads to, and a link whose end cannot be
    // read is not opened at all: `notes` could lead to an app.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return match std::fs::canonicalize(path) {
            Ok(target) => target == path || runs_when_opened(&target),
            Err(_) => true,
        };
    }
    launches(path)
}

/// Whether a path that is not a link runs something when opened.
fn launches(path: &std::path::Path) -> bool {
    const LAUNCHERS: &[&str] = &[
        "app",
        "command",
        "tool",
        "terminal",
        "workflow",
        "action",
        "scpt",
        "applescript",
        "pkg",
        "mpkg",
        "dmg",
        "jar",
        "desktop",
        "sh",
        "bash",
        "zsh",
        "fish",
        "py",
        "rb",
        "pl",
        "exe",
        "bat",
        "cmd",
        "com",
        "ps1",
        "msi",
        "lnk",
        "vbs",
        "vbe",
        "js",
        "jse",
        "wsf",
        "wsh",
        "scr",
        "hta",
        "cpl",
        "reg",
        "pif",
        "msc",
        "msp",
        "appref-ms",
        "application",
        "gadget",
        "url",
        "webloc",
        "inetloc",
        "fileloc",
    ];
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|kind| LAUNCHERS.contains(&kind.to_ascii_lowercase().as_str()))
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        {
            return true;
        }
    }
    false
}

/// Show a path selected in its folder, without opening it.
fn reveal(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg("-R").arg(path);
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("explorer");
        command.arg(format!("/select,{}", path.display()));
        command
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        // A bare relative name's parent is empty, which xdg-open cannot open.
        command.arg(
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new(".")),
        );
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("The folder could not be opened: {e}"))
}

#[cfg(test)]
pub(crate) mod tests {
    /// The app reads memory as the person, in the workspace and from the
    /// search box alike, so a memory said only to some roles is shown.
    #[test]
    fn the_app_searches_memory_as_the_person() {
        let agentdocker_core::Request::MemorySearch {
            from,
            project,
            query,
            ..
        } = super::memory_search("/work/a", "deploys")
        else {
            panic!("a memory search")
        };
        assert_eq!(
            (from.as_deref(), project.as_deref(), query.as_str()),
            (Some(agentdocker_core::HUMAN), Some("/work/a"), "deploys")
        );
    }

    /// A link an agent wrote never runs what it points at: a launcher by
    /// its kind, or an executable file, is shown in its folder.
    #[test]
    fn a_link_to_something_that_runs_is_shown_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "Tool.app",
            "fix.command",
            "setup.PKG",
            "run.sh",
            "x.exe",
            "go.webloc",
        ] {
            assert!(super::runs_when_opened(&dir.path().join(name)), "{name}");
        }
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "# notes").unwrap();
        assert!(!super::runs_when_opened(&notes));
        assert!(!super::runs_when_opened(dir.path()), "a plain folder opens");
        #[cfg(unix)]
        {
            // A harmless name leading to an app is the app.
            let app = dir.path().join("Tool.app");
            std::fs::create_dir(&app).unwrap();
            let link = dir.path().join("notes");
            std::os::unix::fs::symlink(&app, &link).unwrap();
            assert!(super::runs_when_opened(&link), "a link to an app bundle");
            let to_notes = dir.path().join("readme");
            std::os::unix::fs::symlink(&notes, &to_notes).unwrap();
            assert!(
                !super::runs_when_opened(&to_notes),
                "a link to a note opens"
            );
            let dangling = dir.path().join("gone");
            std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
            assert!(
                super::runs_when_opened(&dangling),
                "an unreadable end is not opened"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let program = dir.path().join("build");
            std::fs::write(&program, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                super::runs_when_opened(&program),
                "executable without a kind"
            );
        }
    }

    #[test]
    fn a_daemon_behind_the_window_is_named_by_version_or_by_release() {
        use std::path::Path;
        let release = |id: &str| {
            Some(
                Path::new("/Users/p/.local/share/agentdocker/desktop/versions")
                    .join(id)
                    .join("AgentDocker.app/Contents/MacOS/agentd"),
            )
        };
        assert_eq!(
            super::installed_release(release("abc").unwrap().as_path()).as_deref(),
            Some("abc")
        );
        assert_eq!(
            super::installed_release(Path::new("/src/target/debug/agentd")),
            None
        );
        let older = super::DaemonInfo {
            version: "0.1.0".into(),
            executable: None,
        };
        assert_eq!(
            super::daemon_behind(&older, "0.2.0-beta.1", None),
            Some("0.1.0")
        );
        let same = super::DaemonInfo {
            version: "0.2.0-beta.1".into(),
            executable: release("new"),
        };
        assert_eq!(
            super::daemon_behind(&same, "0.2.0-beta.1", Some("new")),
            None
        );
        // One version, two builds: only the release directory tells them apart.
        let stale = super::DaemonInfo {
            version: "0.2.0-beta.1".into(),
            executable: release("old"),
        };
        assert_eq!(
            super::daemon_behind(&stale, "0.2.0-beta.1", Some("new")),
            Some("0.2.0-beta.1")
        );
        // A source build compares versions only; a newer daemon is not behind.
        assert_eq!(super::daemon_behind(&stale, "0.2.0-beta.1", None), None);
        let newer = super::DaemonInfo {
            version: "0.3.0".into(),
            executable: None,
        };
        assert_eq!(super::daemon_behind(&newer, "0.2.0-beta.1", None), None);
    }

    #[test]
    fn an_older_daemon_that_cannot_parse_a_request_says_so_plainly() {
        let raw = "malformed request: unknown variant `usage`, expected one of `ping`, `build_image` at line 1 column 132";
        assert_eq!(crate::client::explain(raw), crate::client::OLDER_DAEMON);
        assert_eq!(
            crate::client::explain("recipient is paused"),
            "recipient is paused"
        );
        let error = crate::client::RemoteError {
            code: agentdocker_core::ErrorCode::Invalid,
            message: raw.into(),
        };
        assert!(
            !error.to_string().contains("Invalid"),
            "no debug-formatted codes"
        );
    }

    #[test]
    fn a_failed_desktop_command_names_what_failed_in_plain_words() {
        let check: Vec<String> = ["update", "--check"].map(String::from).into();
        assert_eq!(
            super::desktop_failure(
                &check,
                "Error: cannot fetch the update feed: download of https://x failed: curl: (6) Could not resolve host: github.com"
            ),
            "Could not check for updates: GitHub could not be reached. Check the internet connection and try again."
        );
        let rollback: Vec<String> = ["--prefix", "/tmp/p", "rollback"].map(String::from).into();
        assert_eq!(
            super::desktop_failure(&rollback, "Error: no previous version is retained\n"),
            "Could not roll back: no previous version is retained"
        );
        assert!(
            !super::desktop_failure(&check, "Error: x").starts_with("Installation failed"),
            "a check is not an installation"
        );
        let with_value: Vec<String> = ["--prefix", "status", "update", "--check"]
            .map(String::from)
            .into();
        assert!(
            super::desktop_failure(&with_value, "Error: x")
                .starts_with("Could not check for updates"),
            "a flag's value is never the operation"
        );
    }

    use super::*;

    /// The Tools row says what setup is missing: the one hook event a
    /// release began to require, the MCP entry, or both — and only
    /// "hooks" when none of them is wired.
    /// A browser extension's row says which browsers have it and that no
    /// session of it can appear here; its details name each profile.
    #[test]
    fn the_tools_row_for_a_browser_extension_says_its_sessions_are_elsewhere() {
        use agentdocker_core::runtime::{InstalledExtension, RuntimeInfo, Wiring};
        let extension = |browser: &str, profile: Option<&str>| InstalledExtension {
            label: "Claude".into(),
            browser: browser.into(),
            profile: profile.map(str::to_owned),
            version: Some("1.0.93".into()),
            bridge: None,
        };
        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("claude-browser");
        let runtime = RuntimeInfo {
            name: "claude-browser".into(),
            vendor: "Anthropic".into(),
            label: "Claude (browser extension)".into(),
            cli: None,
            version: None,
            apps: vec![],
            extensions: vec![
                extension("Chrome", Some("Person 1")),
                extension("Chrome", Some("Work")),
                extension("Brave", None),
            ],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Unsupported,
            hooks: Wiring::Unsupported,
            hooks_missing: vec![],
            shell: Wiring::Unsupported,
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        assert!(runtime.installed() && runtime.in_browser());
        let serving = agentdocker_host::connector::Serving {
            pid: 1,
            public_url: "https://node.example.ts.net".into(),
            authorize_url: None,
            bind: "127.0.0.1:1".into(),
            default_project: None,
            pairing_code: "ABCD-EFGH".into(),
            started_at: Utc::now(),
            tunnel: None,
            allowlist_prefixes: 0,
            process_started_at: None,
        };
        assert_eq!(
            in_browser_word(&runtime, 0, None),
            "Installed in Chrome, Brave · its sessions reach here only through the connector, which is not running"
        );
        assert_eq!(
            in_browser_word(&runtime, 0, Some(&serving)),
            "Installed in Chrome, Brave · the connector is ready; add it to your Claude account and its clients appear here"
        );
        // Nothing says which client of the account called: the count is of
        // the agents its consents made, never of browsers.
        assert_eq!(
            in_browser_word(&runtime, 1, Some(&serving)),
            "Installed in Chrome, Brave · clients of your Claude account reach here as one agent through the connector"
        );
        assert_eq!(
            in_browser_word(&runtime, 2, None),
            "Installed in Chrome, Brave · clients of your Claude account reach here as 2 agents through the connector"
        );
        assert!(add_connector_words("claude-browser").starts_with("Claude › Settings"));
        assert!(add_connector_words("chatgpt-browser").starts_with("ChatGPT › Settings"));
        assert_eq!(
            extension_words(&runtime.extensions[1]),
            "Chrome · Work · 1.0.93"
        );
        assert_eq!(extension_words(&runtime.extensions[2]), "Brave · 1.0.93");
    }

    /// A connector agent's row names the account's connector, not the
    /// browser extension its runtime is shared with: nothing says which
    /// client of the account calls it. Any other record keeps its tool.
    #[test]
    fn a_connector_agent_is_named_for_the_connector_not_the_extension() {
        let record = |runtime: &str, connector: bool| {
            let mut spec = agentdocker_core::AgentSpec {
                name: "claude-connector-ab12".into(),
                runtime: runtime.into(),
                ..agentdocker_core::AgentSpec::default()
            };
            if connector {
                spec.labels.insert(
                    agentdocker_core::agent::CONNECTOR_LABEL.into(),
                    "true".into(),
                );
            }
            agentdocker_core::AgentRecord::new(spec, false, Utc::now())
        };
        assert_eq!(
            agent_tool_label(&record("claude-browser", true)),
            "Claude (connector)"
        );
        assert_eq!(
            agent_tool_label(&record("chatgpt-browser", true)),
            "ChatGPT (connector)"
        );
        assert_eq!(agent_tool_label(&record("browser", true)), "Connector");
        assert_eq!(
            agent_tool_label(&record("claude-browser", false)),
            runtime_label("claude-browser")
        );
        assert_eq!(
            agent_tool_label(&record("codex", false)),
            runtime_label("codex")
        );
    }

    #[test]
    fn the_tools_row_says_which_hook_is_missing() {
        use agentdocker_core::runtime::{RuntimeInfo, Wiring};
        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("claude-code");
        let mut runtime = RuntimeInfo {
            name: "claude-code".into(),
            vendor: "Anthropic".into(),
            label: "Claude Code".into(),
            cli: Some("/opt/claude".into()),
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Missing,
            hooks_missing: vec!["StopFailure".into()],
            shell: Wiring::Unsupported,
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        assert_eq!(
            missing_setup(&runtime),
            "Hooks outdated · missing StopFailure hook"
        );
        runtime.hooks_missing = vec!["Stop".into(), "StopFailure".into()];
        assert_eq!(
            missing_setup(&runtime),
            "Hooks outdated · missing Stop and StopFailure hooks"
        );
        runtime.hooks_missing = vec!["Stop".into(), "StopFailure".into(), "SessionEnd".into()];
        assert_eq!(
            missing_setup(&runtime),
            "Hooks outdated · missing Stop and 2 more hooks"
        );
        runtime.mcp = Wiring::Missing;
        assert_eq!(
            missing_setup(&runtime),
            "Needs setup · missing MCP entry and Stop and 2 more hooks"
        );
        runtime.mcp = Wiring::Wired;
        runtime.hooks_missing = agentdocker_host::runtimes::hook_events("claude-code")
            .iter()
            .map(|(e, _)| e.to_string())
            .collect();
        runtime.mcp = Wiring::Missing;
        assert_eq!(
            missing_setup(&runtime),
            "Needs setup · missing MCP entry and hooks"
        );
        runtime.hooks = Wiring::Wired;
        runtime.hooks_missing.clear();
        assert_eq!(missing_setup(&runtime), "Needs setup · missing MCP entry");
    }

    /// What reaches the person in `#all`, a channel or a contested room is
    /// read through as each list arrives — the app does not show those —
    /// so it never fills their queue or a badge: once per newest message,
    /// again when a newer one arrives or the ask was refused, and never for
    /// a project's chat or a direct message.
    #[test]
    fn hidden_conversations_are_read_through_as_each_list_arrives() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        let summary = |conversation: &str, kind: &str, unread: u64, last: u64| {
            serde_json::from_value::<agentdocker_core::ConversationSummary>(serde_json::json!({
                "conversation": conversation, "kind": kind, "title": "",
                "members": [], "unread": unread, "last_seq": last,
            }))
            .unwrap()
        };
        let list = |all: u64| {
            vec![
                summary("everyone:project", "everyone", 2, 10),
                summary("dm:agent-a:user", "dm", 1, 11),
                summary("all", "all", 1, all),
                summary("channel:named", "channel", 3, 13),
                summary("channel:contested", "collision", 40, 14),
                summary("channel:quiet", "channel", 0, 15),
                summary("notices:agent-a", "notices", 5, 16),
            ]
        };
        let reads = |requests: &queue::Receiver| {
            let mut reads: Vec<(String, u64)> = requests
                .try_iter()
                .filter_map(|cmd| match cmd {
                    Cmd::MarkRead(conversation, through) => Some((conversation, through)),
                    _ => None,
                })
                .collect();
            reads.sort();
            reads
        };
        messages
            .send(Msg::Conversations(app.link.connection(), Ok(list(12))))
            .unwrap();
        app.drain();
        assert_eq!(
            reads(&requests),
            [
                ("all".to_owned(), 12),
                ("channel:contested".to_owned(), 14),
                ("channel:named".to_owned(), 13),
            ]
        );
        // The same list again asks for nothing; a newer message in one
        // asks for that one alone.
        messages
            .send(Msg::Conversations(app.link.connection(), Ok(list(12))))
            .unwrap();
        app.drain();
        assert!(reads(&requests).is_empty());
        messages
            .send(Msg::Conversations(app.link.connection(), Ok(list(17))))
            .unwrap();
        app.drain();
        assert_eq!(reads(&requests), [("all".to_owned(), 17)]);
        // A refused ask is asked again on the next list.
        app.rejected(Cmd::MarkRead("channel:named".into(), 13), "full");
        messages
            .send(Msg::Conversations(app.link.connection(), Ok(list(17))))
            .unwrap();
        app.drain();
        assert_eq!(reads(&requests), [("channel:named".to_owned(), 13)]);
        assert!(app.status.is_empty(), "a background read says nothing");
    }

    #[test]
    fn text_zoom_reflows_messages_without_a_window_resize() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.shell.width = 1180.0;
        app.shell.thread = Some("thread-fixture".to_owned().into());
        let _ = app.update(Message::TextSize(14.0));
        let preferred = app.panes.widths;
        assert!(!app.messages_compact());
        let _ = app.update(Message::TextSize(18.0));
        assert!(
            !app.narrow(),
            "exercise the wide shell with a constrained workspace"
        );
        assert!(
            app.messages_compact(),
            "zoom alone must prevent collapsed columns"
        );
        let _ = app.update(Message::TextSize(14.0));
        assert!(!app.messages_compact());
        assert_eq!(app.panes.widths, preferred);
    }

    /// The window looks at the inbox; it does not consume it.
    ///
    /// Messages reach the person at the keyboard because they are an agent
    /// like any other, and their inbox is where those messages sit. Reading
    /// it with `drain: true` would delete them out from under whoever is
    /// reading the screen — and this screen polls, so it would do it every
    /// couple of seconds. A room's messages are never taken for direct ones.
    #[test]
    fn the_inbox_is_read_without_being_taken_and_rooms_stay_out_of_direct() {
        assert!(
            matches!(inbox_request(), Request::Inbox { drain: false, .. }),
            "a window that polls must never drain what it shows"
        );

        let inbox: Vec<agentdocker_core::Envelope> = serde_json::from_value(serde_json::json!([
            {"id": "m1", "from": "a", "to": {"kind": "channel", "value": "room-one"},
             "kind": "chat", "payload": "first",
             "sent_at": "2026-09-08T03:00:00Z"},
            {"id": "m2", "from": "b", "to": {"kind": "channel", "value": "room-two"},
             "kind": "chat", "payload": {"channel": "wrong-room", "text": "elsewhere"},
             "sent_at": "2026-09-08T03:01:00Z"},
            {"id": "m3", "from": "a", "to": {"kind": "channel", "value": "room-one"},
             "kind": "chat", "payload": {"channel": "room-one", "text": "second"},
             "sent_at": "2026-09-08T03:02:00Z"},
            {"id": "m4", "from": "b", "to": {"kind": "agent", "value": "user"},
             "kind": "chat", "payload": {"channel": "room-one", "text": "just to you"},
             "sent_at": "2026-09-08T03:03:00Z"}
        ]))
        .unwrap();
        let (said, direct) = by_room(inbox.iter().chain(std::iter::once(&inbox[0])));
        assert_eq!(said["room-one"].len(), 2, "kept together and in order");
        assert_eq!(said["room-one"][0].id.as_str(), "m1");
        assert_eq!(said["room-two"].len(), 1);
        // A message with no room is not filed under whichever room
        // happens to sort first.
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].id.as_str(), "m4");
    }

    /// The status line stops being news.
    #[test]
    fn the_status_line_lets_go_of_what_is_no_longer_news() {
        let (tx, _requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        messages
            .send(Msg::Status("half the fleet is on fire".to_owned()))
            .unwrap();
        app.drain();
        assert_eq!(app.status, "half the fleet is on fire");
        // Still true, perhaps, but no longer what just happened — and a
        // line that never expires is a line the eye stops reading.
        app.status_at = Instant::now()
            .checked_sub(STATUS_FOR + Duration::from_secs(1))
            .expect("the machine has been up longer than the status timeout");
        app.drain();
        assert!(app.status.is_empty());
    }

    #[test]
    fn unexpected_ack_response_retains_the_message_and_its_draft() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("fixture.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "missing acknowledgement request");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            // Darwin inherits the listener's O_NONBLOCK flag. The request
            // reader must wait for bytes using the bounded socket deadline.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&line).unwrap()["op"],
                "ack_inbox"
            );
            reader
                .get_mut()
                .write_all(b"{\"type\":\"messages\",\"messages\":[]}\n")
                .unwrap();
        });
        let id = MessageId::from("retained".to_owned());
        let error = run(
            &Client::isolated(socket),
            Cmd::DismissMessages(vec![id.clone()]),
            link::Watch::default().now(),
        )
        .err()
        .expect("unexpected success response must fail");
        server.join().unwrap();
        let (commands, _) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let mut envelope = agentdocker_core::Envelope::new(
            "peer",
            agentdocker_core::Destination::Agent("user".into()),
            "chat",
            serde_json::json!("message"),
            None,
            Utc::now(),
        );
        envelope.id = id.clone();
        app.inbox.push(envelope.clone());
        app.shell.answers.insert(id.clone(), "unfinished".into());
        app.dismissing.insert(id.clone());
        messages
            .send(Msg::MessagesDismissed(
                vec![id.clone()],
                Err(error.to_string()),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.inbox, vec![envelope]);
        assert_eq!(app.shell.answers[&id], "unfinished");
        assert!(app.dismissing.is_empty());
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn connector_setup_serializes_clicks_and_keeps_failure_visible() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let action = shell::Message::ConnectorEnable(ConnectorTunnel::Tailscale);
        let _ = app.update(action.clone());
        let _ = app.update(action);
        assert_eq!(app.connector_busy, Some(ConnectorTunnel::Tailscale));
        assert_eq!(
            requests
                .try_iter()
                .filter(|command| matches!(command, Cmd::ConnectorEnable(_)))
                .count(),
            1
        );
        messages
            .send(Msg::ConnectorEnabled(Err(
                "existing settings preserved".into()
            )))
            .unwrap();
        app.drain();
        assert_eq!(app.connector_busy, None);
        assert_eq!(
            app.connector_error.as_deref(),
            Some("existing settings preserved")
        );
        assert!(
            requests
                .try_iter()
                .any(|command| matches!(command, Cmd::Connector))
        );
        let _ = app.update(shell::Message::ConnectorEnable(
            ConnectorTunnel::Cloudflared,
        ));
        assert_eq!(app.connector_busy, Some(ConnectorTunnel::Cloudflared));
        app.rejected(
            Cmd::ConnectorEnable(ConnectorTunnel::Cloudflared),
            "queue full",
        );
        assert_eq!(app.connector_busy, None);
        assert_eq!(app.connector_error.as_deref(), Some("queue full"));
    }

    #[test]
    fn message_dismissal_waits_for_success_and_preserves_drafts_and_new_arrivals() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let first = agentdocker_core::Envelope::new(
            "peer",
            agentdocker_core::Destination::Agent("user".into()),
            "chat",
            serde_json::json!("first"),
            None,
            Utc::now(),
        );
        let second = agentdocker_core::Envelope::new(
            "peer",
            agentdocker_core::Destination::Agent("user".into()),
            "chat",
            serde_json::json!("second"),
            None,
            Utc::now(),
        );
        app.inbox.push(first.clone());
        let question = MessageId::from("pending-question".to_owned());
        app.shell
            .answers
            .insert(question.clone(), "unfinished answer".into());
        let _ = app.update(shell::Message::DismissInbox(vec![first.id.clone()]));
        let _ = app.update(shell::Message::DismissInbox(vec![first.id.clone()]));
        assert_eq!(
            requests
                .try_iter()
                .filter(|command| matches!(command, Cmd::DismissMessages(_)))
                .count(),
            1
        );
        assert_eq!(app.inbox.as_slice(), std::slice::from_ref(&first));
        messages
            .send(Msg::MessagesDismissed(
                vec![first.id.clone()],
                Err("inbox retained".into()),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.inbox.as_slice(), std::slice::from_ref(&first));
        assert!(!app.dismissing.contains(&first.id));
        assert_eq!(app.status, "inbox retained");
        let _ = app.update(shell::Message::DismissInbox(vec![first.id.clone()]));
        app.inbox.push(second.clone());
        messages
            .send(Msg::MessagesDismissed(vec![first.id.clone()], Ok(())))
            .unwrap();
        app.drain();
        assert_eq!(app.inbox, [second]);
        assert_eq!(app.shell.answers[&question], "unfinished answer");
        assert!(!app.dismissing.contains(&first.id));
    }

    #[test]
    fn bulk_dismissal_is_one_receipt_and_excludes_questions_and_unshown_messages() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let received: Vec<_> = (0..5)
            .map(|index| {
                agentdocker_core::Envelope::new(
                    "peer",
                    agentdocker_core::Destination::Agent("user".into()),
                    "chat",
                    serde_json::json!(index),
                    None,
                    Utc::now(),
                )
            })
            .collect();
        app.inbox = received[..4].to_vec();
        let question = received[3].id.clone();
        app.questions.push(Question {
            presentation: None,
            id: question.clone(),
            from: "peer".into(),
            to: agentdocker_core::Destination::Agent("user".into()),
            text: "Keep this question".into(),
            asked_at: Utc::now(),
            expires_at: Utc::now() + chrono::Duration::minutes(1),
            form: Default::default(),
            stale_since: None,
        });
        app.shell
            .answers
            .insert(question.clone(), "unfinished answer".into());
        let _ = app.update(shell::Message::DismissInbox(vec![
            received[1].id.clone(),
            received[2].id.clone(),
            received[1].id.clone(),
            question.clone(),
            MessageId::from("unknown".to_owned()),
        ]));
        let receipts: Vec<_> = requests
            .try_iter()
            .filter_map(|command| match command {
                Cmd::DismissMessages(ids) => Some(ids),
                _ => None,
            })
            .collect();
        assert_eq!(receipts.len(), 1);
        let ids = &receipts[0];
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&received[1].id) && ids.contains(&received[2].id));
        assert_eq!(app.inbox.len(), 4, "wait for the durable receipt");
        app.inbox.push(received[4].clone());
        messages
            .send(Msg::MessagesDismissed(ids.clone(), Ok(())))
            .unwrap();
        app.drain();
        assert_eq!(
            app.inbox,
            [
                received[0].clone(),
                received[3].clone(),
                received[4].clone()
            ]
        );
        assert_eq!(app.shell.answers[&question], "unfinished answer");
        assert!(app.dismissing.is_empty());
    }

    #[test]
    fn a_full_command_queue_preserves_drafts_and_releases_busy_controls() {
        let (commands, requests) = queue::channel();
        for _ in 0..queue::CAPACITY {
            commands.send(Cmd::Stop("fixture".into())).unwrap();
        }
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let id = MessageId::from("fixture-question".to_owned());
        app.shell.answers.insert(id.clone(), "draft".into());
        app.sending.insert(id.clone());
        app.send(Cmd::Answer(id.clone(), "draft".into()));
        assert_eq!(app.shell.answers[&id], "draft");
        assert!(!app.sending.contains(&id));
        assert!(app.status.contains("queue is full"));
        app.dismissing.insert(id.clone());
        let second = MessageId::from("second-message".to_owned());
        app.dismissing.insert(second.clone());
        app.send(Cmd::DismissMessages(vec![id.clone(), second]));
        assert!(app.dismissing.is_empty());
        assert!(app.status.contains("queue is full"));
        app.setup_busy = true;
        app.send(Cmd::Setup(vec!["--health".into()]));
        assert!(!app.setup_busy);
        app.console_running = 1;
        app.send(Cmd::Console("ps".into(), None));
        assert_eq!(app.console_running, 0);
        assert!(app.console_output.contains("queue is full"));
        app.drain();
        assert!(app.status.contains("queue is full"));
        app.send(Cmd::Agents); // Rejected refresh must release its coalescing key.
        assert_eq!(requests.try_iter().count(), queue::CAPACITY);
        app.send(Cmd::Agents);
        assert!(matches!(requests.try_iter().next(), Some(Cmd::Agents)));
    }

    #[test]
    fn a_closed_command_worker_does_not_leave_an_answer_in_flight() {
        let (commands, requests) = queue::channel();
        drop(requests);
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let id = MessageId::from("fixture-question".to_owned());
        app.shell.answers.insert(id.clone(), "draft".into());
        app.sending.insert(id.clone());
        app.send(Cmd::Answer(id.clone(), "draft".into()));
        assert_eq!(app.shell.answers[&id], "draft");
        assert!(!app.sending.contains(&id));
        assert!(app.status.contains("worker stopped"));
    }

    #[test]
    fn command_recall_keeps_complete_recent_commands_with_count_and_byte_limits() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        for number in 0..150 {
            app.remember_console_command(&format!("fixture {number}"));
        }
        assert_eq!(app.console_history.len(), CONSOLE_HISTORY_COMMANDS);
        app.recall(true);
        assert_eq!(app.console_input, "fixture 149");
        for _ in 0..150 {
            app.recall(true);
        }
        assert_eq!(app.console_input, "fixture 50");
        app.remember_console_command(&"x".repeat(CONSOLE_HISTORY_BYTES + 1));
        app.recall(true);
        assert_eq!(
            app.console_input, "fixture 149",
            "oversized commands are never recalled in truncated form"
        );
        let mut latest = String::new();
        for number in 0..100 {
            latest = format!("{} {number}", "é".repeat(1000));
            app.remember_console_command(&latest);
        }
        assert!(
            app.console_history.iter().map(String::len).sum::<usize>() <= CONSOLE_HISTORY_BYTES
        );
        app.recall(true);
        assert_eq!(app.console_input, latest);
    }

    #[test]
    fn event_burst_coalesces_refresh_work_while_the_daemon_is_busy() {
        let (tx, requests) = queue::channel();
        let (_messages, results) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, results);
        for _ in 0..10_000 {
            app.on_event(Event::new(
                EventKind::AgentRemoved {
                    agent: "fixture".into(),
                },
                Utc::now(),
            ));
        }
        let pending: Vec<_> = requests.try_iter().collect();
        assert_eq!(
            pending.len(),
            1,
            "one snapshot covers a burst of changes while queued"
        );
        assert!(matches!(pending[0], Cmd::Agents));
        app.on_event(Event::new(
            EventKind::AgentRemoved {
                agent: "fixture".into(),
            },
            Utc::now(),
        ));
        assert_eq!(
            requests.try_iter().count(),
            1,
            "a change after dispatch still refreshes"
        );
    }

    #[test]
    fn journal_and_inbox_refreshes_coalesce_without_losing_other_projects() {
        let (commands, requests) = queue::channel();
        for _ in 0..10_000 {
            commands
                .send(Cmd::Journal("project-a".into(), "project-a".into()))
                .unwrap();
            commands
                .send(Cmd::Journal("project-b".into(), "project-b".into()))
                .unwrap();
            commands.send(Cmd::Inbox).unwrap();
        }
        let pending: Vec<_> = requests.try_iter().collect();
        assert_eq!(pending.len(), 3);
        assert!(matches!(&pending[0], Cmd::Journal(project, _) if project == "project-a"));
        assert!(matches!(&pending[1], Cmd::Journal(project, _) if project == "project-b"));
        assert!(matches!(&pending[2], Cmd::Inbox));
        commands
            .send(Cmd::Journal("project-a".into(), "project-a".into()))
            .unwrap();
        commands.send(Cmd::Inbox).unwrap();
        assert_eq!(requests.try_iter().count(), 2);
    }

    fn journal_entry(seq: u64) -> JournalEntry {
        serde_json::from_value(serde_json::json!({
            "project":"fixture-project", "seq":seq, "at":Utc::now(),
            "agent_name":"fixture", "kind":"note", "summary":format!("entry {seq}"),
            "summary_source":"explicit"
        }))
        .unwrap()
    }

    #[test]
    fn history_live_journal_is_bounded_and_late_snapshot_keeps_newer_entries() {
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.journal_project = Some("fixture-project".into());
        for seq in 1..=1000 {
            app.on_event(Event::new(
                EventKind::JournalAppended {
                    entry: journal_entry(seq),
                },
                Utc::now(),
            ));
        }
        assert_eq!(
            app.journal.len(),
            200,
            "live updates must respect the snapshot window"
        );
        assert_eq!(app.journal.first().unwrap().seq, 801);
        // The RPC snapshot can have been read before the most recent events.
        messages
            .send(Msg::Journal(
                "fixture-project".into(),
                Some(900),
                (701..=900).map(journal_entry).collect(),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.journal.first().unwrap().seq, 801);
        assert_eq!(app.journal.last().unwrap().seq, 1000);
        assert_eq!(app.journal.len(), 200);
    }

    #[test]
    fn history_late_journal_snapshot_does_not_replace_newer_live_entries() {
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.journal_project = Some("fixture-project".into());
        app.journal = (801..=1000).map(journal_entry).collect();
        messages
            .send(Msg::Journal(
                "fixture-project".into(),
                Some(900),
                (701..=900).map(journal_entry).collect(),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.journal.last().unwrap().seq, 1000);
        assert_eq!(app.journal.len(), 200);
    }

    #[test]
    fn history_empty_snapshot_respects_pruning_and_legacy_responses() {
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.journal_project = Some("fixture-project".into());
        app.journal = (801..=1001).map(journal_entry).collect();
        messages
            .send(Msg::Journal("fixture-project".into(), Some(1000), vec![]))
            .unwrap();
        app.drain();
        assert_eq!(
            app.journal
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            [1001]
        );
        messages
            .send(Msg::Journal("fixture-project".into(), None, vec![]))
            .unwrap();
        app.drain();
        assert!(
            app.journal.is_empty(),
            "do not invent a head for an older daemon"
        );
    }

    #[test]
    fn history_console_keeps_a_bounded_utf8_tail_across_large_and_repeated_replies() {
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        messages
            .send(Msg::Console(format!("{}\nLATEST", "🐋".repeat(200_000))))
            .unwrap();
        app.drain();
        assert!(app.console_output.len() <= 256 * 1024);
        assert!(
            app.console_output.capacity() <= 512 * 1024,
            "trimming must also bound retained allocation"
        );
        assert!(app.console_output.ends_with("\nLATEST\n"));
        for _ in 0..20 {
            messages.send(Msg::Console("é".repeat(20_000))).unwrap();
            app.drain();
        }
        assert!(app.console_output.len() <= 256 * 1024);
        assert!(app.console_output.capacity() <= 512 * 1024);
        assert!(app.console_output.ends_with("é\n"));
    }

    #[cfg(unix)]
    fn command_with_replies(
        cmd: Cmd,
        replies: Vec<(serde_json::Value, Option<serde_json::Value>)>,
    ) -> Vec<Msg> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("fixture.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            for (expected, reply) in replies {
                let deadline = Instant::now() + Duration::from_secs(3);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "missing expected fixture request"
                            );
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture accept failed: {error}"),
                    }
                };
                // Darwin inherits O_NONBLOCK from the listener. The accept
                // loop is polled, but this fixture's request reader uses the
                // socket deadlines below and must wait for the request bytes.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                for (key, value) in expected.as_object().unwrap() {
                    assert_eq!(request[key], *value);
                }
                if let Some(reply) = reply {
                    serde_json::to_writer(reader.get_mut(), &reply).unwrap();
                    reader.get_mut().write_all(b"\n").unwrap();
                }
            }
            listener
        });
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let worker = spawn_worker(
            Arc::new(Client::isolated(socket)),
            requests,
            messages,
            Wake::default(),
            Default::default(),
            link::Watch::default(),
        );
        commands.send(cmd).unwrap();
        drop(commands);
        worker.join().unwrap();
        let listener = server.join().unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "worker sent an unexpected extra request after the planned replies"
        );
        results.try_iter().collect()
    }

    /// A restart read through the real worker: an answer; an older
    /// daemon's refusal, which is unknown and leaves the connection up; and
    /// a socket that closes without an answer, which brings no Connected,
    /// a Disconnected, and no restart answer, so the app has no read left
    /// in flight once it is told of the loss.
    #[cfg(unix)]
    #[test]
    fn a_restart_read_tells_a_refusal_from_a_lost_connection() {
        use serde_json::json;
        let request = json!({"op": "restarts"});
        let answered = command_with_replies(
            Cmd::Restarts(3),
            vec![(
                request.clone(),
                Some(json!({"type": "restarts", "outlooks": {}})),
            )],
        );
        assert!(
            answered
                .iter()
                .any(|m| matches!(m, Msg::Restarts(3, Some(o)) if o.is_empty()))
        );
        let refused = command_with_replies(
            Cmd::Restarts(4),
            vec![(
                request.clone(),
                Some(json!({"type": "error", "code": "invalid",
                    "message": "malformed request: unknown variant `restarts`"})),
            )],
        );
        assert!(refused.iter().any(|m| matches!(m, Msg::Restarts(4, None))));
        assert!(
            !refused.iter().any(|m| matches!(m, Msg::Disconnected(..))),
            "a refusal is an answer, not a lost connection"
        );
        let lost = command_with_replies(Cmd::Restarts(5), vec![(request, None)]);
        assert!(
            !lost.iter().any(|m| matches!(m, Msg::Connected(_))),
            "no daemon answered"
        );
        assert!(!lost.iter().any(|m| matches!(m, Msg::Restarts(..))));
        let disconnected = lost
            .into_iter()
            .find(|m| matches!(m, Msg::Disconnected(..)))
            .expect("the loss is said");
        // The app, told of it, waits on no restart read.
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        app.invalidate_restarts(None);
        assert!(app.restarts_in_flight.is_some());
        let Msg::Disconnected(_, reason) = disconnected else {
            unreachable!()
        };
        messages
            .send(Msg::Disconnected(link::Report::Stream, reason))
            .unwrap();
        app.drain();
        assert_eq!(app.restarts_in_flight, None);
        assert!(!app.restarts_owed);
    }

    /// A palette read through the real client: roles, an older daemon
    /// that cannot read the request (no roles there), and any other error
    /// (asked again later).
    #[cfg(unix)]
    #[test]
    fn a_palette_read_tells_an_older_daemon_from_a_failed_read() {
        use serde_json::json;
        let read = |reply: serde_json::Value| {
            command_with_replies(
                Cmd::Palette("/work/a".into()),
                vec![(
                    json!({"op":"role_catalog", "project":"/work/a"}),
                    Some(reply),
                )],
            )
            .into_iter()
            .find_map(|message| match message {
                Msg::Palette(project, read) => Some((project, read)),
                _ => None,
            })
            .expect("a palette answer")
        };
        assert_eq!(
            read(json!({"type":"role_catalog", "roles":[]})),
            ("/work/a".to_owned(), PaletteRead::Roles(Vec::new()))
        );
        assert_eq!(
            read(json!({"type":"error", "code":"invalid",
                "message":"malformed request: unknown variant `role_catalog`"})),
            ("/work/a".to_owned(), PaletteRead::Unsupported)
        );
        assert_eq!(
            read(
                json!({"type":"error", "code":"storage_unavailable", "message":"roles could not be read"})
            ),
            ("/work/a".to_owned(), PaletteRead::Failed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_answer_preserves_draft_and_reports_a_working_connection() {
        use serde_json::json;
        let id = MessageId::from("fixture-question".to_owned());
        let replies = command_with_replies(
            Cmd::Answer(id.clone(), "draft".into()),
            vec![(
                json!({"op":"answer", "message":id, "text":"draft"}),
                Some(json!({"type":"error", "code":"not_found", "message":"question expired"})),
            )],
        );
        assert!(
            replies
                .iter()
                .any(|message| matches!(message, Msg::Connected(_)))
        );
        assert!(
            !replies
                .iter()
                .any(|message| matches!(message, Msg::Disconnected(..)))
        );
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.shell.answers.insert(id.clone(), "draft".into());
        app.sending.insert(id.clone());
        for message in replies {
            messages.send(message).unwrap();
        }
        app.drain();
        assert_eq!(app.shell.answers[&id], "draft");
        assert!(!app.sending.contains(&id));
        assert!(app.link.is_up());
        assert!(app.status.contains("question expired"));
    }

    /// A denial note the daemon refused was certainly not sent; one whose
    /// answer never came may have been.
    #[cfg(unix)]
    #[test]
    fn a_denial_note_tells_a_refusal_from_a_lost_answer() {
        use serde_json::json;
        let question = MessageId::from("fixture-question".to_owned());
        for (reply, certain) in [
            (
                Some(json!({"type":"error", "code":"paused", "message":"the project is paused"})),
                true,
            ),
            (None, false),
        ] {
            let replies = command_with_replies(
                Cmd::DenyNote(question.clone(), "asker".into(), "Denied: why".into()),
                vec![(json!({"op":"send", "to":"asker"}), reply)],
            );
            let failure = replies.iter().find_map(|message| match message {
                Msg::DenyNoteSent(id, Err(failure)) if *id == question => Some(failure),
                _ => None,
            });
            assert_eq!(failure.map(|f| f.certain), Some(certain));
        }
    }

    #[cfg(unix)]
    #[test]
    fn bulk_adoption_preserves_partial_progress_and_distinguishes_remote_failure() {
        use serde_json::json;
        for reply in [
            None,
            Some(json!({"type":"error", "code":"not_found", "message":"process exited"})),
        ] {
            let transport_failed = reply.is_none();
            let messages = command_with_replies(
                Cmd::AdoptAll,
                vec![
                    (
                        json!({"op":"discover"}),
                        Some(json!({"type":"processes", "processes": [
                            {"pid":101,"ppid":1,"runtime":"codex","command":"fixture"},
                            {"pid":102,"ppid":1,"runtime":"codex","command":"fixture"},
                            {"pid":103,"ppid":1,"runtime":"codex","command":"fixture"}
                        ]})),
                    ),
                    (json!({"op":"adopt", "pid":101}), Some(json!({"type":"ok"}))),
                    (json!({"op":"adopt", "pid":102}), reply),
                ],
            );
            assert_eq!(
                messages
                    .iter()
                    .any(|message| matches!(message, Msg::Disconnected(..))),
                transport_failed
            );
            assert_eq!(
                messages
                    .iter()
                    .any(|message| matches!(message, Msg::Connected(_))),
                !transport_failed
            );
            assert!(messages.iter().any(|message| match message {
                Msg::Status(text) | Msg::Disconnected(_, text) =>
                    text.contains("Connected 1 session before one could not be connected"),
                _ => false,
            }));
        }
    }

    #[cfg(unix)]
    #[test]
    fn session_log_reads_a_bounded_snapshot_from_a_real_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        for lines in [vec![], vec!["log line".to_owned(), "日本語".to_owned()]] {
            let temporary = tempfile::tempdir().unwrap();
            let socket = temporary.path().join("log.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let expected = lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(
                    matches!(serde_json::from_str::<Request>(&request).unwrap(), Request::Logs { agent, follow: false, tail: 100 } if agent == "owned-agent")
                );
                for line in lines {
                    let bytes = serde_json::to_vec(&Response::Log { line }).unwrap();
                    if let Some(index) = bytes.iter().position(|byte| *byte >= 128) {
                        // Deliberately split a UTF-8 character across a read timeout.
                        reader.get_mut().write_all(&bytes[..=index]).unwrap();
                        std::thread::sleep(Duration::from_millis(150));
                        reader.get_mut().write_all(&bytes[index + 1..]).unwrap();
                    } else {
                        reader.get_mut().write_all(&bytes).unwrap();
                    }
                    reader.get_mut().write_all(b"\n").unwrap();
                }
                reader.get_mut().write_all(b"{\"type\":\"end\"}\n").unwrap();
            });
            let result = read_session_log(&Client::isolated(socket), "owned-agent");
            server.join().unwrap();
            assert_eq!(result.unwrap(), expected);
        }
    }

    #[test]
    fn delivery_review_preserves_drafts_and_ignores_another_sessions_log() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        let now = Utc::now();
        let mut agent = AgentRecord::new(agentdocker_core::AgentSpec::default(), true, now);
        agent.process_started_at = Some(now);
        agent.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: now,
            paused: true,
            pause_reason: Some("Retained input requires review".into()),
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        let id = agent.id.to_string();
        app.agents.push(agent.clone());
        app.shell.selected = Some(id.clone());
        app.shell.session_message = true;
        app.shell
            .session_drafts
            .entry(id.clone())
            .or_default()
            .draft
            .text = "unfinished message".into();
        let _ = app.update(Message::ReviewDelivery);
        assert!(app.shell.review_delivery);
        assert!(!app.shell.session_details);
        assert!(
            matches!(requests.try_iter().next(), Some(Cmd::SessionLog(target, _)) if target == id)
        );
        messages
            .send(Msg::Activity(vec![AgentActivity {
                held_cards: vec![],
                agent: agent.id.clone(),
                name: agent.spec.name.clone(),
                project: None,
                activity: Activity::Finished,
                queued_inputs: Some(2),
                awaiting_receipt: None,
                state: None,
                status: None,
                waiting_for: None,
                evidence: None,
                tool: None,
            }]))
            .unwrap();
        messages
            .send(Msg::SessionLog(
                id.clone(),
                app.session_log.latest(),
                Ok("input retained".into()),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.queued_inputs[&id], 2);
        assert_eq!(
            app.session_log.of(id.as_str()).value().map(String::as_str),
            Some("input retained")
        );
        assert_eq!(
            app.shell.session_drafts[&id].draft.text,
            "unfinished message"
        );
        assert!(app.shell.session_message);
        app.shell.selected = Some("another-session".into());
        messages
            .send(Msg::SessionLog(
                id.clone(),
                app.session_log.latest(),
                Ok("late reply".into()),
            ))
            .unwrap();
        app.drain();
        assert_eq!(
            app.session_log.of(id.as_str()).value().map(String::as_str),
            Some("input retained")
        );
        assert_eq!(
            app.shell.session_drafts[&id].draft.text,
            "unfinished message"
        );
        // Old daemons omit counts; do not retain a stale zero/nonzero snapshot.
        messages
            .send(Msg::Activity(vec![AgentActivity {
                held_cards: vec![],
                agent: agent.id,
                name: agent.spec.name,
                project: None,
                activity: Activity::Unknown,
                queued_inputs: None,
                awaiting_receipt: None,
                state: None,
                status: None,
                waiting_for: None,
                evidence: None,
                tool: None,
            }]))
            .unwrap();
        app.drain();
        assert!(!app.queued_inputs.contains_key(&id));
    }

    #[cfg(unix)]
    #[test]
    fn direct_messages_use_the_common_send_request_and_never_retry_lost_receipts() {
        use serde_json::json;
        for reply in [
            Some(json!({"type":"sent", "message":"queue-receipt", "subscribers":0})),
            Some(json!({"type":"error", "code":"not_found", "message":"agent exited"})),
            None,
        ] {
            let accepted = reply.as_ref().is_some_and(|value| value["type"] == "sent");
            let messages = command_with_replies(
                Cmd::SessionSend("recipient".into(), "input".into()),
                vec![(
                    json!({"op":"send", "from":agentdocker_core::HUMAN, "to":"recipient", "kind":"message", "payload":"input"}),
                    reply,
                )],
            );
            assert!(messages.iter().any(|message| matches!(message,
                Msg::SessionSent(id, result) if id == "recipient" && result.is_ok() == accepted)));
        }
    }

    fn disconnected_command(cmd: Cmd) -> Vec<Msg> {
        let temp = tempfile::tempdir().unwrap();
        let client = Arc::new(Client::isolated(temp.path().join("missing.sock")));
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let worker = spawn_worker(
            client,
            requests,
            messages,
            Wake::default(),
            Default::default(),
            link::Watch::default(),
        );
        commands.send(cmd).unwrap();
        drop(commands);
        worker.join().unwrap();
        let messages: Vec<_> = results.try_iter().collect();
        assert!(
            messages.iter().any(|m| matches!(m, Msg::Disconnected(..))),
            "failed command must report disconnection"
        );
        assert!(
            !messages.iter().any(|m| matches!(m, Msg::Connected(_))),
            "failed command must not report connectivity"
        );
        messages
    }

    #[test]
    fn pause_transport_failure_keeps_the_reason_and_reports_disconnection() {
        for action in [PauseAction::Pause, PauseAction::Resume] {
            let request = PauseRequest {
                id: MessageId::generate(),
                project: "/fixture/a".into(),
                action,
            };
            let command = match action {
                PauseAction::Pause => Cmd::Pause {
                    request: request.clone(),
                    reason: "saved reason".into(),
                },
                PauseAction::Resume => Cmd::ResumeProject(request.clone()),
            };
            let result = disconnected_command(command);
            let (commands, _requests) = queue::channel();
            let (messages, results) = sync_channel(MESSAGE_CAPACITY);
            let mut app = App::bare(commands, results);
            app.pause_states.insert(
                request.project.clone(),
                PauseControl {
                    draft: Some("saved reason".into()),
                    pending: Some(request.clone()),
                    error: None,
                },
            );
            for message in result {
                messages.send(message).unwrap();
            }
            app.drain();
            let control = &app.pause_states[&request.project];
            assert_eq!(control.draft.as_deref(), Some("saved reason"));
            assert!(control.pending.is_none());
            assert!(control.error.as_ref().unwrap().contains("not confirmed"));
            assert!(!app.link.is_up());
        }
    }

    #[test]
    fn failed_answer_reports_transport_failure_and_keeps_the_draft() {
        let id = MessageId::from("owned-question".to_owned());
        let result = disconnected_command(Cmd::Answer(id.clone(), "draft answer".into()));
        let (commands, _) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.shell.answers.insert(id.clone(), "draft answer".into());
        app.sending.insert(id.clone());
        for message in result {
            messages.send(message).unwrap();
        }
        app.drain();
        assert_eq!(app.shell.answers[&id], "draft answer");
        assert!(!app.sending.contains(&id));
        assert!(!app.link.is_up());
    }

    #[test]
    fn failed_adoption_reports_transport_failure() {
        disconnected_command(Cmd::Adopt(123));
    }

    #[test]
    fn failed_stop_reports_transport_failure() {
        disconnected_command(Cmd::Stop("owned-fixture".into()));
    }

    #[cfg(unix)]
    #[test]
    fn temporary_review_failures_remain_visible_except_for_older_daemons() {
        use serde_json::json;
        for code in ["invalid", "forbidden", "unavailable", "internal"] {
            let messages = command_with_replies(
                Cmd::SecretReviews,
                vec![(
                    json!({"op":"secret_reviews", "recipient":agentdocker_core::HUMAN}),
                    Some(json!({"type":"error", "code":code, "message":"review lookup refused"})),
                )],
            );
            if code == "invalid" {
                assert!(
                    messages
                        .iter()
                        .any(|m| matches!(m, Msg::SecretReviews(v) if v.is_empty()))
                );
            } else {
                assert!(
                    messages.iter().any(
                        |m| matches!(m, Msg::Status(s) if s.contains("review lookup refused"))
                    )
                );
                assert!(!messages.iter().any(|m| matches!(m, Msg::SecretReviews(_))));
            }
            assert!(!messages.iter().any(|m| matches!(m, Msg::Disconnected(..))));
        }
        let messages = command_with_replies(
            Cmd::SecretReviews,
            vec![(
                json!({"op":"secret_reviews"}),
                Some(json!({"type":"secret_reviews", "reviews":[]})),
            )],
        );
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, Msg::SecretReviews(v) if v.is_empty()))
        );
    }

    #[test]
    fn failed_inventory_preserves_previous_rows_and_daemon_connection() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        let rows: Vec<RuntimeInfo> = serde_json::from_value(serde_json::json!([{
            "name":"codex", "vendor":"OpenAI", "label":"Codex",
            "cli":"/fixture/codex", "version":"fixture", "apps":[],
            "config_dir":null, "mcp":"missing", "hooks":"unsupported"
        }]))
        .unwrap();
        messages.send(Msg::Runtimes(rows)).unwrap();
        app.drain();
        messages
            .send(failure_message(
                RemoteError {
                    code: agentdocker_core::ErrorCode::Unavailable,
                    message: "launcher cannot be read".into(),
                }
                .into(),
                app.link.connection(),
            ))
            .unwrap();
        app.drain();
        assert!(app.link.is_up());
        assert_eq!(app.runtimes.len(), 1);
        assert_eq!(app.runtimes[0].name, "codex");
        assert!(app.status.contains("launcher cannot be read"));
        assert_eq!(requests.try_iter().count(), 0);
        // The daemon answering with an error is a status; anything else
        // on that path is the socket. There is no third case any more:
        // the commands that shell out never reach `failure_message`,
        // because `spawn_worker` takes them off the daemon's thread
        // before it runs them.
        assert!(matches!(
            failure_message(anyhow::anyhow!("socket closed"), app.link.connection()),
            Msg::Disconnected(link::Report::Call(asked), _) if asked == app.link.connection()
        ));
        assert!(matches!(
            failure_message(
                RemoteError {
                    code: agentdocker_core::ErrorCode::Unavailable,
                    message: "the daemon said no".into(),
                }
                .into(),
                app.link.connection(),
            ),
            Msg::Status(_)
        ));
    }

    #[test]
    fn bounded_shell_lanes_keep_order_without_blocking_each_other() {
        let (tx, rx) = sync_channel(MESSAGE_CAPACITY);
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (started, running) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        let mut first = true;
        let (slow, slow_worker) = lane(
            tx.clone(),
            Wake::default(),
            cancelled.clone(),
            move |line: String| {
                if first {
                    first = false;
                    started.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Msg::Console(line)
            },
        );
        let (quick, quick_worker) = lane(tx, Wake::default(), cancelled, Msg::Status);
        slow.try_send("first".into()).unwrap();
        running.recv_timeout(Duration::from_secs(3)).unwrap();
        for index in 0..SHELL_QUEUE_CAPACITY {
            assert!(submit(&slow, format!("queued {index}"), Msg::Console).is_none());
        }
        assert!(
            matches!(submit(&slow, "overflow".into(), Msg::Console), Some(Msg::Console(text)) if text.contains("queue is full"))
        );
        // The first worker remains gated, with a full queue, while another
        // completes. No wall-clock race or sleep is used to establish order.
        quick.try_send("meanwhile".into()).unwrap();
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), Msg::Status(text) if text == "meanwhile")
        );
        release.send(()).unwrap();
        for expected in std::iter::once("first".to_owned())
            .chain((0..SHELL_QUEUE_CAPACITY).map(|index| format!("queued {index}")))
        {
            assert!(
                matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), Msg::Console(text) if text == expected)
            );
        }
        drop((slow, quick));
        slow_worker.join().unwrap();
        quick_worker.join().unwrap();
    }

    #[test]
    fn closing_shell_workers_discards_pending_jobs_and_joins() {
        let (tx, rx) = sync_channel(MESSAGE_CAPACITY);
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let app = App::bare(commands, results);
        let cancelled = app.worker_stop.clone();
        let (started, running) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        let (jobs, worker) = lane(
            tx,
            Wake::default(),
            cancelled.clone(),
            move |line: String| {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
                Msg::Console(line)
            },
        );
        jobs.try_send("in flight".into()).unwrap();
        running.recv_timeout(Duration::from_secs(3)).unwrap();
        jobs.try_send("must not execute".into()).unwrap();
        drop(app);
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
        drop(jobs);
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(matches!(rx.recv().unwrap(), Msg::Console(text) if text == "in flight"));
        assert!(rx.recv().is_err());
        assert!(running.try_recv().is_err());
    }

    #[test]
    fn oversized_command_rejection_preserves_drafts_and_console_state() {
        let (commands, requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let id = MessageId::from("owned-question".to_owned());
        let answer = "x".repeat(queue::COMMAND_BYTES + 1);
        app.shell.answers.insert(id.clone(), answer.clone());
        app.sending.insert(id.clone());
        app.send(Cmd::Answer(id.clone(), answer.clone()));
        assert_eq!(app.shell.answers[&id], answer);
        assert!(!app.sending.contains(&id));
        app.console_running = 1;
        app.send(Cmd::Console(answer, None));
        assert_eq!(app.console_running, 0);
        assert!(app.console_output.contains("64 KiB"));
        app.setup_busy = true;
        app.send(Cmd::Setup(vec!["x".repeat(queue::COMMAND_BYTES)]));
        assert!(!app.setup_busy);
        assert_eq!(requests.try_iter().count(), 0);
        app.send(Cmd::Agents);
        assert!(matches!(requests.try_iter().next(), Some(Cmd::Agents)));
    }

    /// Where the person's newest messages in the open conversation stand
    /// is asked on each refresh, for five at most; one whose every
    /// recipient answered is not asked again, and leaving the conversation
    /// lets its answers go.
    #[test]
    fn the_persons_newest_messages_are_followed_until_settled() {
        use agentdocker_core::delivery::{Recipient, State};
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let room = "everyone:project".to_owned();
        app.shell.conversation = Some(room.clone());
        let archived = |seq: u64| {
            let from = if seq.is_multiple_of(4) {
                "agent-a"
            } else {
                agentdocker_core::HUMAN
            };
            agentdocker_core::ArchivedMessage {
                seq,
                conversation: agentdocker_core::ConversationId::from(room.clone()),
                envelope: {
                    let mut envelope = agentdocker_core::Envelope::new(
                        from,
                        agentdocker_core::Destination::Broadcast,
                        "chat",
                        serde_json::json!({ "text": format!("{seq}") }),
                        None,
                        Utc::now(),
                    );
                    envelope.id = MessageId::from(format!("m{seq}"));
                    envelope
                },
                replies: 0,
            }
        };
        messages
            .send(Msg::History(
                room.clone(),
                app.history_epoch,
                (1..=8).map(archived).collect(),
            ))
            .unwrap();
        app.drain();
        let _: Vec<_> = requests.try_iter().collect();
        let asked = |app: &mut App| {
            app.request_deliveries();
            requests
                .try_iter()
                .filter_map(|cmd| match cmd {
                    Cmd::Delivery(message) => Some(message.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(asked(&mut app), ["m7", "m6", "m5", "m3", "m2"]);

        let recipient = |state| Recipient {
            agent: agentdocker_core::AgentId::from("agent-a"),
            name: Some("agent-a".into()),
            runtime: None,
            queued_at: Utc::now(),
            offered_at: None,
            received_at: None,
            taken_at: None,
            reply: None,
            state,
        };
        for (message, state) in [("m7", State::Answered), ("m6", State::WaitingForPrompt)] {
            messages
                .send(Msg::Delivery(
                    MessageId::from(message.to_owned()),
                    Ok(vec![recipient(state)]),
                ))
                .unwrap();
        }
        app.drain();
        assert_eq!(
            asked(&mut app),
            ["m6", "m5", "m3", "m2"],
            "an answered message is not asked again"
        );
        assert_eq!(app.deliveries.len(), 2);

        app.shell.conversation = None;
        assert!(asked(&mut app).is_empty());
        assert!(app.deliveries.is_empty(), "what is off view is let go");
    }

    /// A notification's message on the Messages screen is scrolled to
    /// once its page is here: on the newest page at once; older, the
    /// pages before are asked for one at a time until it is, and then;
    /// and past the bound the person is told and nothing more is asked.
    #[test]
    fn a_notification_pages_back_to_its_archived_message_and_then_reveals_it() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        app.with_conversations(true);
        app.screen = Screen::Questions;
        let room = "channel:abc".to_owned();
        app.shell.conversation = Some(room.clone());
        let archived = |seq: u64| agentdocker_core::ArchivedMessage {
            seq,
            conversation: agentdocker_core::ConversationId::from(room.clone()),
            envelope: {
                let mut envelope = agentdocker_core::Envelope::new(
                    "a",
                    agentdocker_core::Destination::Broadcast,
                    "chat",
                    serde_json::json!({ "text": format!("{seq}") }),
                    None,
                    Utc::now(),
                );
                envelope.id = MessageId::from(format!("m{seq}"));
                envelope
            },
            replies: 0,
        };
        let page = |from: u64| {
            (from..from + HISTORY_PAGE as u64)
                .map(archived)
                .collect::<Vec<_>>()
        };
        // The newest page has it: revealed on the next tick, nothing asked.
        let seek = |message: &str| Seek {
            conversation: room.clone(),
            message: MessageId::from(message.to_owned()),
            pages: 0,
            before: None,
            refresh_pending: false,
        };
        app.shell.route.start_seek(seek("m950"));
        messages
            .send(Msg::History(room.clone(), app.history_epoch, page(801)))
            .unwrap();
        app.drain();
        assert_eq!(
            app.shell.route.take_scroll().map(|id| id.to_string()),
            Some("m950".into())
        );
        assert!(app.shell.route.seek().is_none());
        assert!(
            !requests
                .try_iter()
                .any(|c| matches!(c, Cmd::HistoryBefore(..)))
        );
        // Older: the page before is asked for, once per page, until found.
        app.shell.route.start_seek(seek("m700"));
        app.seek_archived(&room);
        assert!(matches!(
            requests.try_iter().next(),
            Some(Cmd::HistoryBefore(c, 801, _)) if c == room
        ));
        assert_eq!(app.shell.route.seek().map(|r| r.pages), Some(1));
        // A refresh of the newest page while the earlier one is on its
        // way asks for nothing more and spends no page.
        messages
            .send(Msg::History(room.clone(), app.history_epoch, page(801)))
            .unwrap();
        app.drain();
        assert_eq!(
            requests.try_iter().count(),
            0,
            "no second ask for the same page"
        );
        assert_eq!(app.shell.route.seek().map(|r| r.pages), Some(1));
        messages
            .send(Msg::HistoryEarlier(
                room.clone(),
                app.history_epoch,
                page(601),
            ))
            .unwrap();
        app.drain();
        assert_eq!(
            app.shell.route.take_scroll().map(|id| id.to_string()),
            Some("m700".into())
        );
        assert!(app.shell.route.seek().is_none());
        // A message that is nowhere: the pages before are asked for until
        // the archive's first page says there is no more, then the person
        // is told and nothing more is asked.
        app.shell.route.start_seek(seek("m0"));
        app.seek_archived(&room);
        let mut asked = 0;
        for from in [401u64, 201, 1] {
            let before: Vec<_> = requests.try_iter().collect();
            assert!(
                before
                    .iter()
                    .any(|c| matches!(c, Cmd::HistoryBefore(c, _, _) if *c == room)),
                "asked for the page before, round {asked}: {before:?}"
            );
            asked += 1;
            let earlier = if from == 1 {
                page(1)[..HISTORY_PAGE - 1].to_vec()
            } else {
                page(from)
            };
            messages
                .send(Msg::HistoryEarlier(
                    room.clone(),
                    app.history_epoch,
                    earlier,
                ))
                .unwrap();
            app.drain();
        }
        assert!(
            app.shell.route.seek().is_none(),
            "given up at the archive's start"
        );
        assert!(app.shell.route.scroll().is_none());
        assert!(
            app.status
                .contains("no longer in this conversation's archive"),
            "{}",
            app.status
        );
        assert!(
            !requests
                .try_iter()
                .any(|c| matches!(c, Cmd::HistoryBefore(..)))
        );
        assert!(asked <= App::REVEAL_PAGES);
    }

    /// A cached complete page and replies queued before the click cannot
    /// declare a new notification missing. Only the fresh request can finish it.
    #[test]
    fn a_notification_waits_for_fresh_history_before_using_a_cached_archive() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let room = "channel:abc".to_owned();
        app.shell.conversation = Some(room.clone());
        app.history.insert(room.clone(), Vec::new());
        app.history_complete.insert(room.clone());
        let envelope = agentdocker_core::Envelope::new(
            "a",
            agentdocker_core::Destination::Broadcast,
            "chat",
            serde_json::json!({"text": "new since the cached page"}),
            None,
            Utc::now(),
        );
        let target = envelope.id.clone();
        let old_epoch = app.history_epoch;
        app.start_archive_reveal(room.clone(), target.clone());
        assert!(
            matches!(requests.try_iter().next(), Some(Cmd::History(c, epoch))
            if c == room && epoch == app.history_epoch && epoch != old_epoch)
        );
        app.seek_archived(&room);
        assert!(app.shell.route.seek().unwrap().refresh_pending);
        messages
            .send(Msg::History(room.clone(), old_epoch, Vec::new()))
            .unwrap();
        messages
            .send(Msg::HistoryEarlier(room.clone(), old_epoch, Vec::new()))
            .unwrap();
        app.drain();
        assert!(app.shell.route.seek().unwrap().refresh_pending);
        assert!(app.status.is_empty());
        assert!(app.shell.route.scroll().is_none());
        messages
            .send(Msg::History(
                room.clone(),
                app.history_epoch,
                vec![agentdocker_core::ArchivedMessage {
                    seq: 1,
                    conversation: agentdocker_core::ConversationId::from(room),
                    envelope,
                    replies: 0,
                }],
            ))
            .unwrap();
        app.drain();
        assert!(app.shell.route.seek().is_none());
        assert_eq!(app.shell.route.scroll(), Some(&target));
        assert!(app.status.is_empty());
        assert_eq!(requests.try_iter().count(), 0);
    }

    /// Both the first page and subsequent pages must be admitted before
    /// the lookup waits for them. Refusal leaves no cursor or deferred scroll.
    #[test]
    fn a_notification_reports_refused_history_requests_instead_of_waiting() {
        for earlier in [false, true] {
            for stopped in [false, true] {
                let (tx, requests) = queue::channel();
                let (_messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
                let mut app = App::bare(tx, rx);
                app.link.open();
                let room = "channel:abc".to_owned();
                app.shell.conversation = Some(room.clone());
                let target = MessageId::from("missing".to_owned());
                if earlier {
                    app.start_archive_reveal(room.clone(), target.clone());
                    assert_eq!(requests.try_iter().count(), 1);
                    app.shell.route.seek_mut().unwrap().refresh_pending = false;
                    let page = (1..=HISTORY_PAGE as u64)
                        .map(|seq| agentdocker_core::ArchivedMessage {
                            seq,
                            conversation: agentdocker_core::ConversationId::from(room.clone()),
                            envelope: agentdocker_core::Envelope::new(
                                "a",
                                agentdocker_core::Destination::Broadcast,
                                "chat",
                                serde_json::json!({"text": seq}),
                                None,
                                Utc::now(),
                            ),
                            replies: 0,
                        })
                        .collect();
                    app.history.insert(room.clone(), page);
                }
                let requests = if stopped {
                    drop(requests);
                    None
                } else {
                    for _ in 0..queue::CAPACITY {
                        app.tx.send(Cmd::History("another".into(), 0)).unwrap();
                    }
                    Some(requests)
                };
                if earlier {
                    app.seek_archived(&room);
                } else {
                    app.start_archive_reveal(room, target);
                }
                assert!(app.shell.route.seek().is_none());
                assert!(app.shell.route.scroll().is_none());
                assert!(
                    app.status.contains(if stopped {
                        "worker stopped"
                    } else {
                        "queue is full"
                    }),
                    "earlier={earlier}, stopped={stopped}: {}",
                    app.status
                );
                if let Some(requests) = requests {
                    assert_eq!(requests.try_iter().count(), queue::CAPACITY);
                }
            }
        }
    }

    /// A notification's search ends with a word when the archive has no
    /// page before (an empty page, not a full one, is the terminal case),
    /// when the window holds all it keeps, when the daemon goes, or when
    /// the person moves on — and a page that then arrives late, even one
    /// with the message, reveals nothing.
    #[test]
    fn a_notification_search_ends_at_the_archive_the_window_the_daemon_or_navigation() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        app.with_conversations(true);
        app.screen = Screen::Questions;
        let room = "channel:abc".to_owned();
        app.shell.conversation = Some(room.clone());
        let archived = |seq: u64| agentdocker_core::ArchivedMessage {
            seq,
            conversation: agentdocker_core::ConversationId::from(room.clone()),
            envelope: {
                let mut envelope = agentdocker_core::Envelope::new(
                    "a",
                    agentdocker_core::Destination::Broadcast,
                    "chat",
                    serde_json::json!({ "text": format!("{seq}") }),
                    None,
                    Utc::now(),
                );
                envelope.id = MessageId::from(format!("m{seq}"));
                envelope
            },
            replies: 0,
        };
        let page = |from: u64| {
            (from..from + HISTORY_PAGE as u64)
                .map(archived)
                .collect::<Vec<_>>()
        };
        let seek = |message: &str| Seek {
            conversation: room.clone(),
            message: MessageId::from(message.to_owned()),
            pages: 0,
            before: None,
            refresh_pending: false,
        };
        let asked = |requests: &CommandReceiver| {
            requests
                .try_iter()
                .filter(|c| matches!(c, Cmd::HistoryBefore(..)))
                .count()
        };
        messages
            .send(Msg::History(room.clone(), app.history_epoch, page(801)))
            .unwrap();
        app.drain();

        // The page before is empty: the archive starts with what is here,
        // so the search ends with a word instead of waiting for a page
        // that begins earlier.
        app.shell.route.start_seek(seek("m700"));
        app.seek_archived(&room);
        assert_eq!(asked(&requests), 1);
        messages
            .send(Msg::HistoryEarlier(
                room.clone(),
                app.history_epoch,
                Vec::new(),
            ))
            .unwrap();
        app.drain();
        assert!(app.shell.route.seek().is_none(), "ended at an empty page");
        assert!(
            app.status
                .contains("no longer in this conversation's archive"),
            "{}",
            app.status
        );
        assert_eq!(asked(&requests), 0);

        // Navigation ends a search: the page that then comes with the
        // message reveals nothing and asks for nothing.
        app.history_complete.remove(&room);
        app.status.clear();
        app.shell.route.start_seek(seek("m700"));
        app.seek_archived(&room);
        assert_eq!(asked(&requests), 1);
        let _ = app.update(Message::Navigate(Screen::Agents));
        assert!(app.shell.route.seek().is_none());
        messages
            .send(Msg::HistoryEarlier(
                room.clone(),
                app.history_epoch,
                page(601),
            ))
            .unwrap();
        app.drain();
        assert!(
            app.shell.route.scroll().is_none(),
            "a late page moves nothing"
        );
        assert!(app.status.is_empty(), "{}", app.status);
        assert_eq!(asked(&requests), 0);

        // Another conversation opened before the tick drops the deferred
        // scroll along with the search; a late page for the old one is
        // kept as history but reveals nothing.
        app.screen = Screen::Questions;
        app.shell.conversation = Some(room.clone());
        app.shell.route.start_seek(seek("m500"));
        let _ = app.update(Message::SelectConversation("channel:other".to_owned()));
        assert!(app.shell.route.scroll().is_none());
        assert!(app.shell.route.seek().is_none());
        messages
            .send(Msg::HistoryEarlier(
                room.clone(),
                app.history_epoch,
                page(401),
            ))
            .unwrap();
        app.drain();
        assert!(app.shell.route.scroll().is_none());
        assert_eq!(app.history[&room].first().unwrap().seq, 401);
        let _ = requests.try_iter().count();

        // Project navigation hides the conversation: the search and the
        // deferred scroll go with it.
        app.shell.conversation = Some(room.clone());
        app.shell.route.start_seek(seek("m300"));
        let _ = app.update(Message::Unassigned);
        assert!(app.shell.route.scroll().is_none());
        assert!(app.shell.route.seek().is_none());
        let _ = requests.try_iter().count();

        // The daemon goes while a page is on its way: the search ends.
        app.screen = Screen::Questions;
        app.shell.conversation = Some(room.clone());
        app.shell.route.start_seek(seek("m300"));
        app.seek_archived(&room);
        assert_eq!(asked(&requests), 1);
        messages
            .send(Msg::Disconnected(
                crate::app::link::Report::Stream,
                "gone".into(),
            ))
            .unwrap();
        app.drain();
        assert!(app.shell.route.seek().is_none(), "ended on disconnect");

        // A window holding all it keeps is not paged further, and is not
        // told that Show earlier messages would help.
        app.link.open();
        let full: Vec<_> = (1..=HISTORY_KEEP as u64).map(archived).collect();
        app.keep_history(room.clone(), full);
        app.shell.route.start_seek(seek("m0"));
        app.seek_archived(&room);
        assert!(app.shell.route.seek().is_none());
        assert!(
            app.status.contains("messages this window keeps"),
            "{}",
            app.status
        );
        assert!(!app.status.contains("Show earlier"), "{}", app.status);
        assert_eq!(asked(&requests), 0);
    }

    #[test]
    fn pause_drafts_and_completions_stay_with_their_project_and_request() {
        let (tx, requests) = queue::channel();
        let (_messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let a = "/fixture/a".to_owned();
        let b = "/fixture/b".to_owned();
        for project in [&a, &b] {
            let _ = app.update(Message::PauseStart(project.clone()));
            let _ = app.update(Message::PauseDraft(
                project.clone(),
                format!("hold {project}"),
            ));
        }
        // Starting B and reopening A retain both unsent reasons.
        let _ = app.update(Message::PauseStart(a.clone()));
        assert_eq!(
            app.pause_states[&a].draft.as_deref(),
            Some("hold /fixture/a")
        );
        assert_eq!(
            app.pause_states[&b].draft.as_deref(),
            Some("hold /fixture/b")
        );
        let _ = app.update(Message::PauseSubmit(a.clone()));
        let first = match requests.try_iter().next().unwrap() {
            Cmd::Pause { request, reason } => {
                assert_eq!(reason, "hold /fixture/a");
                request
            }
            other => panic!("{other:?}"),
        };
        let _ = app.update(Message::PauseSubmit(a.clone()));
        let _ = app.update(Message::PauseCancel(a.clone()));
        let _ = app.update(Message::ResumeProject(a.clone()));
        assert_eq!(requests.try_iter().count(), 0, "one operation per project");
        app.complete_pause(first.clone(), Err("refused".into()));
        assert!(app.pause_states[&a].pending.is_none());
        assert_eq!(
            app.pause_states[&a].draft.as_deref(),
            Some("hold /fixture/a")
        );
        assert_eq!(app.pause_states[&a].error.as_deref(), Some("refused"));
        let _ = app.update(Message::PauseSubmit(a.clone()));
        let second = app.pause_states[&a].pending.clone().unwrap();
        assert_ne!(first.id, second.id);
        requests.try_iter().for_each(drop);
        for result in [Ok(None), Err("late refusal".into())] {
            app.complete_pause(first.clone(), result);
            assert_eq!(app.pause_states[&a].pending.as_ref(), Some(&second));
            assert!(app.pause_states[&a].error.is_none());
        }
        let mut wrong_action = second.clone();
        wrong_action.action = PauseAction::Resume;
        app.complete_pause(wrong_action, Ok(None));
        assert_eq!(app.pause_states[&a].pending.as_ref(), Some(&second));
        app.complete_pause(second, Ok(None));
        assert!(!app.pause_states.contains_key(&a));
        assert_eq!(
            app.pause_states[&b].draft.as_deref(),
            Some("hold /fixture/b")
        );
        assert!(matches!(requests.try_iter().next(), Some(Cmd::Pauses)));
        let _ = app.update(Message::ResumeProject(a.clone()));
        let resume = app.pause_states[&a].pending.clone().unwrap();
        requests.try_iter().for_each(drop);
        app.complete_pause(resume.clone(), Ok(None));
        requests.try_iter().for_each(drop);
        let _ = app.update(Message::PauseStart(a.clone()));
        let _ = app.update(Message::PauseDraft(a.clone(), "new hold".into()));
        let _ = app.update(Message::PauseSubmit(a.clone()));
        let current = app.pause_states[&a].pending.clone();
        app.complete_pause(resume, Ok(None));
        assert_eq!(app.pause_states[&a].pending, current);
        assert_eq!(app.pause_states[&a].draft.as_deref(), Some("new hold"));
    }

    #[test]
    fn rejected_pause_admission_keeps_a_bounded_retryable_draft() {
        let (tx, requests) = queue::channel();
        let (_messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let project = "/fixture/a".to_owned();
        let _ = app.update(Message::PauseStart(project.clone()));
        let _ = app.update(Message::PauseDraft(project.clone(), "keep this".into()));
        let _ = app.update(Message::PauseDraft(project.clone(), "界".repeat(401)));
        assert_eq!(
            app.pause_states[&project].draft.as_deref(),
            Some("keep this")
        );
        assert!(
            app.pause_states[&project]
                .error
                .as_ref()
                .unwrap()
                .contains("400")
        );
        for _ in 0..queue::CAPACITY {
            app.send(Cmd::Stop("fixture".into()));
        }
        let _ = app.update(Message::PauseSubmit(project.clone()));
        assert!(app.pause_states[&project].pending.is_none());
        assert!(app.pause_states[&project].error.is_some());
        assert_eq!(
            app.pause_states[&project].draft.as_deref(),
            Some("keep this")
        );
        requests.try_iter().for_each(drop);
        let _ = app.update(Message::PauseSubmit(project.clone()));
        assert!(matches!(
            requests.try_iter().next(),
            Some(Cmd::Pause { .. })
        ));
        for n in 0..PAUSE_CONTROLS + 1 {
            let _ = app.update(Message::PauseStart(format!("/fixture/{n}")));
        }
        assert_eq!(app.pause_states.len(), PAUSE_CONTROLS);
    }

    /// The app never installs a superseded restart answer, through its
    /// real message handler. A change event only drops the agent's answer
    /// and owes a read: an older event delivered after a newer answer
    /// never rolls it back; an older answer delivered after a newer event,
    /// or after a clear, is dropped; a refused read stays owed until a
    /// tick sends it; and a lost connection ends every read in flight.
    #[test]
    fn restart_answers_are_installed_only_for_the_current_generation() {
        use agentdocker_core::restart::{Outlook, RestartView, RunEvidence};
        use agentdocker_core::{AgentSpec, AgentStatus, Event, EventKind};
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let mut agent = AgentRecord::new(AgentSpec::default(), true, Utc::now());
        agent.end_run(AgentStatus::Exited { code: Some(1) }, None);
        let id = agent.id.to_string();
        let answer = |view| {
            let mut outlooks = BTreeMap::new();
            outlooks.insert(
                agent.id.clone(),
                Outlook {
                    run: RunEvidence::of(&agent),
                    view: Some(view),
                },
            );
            Some(outlooks)
        };
        let scheduled = RestartView::Scheduled {
            attempt: 1,
            of: Some(3),
            at: None,
        };
        let starting = RestartView::Starting { attempt: 1 };
        let changed = |view| {
            Msg::Event(Box::new(Event::new(
                EventKind::AgentRestartChanged {
                    agent: agent.id.clone(),
                    view,
                    run: Some(RunEvidence::of(&agent)),
                },
                Utc::now(),
            )))
        };
        let asked = |requests: &queue::Receiver| -> Vec<u64> {
            requests
                .try_iter()
                .filter_map(|cmd| match cmd {
                    Cmd::Restarts(generation) => Some(generation),
                    _ => None,
                })
                .collect()
        };
        let view = |app: &App| app.restarts.get(&id).and_then(|o| o.view);

        // A read for the current generation, and its answer installed.
        app.invalidate_restarts(None);
        let first = app.restarts_generation;
        assert_eq!(asked(&requests), vec![first]);
        messages
            .send(Msg::Restarts(first, answer(starting)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), Some(starting));
        // An older Changed(Scheduled), delivered after the newer answer,
        // never reinstalls Scheduled: it drops the answer and asks again.
        messages.send(changed(Some(scheduled))).unwrap();
        app.drain();
        assert_eq!(view(&app), None, "unknown, never rolled back");
        let second = app.restarts_generation;
        assert_eq!(asked(&requests), vec![second]);
        // An older answer held behind that change is dropped.
        messages
            .send(Msg::Restarts(first, answer(scheduled)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), None, "a superseded answer is not installed");
        messages
            .send(Msg::Restarts(second, answer(starting)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), Some(starting));
        // Behind a clear: the old answer still in flight installs nothing,
        // and the read owed meanwhile goes out once it is answered.
        messages.send(changed(None)).unwrap();
        app.drain();
        let third = app.restarts_generation;
        assert_eq!(asked(&requests), vec![third]);
        messages.send(changed(None)).unwrap();
        app.drain();
        assert_eq!(
            asked(&requests),
            Vec::<u64>::new(),
            "coalesced behind the read in flight"
        );
        messages
            .send(Msg::Restarts(third, answer(scheduled)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), None, "behind a later clear: dropped");
        let fourth = app.restarts_generation;
        assert_eq!(asked(&requests), vec![fourth], "the owed read follows");
        // Refused by the queue, the read stays owed until a tick sends it.
        app.rejected(Cmd::Restarts(fourth), "queue full");
        assert!(app.restarts_owed);
        let _ = app.update(Message::Tick);
        assert_eq!(asked(&requests), vec![fourth]);
        // A lost connection ends every read in flight: its reply, late,
        // installs nothing in the next connection.
        messages
            .send(Msg::Disconnected(link::Report::Stream, "gone".into()))
            .unwrap();
        app.drain();
        assert!(app.restarts.is_empty());
        messages
            .send(Msg::Restarts(fourth, answer(starting)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), None, "the old connection's reply");
        messages.send(Msg::Connected(link::Report::Stream)).unwrap();
        app.drain();
        let fresh = app.restarts_generation;
        assert!(fresh > fourth);
        assert!(asked(&requests).contains(&fresh));
        messages
            .send(Msg::Restarts(fresh, answer(scheduled)))
            .unwrap();
        app.drain();
        assert_eq!(view(&app), Some(scheduled));
    }

    #[test]
    fn reconnect_refreshes_all_snapshots_including_the_selected_journal() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link
            .lost(crate::app::link::Report::Stream, "offline".into());
        app.journal_project = Some("project-a".into());
        messages
            .send(Msg::Connected(crate::app::link::Report::Stream))
            .unwrap();
        app.drain();
        let received: Vec<_> = requests.try_iter().collect();
        assert!(app.link.is_up());
        assert_eq!(received.len(), 15);
        assert!(
            received.iter().any(|cmd| matches!(cmd, Cmd::Restarts(_))),
            "restart views are read again for the new connection"
        );
        assert!(
            received.iter().any(|cmd| matches!(cmd, Cmd::Ping)),
            "which daemon serves is asked on every connection"
        );
        assert!(
            received
                .iter()
                .any(|cmd| matches!(cmd, Cmd::Conversations(_))),
            "and so is whether it keeps conversations"
        );
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Me)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Connector)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Pauses)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Activity)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Agents)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Leases)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Discovered)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Runtimes)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::Questions)));
        assert!(received.iter().any(|cmd| matches!(cmd, Cmd::SecretReviews)));
        assert!(
            received
                .iter()
                .any(|cmd| matches!(cmd, Cmd::Journal(project, _) if project == "project-a"))
        );
    }

    /// A window taken through a daemon upgrade leaves the legacy Inbox.
    /// "No conversations here" was decided once for the window's life:
    /// the old daemon's answer outlived it, nothing asked the new one,
    /// and the window stayed in the Inbox until a project's Chat was
    /// opened or the app was reopened.
    #[test]
    fn a_new_connection_asks_its_daemon_again_whether_it_keeps_conversations() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        let asked = || {
            requests
                .try_iter()
                .filter(|cmd| matches!(cmd, Cmd::Conversations(_)))
                .count()
        };

        // A daemon from before conversations: it has never heard of them.
        messages
            .send(Msg::Conversations(
                app.link.connection(),
                Err("invalid: unknown request".into()),
            ))
            .unwrap();
        app.drain();
        assert!(!app.has_conversations(), "the legacy Inbox");
        asked();
        app.on_conversation_activity();
        assert_eq!(asked(), 0, "it said no: this connection is not asked again");

        // It is replaced by one that keeps them.
        messages
            .send(Msg::Disconnected(
                crate::app::link::Report::Stream,
                "event stream ended".into(),
            ))
            .unwrap();
        app.drain();
        assert!(!app.has_conversations(), "nothing answers: the Inbox stays");
        messages
            .send(Msg::Connected(crate::app::link::Report::Stream))
            .unwrap();
        app.drain();
        assert_eq!(asked(), 1, "the new daemon is asked");
        assert!(
            !app.has_conversations(),
            "and the Inbox stays on view until it answers: nothing jumps"
        );
        app.on_conversation_activity();
        assert_eq!(asked(), 1, "it is asked for as long as it has not said no");
        messages
            .send(Msg::Conversations(app.link.connection(), Ok(Vec::new())))
            .unwrap();
        app.drain();
        assert!(app.has_conversations(), "the window leaves the Inbox");

        // A daemon that has listed them keeps them: one `invalid` from it
        // is about that request, and used to turn Messages off for good.
        messages
            .send(Msg::Conversations(
                app.link.connection(),
                Err("invalid: no such project".into()),
            ))
            .unwrap();
        app.drain();
        assert!(app.has_conversations(), "Messages stays");
        app.on_conversation_activity();
        assert_eq!(asked(), 1, "and its list is still kept current");

        // Back to a daemon without them: it says so, on its connection.
        messages
            .send(Msg::Disconnected(
                crate::app::link::Report::Stream,
                "gone".into(),
            ))
            .unwrap();
        messages
            .send(Msg::Connected(crate::app::link::Report::Stream))
            .unwrap();
        app.drain();
        assert!(app.has_conversations(), "shown until the new one answers");
        messages
            .send(Msg::Conversations(
                app.link.connection(),
                Err("invalid: unknown request".into()),
            ))
            .unwrap();
        app.drain();
        assert!(!app.has_conversations(), "the Inbox again");
    }

    /// What a daemon said of itself goes with its connection. Its version
    /// stayed after it had gone and been replaced, so a window could say
    /// "Service is older" of a daemon that no longer ran, and the
    /// question about restarting it outlived it too.
    #[test]
    fn what_a_daemon_said_of_itself_is_not_the_next_ones() {
        let (tx, _requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        let old = DaemonInfo {
            version: "0.0.1".into(),
            executable: None,
        };
        messages
            .send(Msg::Daemon(app.link.connection(), old.clone()))
            .unwrap();
        app.drain();
        assert_eq!(app.daemon_behind_now(), Some("0.0.1"));
        let _ = app.update(Message::ConfirmDaemonRestart(true));
        assert!(app.link.confirming_restart());

        // It goes. What it said is still what the window knows, but there
        // is no daemon to ask about restarting.
        messages
            .send(Msg::Disconnected(
                crate::app::link::Report::Stream,
                "gone".into(),
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.daemon_behind_now(), Some("0.0.1"), "kept while down");
        assert!(!app.link.confirming_restart());
        let _ = app.update(Message::ConfirmDaemonRestart(true));
        assert!(
            !app.link.confirming_restart(),
            "nothing answers to ask about"
        );
        // An answer that outlived its daemon is about nothing.
        messages
            .send(Msg::Daemon(
                app.link.connection(),
                DaemonInfo {
                    version: "0.0.2".into(),
                    executable: None,
                },
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.link.info(), Some(&old));

        // Another answers: it has not said who it is, and is not "older".
        messages
            .send(Msg::Connected(crate::app::link::Report::Stream))
            .unwrap();
        app.drain();
        assert_eq!(app.link.info(), None);
        assert_eq!(app.daemon_behind_now(), None);
        assert!(!app.link.confirming_restart());
        messages
            .send(Msg::Daemon(
                app.link.connection(),
                DaemonInfo {
                    version: env!("CARGO_PKG_VERSION").into(),
                    executable: None,
                },
            ))
            .unwrap();
        app.drain();
        assert_eq!(app.daemon_behind_now(), None, "the new one is current");
    }

    /// A daemon is replaced while the worker's calls to it are still
    /// out. The event stream and the worker report each in its own time,
    /// so the old daemon's answers, and its calls' word that the link is
    /// up or down, can arrive after the stream has reported the new one.
    /// They were recorded on whichever daemon the link had by then: an
    /// upgraded service could be given its predecessor's version, with
    /// "Service is older" and the restart prompt, or its predecessor's
    /// "no conversations here", and stop being asked.
    #[test]
    fn what_a_replaced_daemon_answers_late_is_not_recorded_on_its_successor() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        let old = || DaemonInfo {
            version: "0.0.1".into(),
            executable: None,
        };
        let current = || DaemonInfo {
            version: env!("CARGO_PKG_VERSION").into(),
            executable: None,
        };
        // Everything a call to daemon A can bring back, asked on A's
        // connection: its answers, then that the call went through, or
        // that it did not.
        let on_a = app.link.connection();
        let late = |messages: &std::sync::mpsc::SyncSender<Msg>| {
            messages.send(Msg::Daemon(on_a, old())).unwrap();
            messages
                .send(Msg::Conversations(
                    on_a,
                    Err("invalid: unknown request".into()),
                ))
                .unwrap();
            messages
                .send(Msg::Connected(link::Report::Call(on_a)))
                .unwrap();
        };

        // The stream reports A gone, and B there.
        messages
            .send(Msg::Disconnected(
                link::Report::Stream,
                "event stream ended".into(),
            ))
            .unwrap();
        app.drain();
        // A's calls return while nothing answers: they do not bring the
        // link up, so no fresh service stands there for A's word.
        late(&messages);
        app.drain();
        assert!(!app.link.is_up(), "an old call does not bring the link up");
        assert_eq!(requests.try_iter().count(), 0, "and nothing is asked");

        messages.send(Msg::Connected(link::Report::Stream)).unwrap();
        app.drain();
        let on_b = app.link.connection();
        assert_ne!(on_b, on_a);
        let asked = requests.try_iter().count();
        assert!(asked > 0, "B is asked everything");
        let fresh = app.link.service().cloned().expect("B answers");
        assert_eq!(fresh.info, None);

        // A's calls return now, before B has said anything.
        late(&messages);
        messages
            .send(Msg::Disconnected(
                link::Report::Call(on_a),
                "agentd closed the connection without answering".into(),
            ))
            .unwrap();
        app.drain();
        assert!(app.link.is_up(), "A's failed call does not take B down");
        assert_eq!(app.link.connection(), on_b, "nor make another connection");
        assert_eq!(app.link.service(), Some(&fresh), "B's service is untouched");
        assert_eq!(app.daemon_behind_now(), None, "B is not A's version");
        assert!(app.link.conversations().ask(), "B is still to be asked");
        assert_eq!(requests.try_iter().count(), 0, "and is not asked twice");

        // B's own answers are taken, and the person asks about a restart.
        messages.send(Msg::Daemon(on_b, current())).unwrap();
        messages
            .send(Msg::Conversations(on_b, Ok(Vec::new())))
            .unwrap();
        app.drain();
        assert_eq!(app.link.info(), Some(&current()));
        assert!(app.has_conversations());
        let _ = app.update(Message::ConfirmDaemonRestart(true));
        assert!(app.link.confirming_restart());

        // And A's return after B has answered: nothing of B's changes.
        late(&messages);
        messages
            .send(Msg::Disconnected(
                link::Report::Call(on_a),
                "agentd closed the connection without answering".into(),
            ))
            .unwrap();
        app.drain();
        assert!(app.link.is_up());
        assert_eq!(app.link.connection(), on_b);
        assert_eq!(app.link.info(), Some(&current()), "B's version stays");
        assert_eq!(app.daemon_behind_now(), None);
        assert!(app.has_conversations(), "B's conversations stay");
        assert!(
            app.link.confirming_restart(),
            "the question about B stays open"
        );
    }

    /// The same through the real worker and a socket, with the answer
    /// held: daemon A has the ping and answers only once the event
    /// stream has reported A gone and B there. What the worker brings
    /// back names A's connection, the answer and the call's own "the
    /// link is up" alike, because it read the connection before the call
    /// and not when the answer came.
    #[cfg(unix)]
    #[test]
    fn a_call_out_across_a_replacement_brings_back_the_connection_it_was_asked_on() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("fixture.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (taken, has_ping) = std::sync::mpsc::channel::<()>();
        let (let_go, held) = std::sync::mpsc::channel::<()>();
        let daemon_a = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            for timeout in [
                stream.set_read_timeout(Some(Duration::from_secs(5))),
                stream.set_write_timeout(Some(Duration::from_secs(5))),
            ] {
                timeout.unwrap();
            }
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains(r#""op":"ping""#), "{line}");
            taken.send(()).unwrap();
            held.recv_timeout(Duration::from_secs(5))
                .expect("the answer is let go");
            reader
                .get_mut()
                .write_all(b"{\"type\":\"pong\",\"version\":\"0.0.1\",\"uptime_secs\":1}\n")
                .unwrap();
        });

        let (tx, _requests) = queue::channel();
        let (to_app, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        let on_a = app.link.connection();
        let (commands, asked) = queue::channel();
        let (brought, results) = sync_channel(MESSAGE_CAPACITY);
        let worker = spawn_worker(
            Arc::new(Client::isolated(socket)),
            asked,
            brought,
            Wake::default(),
            Default::default(),
            app.link.watch(),
        );
        commands.send(Cmd::Ping).unwrap();
        has_ping
            .recv_timeout(Duration::from_secs(5))
            .expect("the ping reached daemon A");

        // A's answer is out. The stream reports A gone and B there.
        for report in [
            Msg::Disconnected(link::Report::Stream, "event stream ended".into()),
            Msg::Connected(link::Report::Stream),
        ] {
            to_app.send(report).unwrap();
        }
        app.drain();
        let on_b = app.link.connection();
        assert!(app.link.is_up() && on_b != on_a);

        let_go.send(()).unwrap();
        drop(commands);
        worker.join().unwrap();
        daemon_a.join().unwrap();
        let brought: Vec<Msg> = results.try_iter().collect();
        assert!(
            matches!(
                brought.as_slice(),
                [Msg::Daemon(asked, info), Msg::Connected(link::Report::Call(up))]
                    if *asked == on_a && *up == on_a && info.version == "0.0.1"
            ),
            "the answer and the call's report both name A's connection"
        );

        // On B's link they change nothing.
        for message in brought {
            to_app.send(message).unwrap();
        }
        app.drain();
        assert_eq!(app.link.connection(), on_b);
        assert_eq!(app.link.info(), None, "A's version is not B's");
        assert_eq!(app.daemon_behind_now(), None);
    }

    /// A window that has just opened is connecting, and a try that fails
    /// leaves it connecting, with the reason: it began as an error that
    /// read as a lost service.
    #[test]
    fn a_window_that_has_just_opened_is_connecting_until_a_daemon_answers() {
        let (tx, requests) = queue::channel();
        let (messages, rx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link = link::Link::default();
        messages
            .send(Msg::Disconnected(
                crate::app::link::Report::Stream,
                "no socket yet".into(),
            ))
            .unwrap();
        app.drain();
        assert_eq!(
            app.link.state(),
            &link::State::Connecting {
                reason: Some("no socket yet".into())
            }
        );
        assert_eq!(requests.try_iter().count(), 0, "nothing is asked of nobody");
        messages
            .send(Msg::Connected(crate::app::link::Report::Stream))
            .unwrap();
        app.drain();
        assert!(app.link.is_up());
        assert!(
            requests.try_iter().any(|cmd| matches!(cmd, Cmd::Ping)),
            "the first connection asks everything, as a later one does"
        );
    }

    #[test]
    fn a_replayed_event_is_taken_once() {
        use agentdocker_core::AgentId;
        let stopping = |seq: u64| {
            let mut event = Event::new(
                EventKind::AgentRemoved {
                    agent: AgentId::from("a1"),
                },
                Utc::now(),
            );
            event.seq = seq;
            event
        };
        let (tx, requests) = queue::channel();
        let (_mtx, mrx) = sync_channel::<Msg>(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, mrx);
        app.on_event(stopping(1));
        app.on_event(stopping(2));
        assert_eq!(app.last_seq, 2);
        let asked = requests.try_iter().count();
        assert!(asked > 0, "an agent event refreshes the agent list");

        // A reconnect replays what was already taken. Acting on those
        // again would refetch everything for nothing.
        app.on_event(stopping(1));
        app.on_event(stopping(2));
        assert_eq!(app.last_seq, 2, "replayed events are not taken twice");
        assert_eq!(
            requests.try_iter().count(),
            0,
            "and nothing is asked of the daemon for them"
        );

        app.on_event(stopping(3));
        assert_eq!(app.last_seq, 3, "and newer ones still are");
        assert!(requests.try_iter().count() > 0);

        // Live-only events carry no sequence and always count.
        let mut live = Event::new(
            EventKind::AgentRemoved {
                agent: AgentId::from("a2"),
            },
            Utc::now(),
        );
        live.seq = 0;
        app.on_event(live.clone());
        app.on_event(live);
        assert_eq!(app.last_seq, 3, "a live event does not move the cursor");
        assert_eq!(
            requests.try_iter().count(),
            1,
            "live events coalesce into a fresh snapshot"
        );
    }

    #[test]
    fn a_command_line_splits_the_way_a_shell_would() {
        let words = |line: &str| shell_words(line).unwrap();
        assert_eq!(words("ps --all"), ["ps", "--all"]);
        assert_eq!(words("   ps   "), ["ps"]);
        assert!(words("").is_empty());
        assert_eq!(
            words("review c1 --changes \"handle the empty input\""),
            ["review", "c1", "--changes", "handle the empty input"]
        );
        assert_eq!(
            words("journal add --as me 'two words'"),
            ["journal", "add", "--as", "me", "two words"]
        );
        // An empty quoted argument is still an argument.
        assert_eq!(words("send --to x \"\""), ["send", "--to", "x", ""]);
        assert_eq!(shell_words("unbalanced \"quote"), None);
    }

    #[test]
    fn spans_read_well() {
        assert_eq!(span(45), "45s");
        assert_eq!(span(180), "3m");
        assert_eq!(span(7200), "2h");
    }

    #[test]
    fn a_turn_finished_out_of_view_waits_to_be_viewed_and_idle_alone_is_not_seen() {
        use agentdocker_core::AgentSpec;
        let (commands, _requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let mut agents = Vec::new();
        for (name, root) in [("worker", "/fixture/alpha"), ("other", "/fixture/beta")] {
            let mut agent = AgentRecord::new(
                AgentSpec {
                    name: name.into(),
                    ..Default::default()
                },
                false,
                Utc::now(),
            );
            let mut project = ProjectRef::directory(root);
            project.fingerprint = Some(name.into());
            agent.project = Some(project.clone());
            app.shell.catalog.remember(project, false).unwrap();
            agents.push(agent);
        }
        let (worker, other) = (agents[0].clone(), agents[1].clone());
        messages.send(Msg::Agents(agents, BTreeMap::new())).unwrap();
        app.drain();
        let report = |records: &[(&AgentRecord, Activity)]| {
            Msg::Activity(
                records
                    .iter()
                    .map(|(agent, activity)| AgentActivity {
                        held_cards: vec![],
                        agent: agent.id.clone(),
                        name: agent.spec.name.clone(),
                        project: agent.project.as_ref().map(|p| p.id()),
                        activity: activity.clone(),
                        queued_inputs: Some(0),
                        awaiting_receipt: None,
                        state: None,
                        status: None,
                        waiting_for: None,
                        evidence: None,
                        tool: None,
                    })
                    .collect(),
            )
        };
        let working = Activity::Working { since: Utc::now() };
        let idle = Activity::Idle { since: Utc::now() };

        // Idle from the start is a state, not a completion.
        messages
            .send(report(&[(&worker, idle.clone()), (&other, idle.clone())]))
            .unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.is_empty());

        // The user is looking at beta while alpha's worker finishes.
        let _ = app.update(Message::SelectProject("/fixture/beta".into()));
        messages
            .send(report(&[
                (&worker, working.clone()),
                (&other, working.clone()),
            ]))
            .unwrap();
        app.drain();
        messages
            .send(report(&[(&worker, idle.clone()), (&other, idle.clone())]))
            .unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.contains(worker.id.as_str()));
        assert!(
            !app.shell.unviewed_done.contains(other.id.as_str()),
            "a completion on the screen being looked at is viewed as it happens"
        );
        assert_eq!(
            app.shell
                .unviewed_in(&app.agents, std::path::Path::new("/fixture/alpha")),
            1
        );

        // Idle reports keep arriving; none of them counts as viewing.
        messages.send(report(&[(&worker, idle.clone())])).unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.contains(worker.id.as_str()));

        // Opening the project is viewing.
        let _ = app.update(Message::SelectProject("/fixture/alpha".into()));
        assert!(app.shell.unviewed_done.is_empty());

        // In an unfocused window even the open project is not being looked at.
        let _ = app.update(Message::Event(iced::Event::Window(
            iced::window::Event::Unfocused,
        )));
        messages
            .send(report(&[(&worker, working.clone())]))
            .unwrap();
        app.drain();
        messages.send(report(&[(&worker, idle.clone())])).unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.contains(worker.id.as_str()));
        // Selecting the session is viewing it.
        let _ = app.update(Message::SelectSession(worker.id.to_string()));
        assert!(app.shell.unviewed_done.is_empty());

        // Working again clears a stale badge without anyone viewing it.
        let _ = app.update(Message::Event(iced::Event::Window(
            iced::window::Event::Unfocused,
        )));
        messages
            .send(report(&[(&worker, working.clone())]))
            .unwrap();
        app.drain();
        messages.send(report(&[(&worker, idle)])).unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.contains(worker.id.as_str()));
        messages.send(report(&[(&worker, working)])).unwrap();
        app.drain();
        assert!(app.shell.unviewed_done.is_empty());

        // Away from the window altogether, a finish is also told, once.
        let working = Activity::Working { since: Utc::now() };
        let idle = Activity::Idle { since: Utc::now() };
        app.shell.finish_notices.clear();
        app.shell.unfocused = true;
        messages
            .send(report(&[
                (&worker, working.clone()),
                (&other, idle.clone()),
            ]))
            .unwrap();
        app.drain();
        messages
            .send(report(&[(&worker, idle.clone()), (&other, idle.clone())]))
            .unwrap();
        app.drain();
        assert_eq!(app.shell.finish_notices, [worker.id.to_string()]);
        app.settings.notify_finished = false;
        messages
            .send(report(&[
                (&worker, working.clone()),
                (&other, idle.clone()),
            ]))
            .unwrap();
        app.drain();
        messages
            .send(report(&[(&worker, idle.clone()), (&other, idle.clone())]))
            .unwrap();
        app.drain();
        assert_eq!(
            app.shell.finish_notices.len(),
            1,
            "turned off, nothing more is told"
        );
    }

    #[test]
    fn waiting_for_the_person_is_not_done_and_going_to_the_terminal_is_looking() {
        fn step(app: &mut App, id: &str, activity: Activity) {
            let fresh = BTreeMap::from([(id.to_owned(), activity)]);
            app.note_completions(&fresh);
            app.activity = fresh;
        }
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let mut worker = record("worker", "claude-code", Some(4242));
        worker.project = Some(ProjectRef::directory("/fixture/alpha"));
        let id = worker.id.to_string();
        app.agents.push(worker);
        // Out of view the whole time: the window is elsewhere.
        app.shell.unfocused = true;
        let now = Utc::now();
        let working = || Activity::Working { since: now };
        let idle = || Activity::Idle { since: now };
        let waiting = || Activity::Waiting {
            since: now,
            reason: None,
            judged: None,
            detail: None,
        };

        // A turn that stops to ask the person is waiting, not done; and
        // waiting that turns idle without working in between finished
        // nothing.
        step(&mut app, &id, working());
        step(&mut app, &id, waiting());
        assert!(app.shell.unviewed_done.is_empty());
        step(&mut app, &id, idle());
        assert!(app.shell.unviewed_done.is_empty());

        // Working to idle out of view is done, until the agent stops for
        // the person: then it is waiting again, not done.
        step(&mut app, &id, working());
        step(&mut app, &id, idle());
        assert!(app.shell.unviewed_done.contains(&id));
        step(&mut app, &id, waiting());
        assert!(app.shell.unviewed_done.is_empty());

        // Going to its terminal is looking at it.
        step(&mut app, &id, working());
        step(&mut app, &id, idle());
        assert!(app.shell.unviewed_done.contains(&id));
        let _ = app.update(Message::OpenAgentTerminal(id.clone()));
        assert!(app.shell.unviewed_done.is_empty());

        // Ending mid-turn out of view is done too.
        step(&mut app, &id, working());
        step(&mut app, &id, Activity::Finished);
        assert!(app.shell.unviewed_done.contains(&id));
    }

    /// Leaving an already waiting session starts a fresh background grace,
    /// including after an earlier grace was cancelled by returning to the app.
    #[test]
    fn losing_focus_schedules_existing_waits_once_with_a_fresh_grace() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let worker = record("worker", "claude-code", Some(4242));
        let id = worker.id.to_string();
        let mut ended = record("ended", "claude-code", Some(4243));
        ended.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
        let waiting = Activity::Waiting {
            since: Utc::now() - chrono::Duration::hours(1),
            reason: Some(agentdocker_core::WaitReason::Permission),
            judged: None,
            detail: None,
        };
        let fresh = BTreeMap::from([
            (id.clone(), waiting.clone()),
            (ended.id.to_string(), waiting),
        ]);
        app.agents.extend([worker, ended]);
        app.shell.unfocused = false;
        app.note_completions(&fresh);
        app.activity = fresh.clone();
        assert!(app.shell.wait_notices.is_empty());
        let unfocus = || Message::Event(iced::Event::Window(iced::window::Event::Unfocused));
        let focus = || Message::Event(iced::Event::Window(iced::window::Event::Focused));
        let before = Instant::now();
        let _ = app.update(unfocus());
        assert_eq!(
            app.shell.wait_notices.len(),
            1,
            "focus loss schedules the existing live wait"
        );
        assert_eq!(app.shell.wait_notices[0].0, id);
        let since = app.shell.wait_notices[0].1;
        assert!(
            since >= before,
            "an old prompt still gets a full background grace"
        );
        assert!(app.shell.wait_timer && app.shell.notice_log.is_empty());
        let _ = app.update(unfocus());
        app.note_completions(&fresh);
        assert_eq!(app.shell.wait_notices, vec![(id.clone(), since)]);

        let _ = app.update(focus());
        assert!(app.shell.wait_notices.is_empty());
        let before = Instant::now();
        let _ = app.update(unfocus());
        assert_eq!(app.shell.wait_notices.len(), 1);
        assert!(app.shell.wait_notices[0].1 >= before);
        // A timer left from the earlier focus loss cannot shorten the new grace.
        let _ = app.update(Message::WaitGrace);
        assert!(app.shell.notice_log.is_empty());
        app.shell.wait_notices[0].1 -= shell::WAIT_GRACE;
        let _ = app.update(Message::WaitGrace);
        assert_eq!(
            app.shell.notice_log,
            vec![format!("post {}", shell::window_tag(&id))]
        );
        let _ = app.update(unfocus());
        assert!(app.shell.wait_notices.is_empty());
        assert_eq!(
            app.shell.notice_log.len(),
            1,
            "duplicate focus events never repost"
        );

        let _ = app.update(focus());
        app.settings.notify_finished = false;
        let _ = app.update(unfocus());
        assert!(app.shell.wait_notices.is_empty(), "opt-out still applies");
    }

    /// Away from the window, an agent that stops for the person is told
    /// once per stop; one that finishes with the person's next message
    /// already queued is not told as finished; and a notice is taken back
    /// once it is no longer true.
    #[test]
    fn a_wait_is_told_a_queued_finish_is_not_and_stale_notices_are_taken_back() {
        fn step(app: &mut App, id: &str, activity: Activity) {
            let fresh = BTreeMap::from([(id.to_owned(), activity)]);
            app.note_completions(&fresh);
            app.activity = fresh;
        }
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let mut worker = record("worker", "claude-code", Some(4242));
        worker.project = Some(ProjectRef::directory("/fixture/alpha"));
        let id = worker.id.to_string();
        app.agents.push(worker);
        app.shell.unfocused = true;
        let now = Utc::now();
        let working = || Activity::Working { since: now };
        let idle = || Activity::Idle { since: now };
        let waiting = || Activity::Waiting {
            since: now,
            reason: Some(agentdocker_core::WaitReason::Permission),
            judged: None,
            detail: None,
        };

        step(&mut app, &id, working());
        step(&mut app, &id, waiting());
        step(&mut app, &id, waiting());
        let pending = |app: &App| -> Vec<String> {
            app.shell
                .wait_notices
                .iter()
                .map(|(id, _)| id.clone())
                .collect()
        };
        assert_eq!(pending(&app), std::slice::from_ref(&id), "once per stop");

        // Told only once the stop has lasted the grace; a wake is set for
        // then, as the unfocused window sweeps rarely.
        let _ = app.update(Message::Tick);
        assert_eq!(pending(&app), std::slice::from_ref(&id), "too young yet");
        assert!(app.shell.wait_timer);
        app.shell.wait_notices[0].1 -= shell::WAIT_GRACE;
        let _ = app.update(Message::WaitGrace);
        assert!(pending(&app).is_empty());
        assert!(app.shell.noticed.contains(&shell::window_tag(&id)), "told");
        // A stop answered inside the grace is never told.
        app.shell.noticed.clear();
        step(&mut app, &id, working());
        step(&mut app, &id, waiting());
        step(&mut app, &id, working());
        let _ = app.update(Message::Tick);
        assert!(pending(&app).is_empty());
        assert!(!app.shell.noticed.contains(&shell::window_tag(&id)));

        // In front, the window shows it; nothing is posted.
        app.shell.wait_notices.clear();
        app.shell.unfocused = false;
        step(&mut app, &id, working());
        step(&mut app, &id, waiting());
        assert!(app.shell.wait_notices.is_empty());

        // A finish with the person's next message queued goes on to it.
        app.shell.unfocused = true;
        app.queued_inputs.insert(id.clone(), 1);
        step(&mut app, &id, working());
        step(&mut app, &id, idle());
        assert!(app.shell.finish_notices.is_empty());
        assert!(app.shell.unviewed_done.contains(&id), "still not looked at");
        app.queued_inputs.clear();

        // Noticed and still true: kept. Looking at it makes it stale, and
        // the update takes it back.
        app.shell.noticed.insert(shell::window_tag(&id));
        assert!(app.stale_notices().is_empty());
        let _ = app.update(Message::SelectSession(id.clone()));
        assert!(!app.shell.noticed.contains(&shell::window_tag(&id)));
        // A wait is kept while it lasts and taken back, once, when it ends.
        step(&mut app, &id, waiting());
        app.shell.noticed.insert(shell::window_tag(&id));
        assert!(app.stale_notices().is_empty(), "waiting is still true");
        step(&mut app, &id, working());
        assert_eq!(app.stale_notices(), [shell::window_tag(&id)]);
        assert!(app.stale_notices().is_empty());
    }

    fn wait_grace_respects_changed_notification_eligibility(focus: bool) {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let worker = record("worker", "claude-code", Some(4242));
        let id = worker.id.to_string();
        app.agents.push(worker);
        app.shell.unfocused = true;
        let fresh = BTreeMap::from([(
            id.clone(),
            Activity::Waiting {
                since: Utc::now(),
                reason: Some(agentdocker_core::WaitReason::Permission),
                judged: None,
                detail: None,
            },
        )]);
        app.note_completions(&fresh);
        app.activity = fresh;
        assert_eq!(app.shell.wait_notices.len(), 1);
        let _ = app.update(Message::Tick);
        assert!(app.shell.wait_timer);
        assert!(app.shell.notice_log.is_empty());

        // The person returns or opts out while the grace timer is pending.
        // Drive the actual event handler, then let the outstanding timer fire.
        let event = if focus {
            Message::Event(iced::Event::Window(iced::window::Event::Focused))
        } else {
            Message::NotifyFinished(false)
        };
        let _ = app.update(event);
        for (_, since) in &mut app.shell.wait_notices {
            *since -= shell::WAIT_GRACE;
        }
        let _ = app.update(Message::WaitGrace);
        assert!(
            app.shell.notice_log.is_empty(),
            "a wait must not notify after focus or notification eligibility changes"
        );
        assert!(app.shell.notice_queue.is_empty());
        assert!(!app.shell.noticed.contains(&shell::window_tag(&id)));
    }

    #[test]
    fn wait_grace_does_not_notify_after_window_focus() {
        wait_grace_respects_changed_notification_eligibility(true);
    }

    #[test]
    fn wait_grace_does_not_notify_after_notifications_are_disabled() {
        wait_grace_respects_changed_notification_eligibility(false);
    }

    /// The notification centre is asked one thing at a time, in order: a
    /// wait that ends while its post is still in flight is taken back only
    /// after that post lands, and a fresh wait during the withdrawal is
    /// posted after it, so neither a late post nor an old withdrawal wins.
    #[test]
    fn notices_are_posted_and_taken_back_in_order_one_at_a_time() {
        fn step(app: &mut App, id: &str, activity: Activity) {
            let fresh = BTreeMap::from([(id.to_owned(), activity)]);
            app.note_completions(&fresh);
            app.activity = fresh;
        }
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let mut worker = record("worker", "claude-code", Some(4242));
        worker.project = Some(ProjectRef::directory("/fixture/alpha"));
        let id = worker.id.to_string();
        app.agents.push(worker);
        app.shell.unfocused = true;
        let now = Utc::now();
        let working = || Activity::Working { since: now };
        let waiting = || Activity::Waiting {
            since: now,
            reason: None,
            judged: None,
            detail: None,
        };
        let post = format!("post window.{id}");
        let withdraw = format!("withdraw window.{id}");

        step(&mut app, &id, working());
        step(&mut app, &id, waiting());
        app.shell.wait_notices[0].1 -= shell::WAIT_GRACE;
        let _ = app.update(Message::WaitGrace);
        assert_eq!(app.shell.notice_log, std::slice::from_ref(&post));
        assert!(app.shell.notice_busy, "the post is in flight");

        // The wait ends before the post lands: its withdrawal waits.
        step(&mut app, &id, working());
        let _ = app.update(Message::Tick);
        assert_eq!(app.shell.notice_log, std::slice::from_ref(&post));
        assert_eq!(app.shell.notice_queue.len(), 1);
        let _ = app.update(Message::NoticeDone);
        assert_eq!(app.shell.notice_log, [post.clone(), withdraw.clone()]);

        // A fresh wait while that withdrawal is in flight is posted after.
        step(&mut app, &id, waiting());
        app.shell.wait_notices[0].1 -= shell::WAIT_GRACE;
        let _ = app.update(Message::WaitGrace);
        assert_eq!(app.shell.notice_log.len(), 2, "behind the withdrawal");
        let _ = app.update(Message::NoticeDone);
        assert_eq!(app.shell.notice_log, [post.clone(), withdraw, post]);
        let _ = app.update(Message::NoticeDone);
        assert!(!app.shell.notice_busy);
        assert!(app.shell.notice_queue.is_empty());
    }

    /// The daemon posts question notices outside the window's queue, each
    /// under its own question's tag: a withdrawal of an answered question
    /// that waits behind another operation, while the same agent asks
    /// again and the daemon posts that, takes back only the answered one.
    #[test]
    fn taking_back_an_answered_question_never_removes_a_newer_one() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.shell.unfocused = true;
        let question = |id: &str| Question {
            id: MessageId::from(id.to_owned()),
            from: "asker".into(),
            to: agentdocker_core::Destination::Agent("user".into()),
            text: "Continue?".into(),
            presentation: None,
            asked_at: Utc::now(),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            form: Default::default(),
            stale_since: None,
        };
        let first = agentdocker_host::notify::question_tag("first");
        let second = agentdocker_host::notify::question_tag("second");
        app.questions = vec![question("first")];
        let _ = app.update(Message::Tick);
        assert!(app.shell.noticed.contains(&first));
        // Another operation is with the centre: the withdrawal waits.
        app.shell.notice_busy = true;
        app.questions.clear();
        let _ = app.update(Message::Tick);
        assert_eq!(app.shell.notice_queue.len(), 1);
        // The same agent asks again; the daemon posts it under its own tag.
        app.questions = vec![question("second")];
        let _ = app.update(Message::Tick);
        let _ = app.update(Message::NoticeDone);
        assert_eq!(app.shell.notice_log, [format!("withdraw {first}")]);
        assert!(app.shell.noticed.contains(&second), "still open");
        let _ = app.update(Message::NoticeDone);
        assert!(app.shell.notice_queue.is_empty(), "nothing takes it back");
        // Answered in its turn, it is taken back by its own tag.
        app.questions.clear();
        let _ = app.update(Message::Tick);
        assert_eq!(
            app.shell.notice_log,
            [format!("withdraw {first}"), format!("withdraw {second}")]
        );
    }

    #[test]
    fn a_pull_request_chip_is_for_live_or_recent_agents_off_the_default_branch() {
        use crate::pull_request::{Key, PullRequest, Status};
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let root = std::path::Path::new("/fixture/alpha");
        let now = Utc::now();
        let on = |name: &str, runtime: &str, branch: Option<&str>| {
            let mut agent = record(name, runtime, None);
            agent.project = Some(ProjectRef::directory(root));
            agent.vcs = Some(agentdocker_core::VcsState {
                branch: branch.map(str::to_owned),
                head: None,
                dirty: None,
                updated_at: now,
            });
            agent
        };
        let feature = on("feature", "claude-code", Some("claude/row-status"));
        let trunk = on("trunk", "codex", Some("main"));
        let detached = on("detached", "codex", None);
        let person = on("me", agentdocker_core::HUMAN_RUNTIME, Some("me/notes"));
        let mut recent = on("recent", "codex", Some("codex/recent"));
        recent.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
        recent.finished_at = Some(now - chrono::TimeDelta::hours(2));
        let mut old = on("old", "codex", Some("codex/old"));
        old.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
        old.finished_at = Some(now - chrono::TimeDelta::days(3));
        app.agents = vec![
            feature.clone(),
            trunk.clone(),
            detached,
            person,
            recent,
            old,
        ];
        assert_eq!(
            app.pull_request_wanted(),
            BTreeSet::from([
                Key::new(root, "claude/row-status").unwrap(),
                Key::new(root, "codex/recent").unwrap(),
            ])
        );
        let c = style::Colors::new(true);
        // Nothing known yet: no chip, and nothing in its place.
        assert!(app.pull_request_chip(&feature, c).is_none());
        app.shell.pull_requests.answered(
            vec![(
                Key::new(root, "claude/row-status").unwrap(),
                Ok(Some(PullRequest {
                    target_hold: None,
                    number: 340,
                    url: "https://github.com/o/n/pull/340".into(),
                    status: Status::Passed,
                    head: None,
                })),
            )],
            Instant::now(),
        );
        assert_eq!(app.pull_request_of(&feature).map(|p| p.number), Some(340));
        assert!(app.pull_request_chip(&feature, c).is_some());
        assert!(app.pull_request_chip(&trunk, c).is_none());
    }

    pub(crate) fn record(name: &str, runtime: &str, pid: Option<u32>) -> AgentRecord {
        let mut record = AgentRecord::new(
            agentdocker_core::AgentSpec {
                name: name.into(),
                runtime: runtime.into(),
                ..Default::default()
            },
            false,
            Utc::now(),
        );
        record.pid = pid;
        record.status = agentdocker_core::AgentStatus::Running;
        record
    }

    #[test]
    fn a_name_is_generated_by_provenance_not_by_its_shape() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        // Labelled by its adapter: generated, whatever it looks like.
        let mut labelled = record("anything", "codex", None);
        labelled.spec.labels.insert(
            agentdocker_core::agent::NAME_LABEL.into(),
            agentdocker_core::agent::GENERATED_NAME.into(),
        );
        // An older record: only the exact adapter form from its own pid.
        let by_pid = record("codex-4242", "codex", Some(4242));
        let mut by_session = record("claude-5e55a0d1", "claude-code", None);
        by_session.spec.labels.insert(
            "session_id".into(),
            "5e55a0d1-7c3b-4f2e-9a61-0b4d2c8e7f13".into(),
        );
        // Chosen names that merely look like identifiers stay as chosen.
        let chosen_hex = record("codex-cafe", "codex", Some(4242));
        let chosen_pid_elsewhere = record("codex-4242", "codex", Some(999));
        let chosen = record("reviewer", "codex", Some(1));
        app.agents = vec![
            labelled.clone(),
            by_pid.clone(),
            by_session.clone(),
            chosen_hex.clone(),
            chosen_pid_elsewhere.clone(),
            chosen.clone(),
        ];
        assert!(app.display_name(&labelled).starts_with("Codex"));
        assert!(app.display_name(&by_pid).starts_with("Codex"));
        assert!(app.display_name(&by_session).starts_with("Claude Code · "));
        assert_eq!(app.display_name(&chosen_hex), "codex-cafe");
        assert_eq!(app.display_name(&chosen_pid_elsewhere), "codex-4242");
        assert_eq!(app.display_name(&chosen), "reviewer");
    }

    /// A thread's composer keeps its own draft and alone sets `reply_to`;
    /// a conversation between two agents has no destination from here; the
    /// pane on view is what marks read, never the list a narrow window
    /// shows instead of it.
    /// A conversation draft whose send could not even be queued is told
    /// so at once, so it can be sent again; a draft whose send failed at
    /// the daemon hears the same through the worker.
    #[test]
    fn a_conversation_draft_is_completed_when_its_send_is_refused() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        app.with_conversations(true);
        let mut human = record("user", agentdocker_core::HUMAN_RUNTIME, None);
        human.id = agentdocker_core::AgentId::from("human-id");
        let mut agent = record("codex-1", "codex", Some(1));
        agent.id = agentdocker_core::AgentId::from("agent-a");
        app.agents = vec![human, agent];
        let own = agentdocker_core::ConversationId::dm("human-id", "agent-a");
        let key = own.as_str().to_owned();
        // The worker is gone: the queue refuses everything.
        drop(requests);
        let _ = app.update(Message::ConversationDraft(key.clone(), "hello".into()));
        let _ = app.update(Message::SendConversation(key.clone()));
        let draft = &app.shell.conversation_drafts[&key];
        assert!(draft.sending.is_none(), "not left sending");
        assert!(
            draft
                .error
                .as_deref()
                .is_some_and(|e| e.contains("worker stopped")),
            "{draft:?}"
        );
        assert_eq!(draft.text, "hello", "the words are kept");
        // The worker's answer to a daemon that refused the send.
        messages
            .send(Msg::ConversationSent(key.clone(), Err("refused".into())))
            .unwrap();
        app.drain();
        assert_eq!(
            app.shell.conversation_drafts[&key].error.as_deref(),
            Some("refused")
        );
        assert!(app.shell.conversation_drafts[&key].sending.is_none());
    }

    #[test]
    fn a_thread_has_its_own_draft_and_a_peer_conversation_is_read_only() {
        let (commands, requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        app.with_conversations(true);
        let mut human = record("user", agentdocker_core::HUMAN_RUNTIME, None);
        human.id = agentdocker_core::AgentId::from("human-id");
        let mut agent = record("codex-1", "codex", Some(1));
        agent.id = agentdocker_core::AgentId::from("agent-a");
        let mut other = record("codex-2", "codex", Some(2));
        other.id = agentdocker_core::AgentId::from("agent-b");
        app.agents = vec![human, agent, other];
        let own = agentdocker_core::ConversationId::dm("human-id", "agent-a");
        let peers = agentdocker_core::ConversationId::dm("agent-a", "agent-b");
        assert_eq!(
            app.conversation_destination(own.as_str()).as_deref(),
            Some("agent-a")
        );
        assert_eq!(app.conversation_destination(peers.as_str()), None);

        let root = MessageId::from("root-1".to_owned());
        let key = draft_key(own.as_str(), Some(&root));
        assert_eq!(split_draft_key(&key), (own.as_str(), Some(root.clone())));
        assert_eq!(split_draft_key(own.as_str()), (own.as_str(), None));
        app.screen = Screen::Questions;
        app.shell.conversation = Some(own.as_str().to_owned());
        app.shell.thread = Some(root.clone());
        let _ = app.update(Message::ConversationDraft(
            own.as_str().to_owned(),
            "for the conversation\n日本語".into(),
        ));
        let _ = app.update(Message::ConversationDraft(
            key.clone(),
            "for the thread\ncafé".into(),
        ));
        let _ = app.update(Message::SendConversation(key.clone()));
        let sent = requests
            .try_iter()
            .find_map(|cmd| match cmd {
                Cmd::ConversationSend {
                    draft,
                    to,
                    text,
                    reply_to,
                } => Some((draft, to, text, reply_to)),
                _ => None,
            })
            .expect("the thread's words are sent");
        assert_eq!(sent.0, key);
        assert_eq!(sent.1, "agent-a");
        assert_eq!(sent.2, "for the thread\ncafé");
        assert_eq!(sent.3, Some(root));
        assert_eq!(
            app.shell.conversation_drafts[own.as_str()].text,
            "for the conversation\n日本語",
            "the conversation's own draft is untouched"
        );

        // Narrow, list on view: nothing is marked read; nor behind a thread.
        app.shell.width = 700.0;
        app.shell.inbox_open = false;
        assert!(!app.conversation_pane_visible());
        app.shell.inbox_open = true;
        assert!(
            !app.conversation_pane_visible(),
            "the thread stands in for the pane"
        );
        app.shell.thread = None;
        assert!(app.conversation_pane_visible());
    }

    #[test]
    fn history_marks_read_only_when_the_conversation_is_rendered() {
        for (width, text_size, inbox_open, thread_open, visible) in [
            (1000.0, 14.0, true, true, false),
            (1180.0, 18.0, true, true, false),
            (1000.0, 14.0, true, false, true),
            (1000.0, 14.0, false, true, false),
            (1180.0, 14.0, true, true, true),
            (700.0, 14.0, false, false, false),
            (700.0, 14.0, true, false, true),
        ] {
            let (commands, requests) = queue::channel();
            let (messages, results) = sync_channel(MESSAGE_CAPACITY);
            let mut app = App::bare(commands, results);
            app.screen = Screen::Questions;
            app.shell.width = width;
            app.shell.inbox_open = inbox_open;
            app.shell.thread = thread_open.then(|| MessageId::from("root".to_owned()));
            let room = "channel:unread-fixture".to_owned();
            app.shell.conversation = Some(room.clone());
            app.conversations = vec![agentdocker_core::ConversationSummary {
                conversation: room.clone().into(),
                kind: agentdocker_core::ConversationKind::Channel,
                name: None,
                title: "room".into(),
                members: Vec::new(),
                unread: 1,
                mentions: 0,
                last_seq: Some(7),
                last_at: None,
                last_from: None,
                last_line: None,
            }];
            let _ = app.update(Message::TextSize(text_size));
            messages
                .send(Msg::History(
                    room.clone(),
                    app.history_epoch,
                    vec![agentdocker_core::ArchivedMessage {
                        seq: 7,
                        conversation: room.clone().into(),
                        replies: 0,
                        envelope: agentdocker_core::Envelope::new(
                            "sender",
                            agentdocker_core::Destination::Broadcast,
                            "chat",
                            serde_json::json!({"text":"unread message"}),
                            None,
                            Utc::now(),
                        ),
                    }],
                ))
                .unwrap();
            app.drain();
            let read = requests
                .try_iter()
                .filter_map(|cmd| match cmd {
                    Cmd::MarkRead(conversation, through) => Some((conversation, through)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                read,
                if visible { vec![(room, 7)] } else { vec![] },
                "width={width}, text={text_size}, inbox={inbox_open}, thread={thread_open}"
            );
        }
    }

    /// Narrow with a thread open nothing marks read; paging back keeps every
    /// page up to the daemon's own cap, with the oldest on view moving each
    /// time; a prune drops the archives and the thread, and replies from
    /// before it are not applied after it.
    #[test]
    fn a_hidden_thread_marks_nothing_read_and_the_archive_cache_is_bounded() {
        let (commands, requests) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        app.link.open();
        app.with_conversations(true);
        app.screen = Screen::Questions;
        let room = "channel:abc".to_owned();
        app.shell.conversation = Some(room.clone());
        app.shell.inbox_open = true;
        app.shell.width = 700.0;
        let root = MessageId::from("root".to_owned());
        app.shell.thread = Some(root.clone());
        assert!(
            !app.conversation_pane_visible(),
            "a thread stands in for the pane"
        );
        let archived = |seq: u64| agentdocker_core::ArchivedMessage {
            seq,
            conversation: agentdocker_core::ConversationId::from(room.clone()),
            envelope: agentdocker_core::Envelope::new(
                "a",
                agentdocker_core::Destination::Broadcast,
                "chat",
                serde_json::json!({ "text": format!("{seq}") }),
                None,
                Utc::now(),
            ),
            replies: 0,
        };
        app.conversations = vec![agentdocker_core::ConversationSummary {
            conversation: agentdocker_core::ConversationId::from(room.clone()),
            kind: agentdocker_core::ConversationKind::Channel,
            name: None,
            title: "room".into(),
            members: Vec::new(),
            unread: 3,
            mentions: 0,
            last_seq: Some(3),
            last_at: None,
            last_from: None,
            last_line: None,
        }];
        let epoch = app.history_epoch;
        messages
            .send(Msg::History(
                room.clone(),
                epoch,
                (1..=3).map(archived).collect(),
            ))
            .unwrap();
        app.drain();
        assert!(
            !requests
                .try_iter()
                .any(|cmd| matches!(cmd, Cmd::MarkRead(..))),
            "nothing is read behind a thread"
        );
        assert!(
            app.history_complete.contains(&room),
            "a short page is the whole archive"
        );

        // Paging back: each earlier page stays and the oldest on view moves,
        // all the way to the daemon's cap, where nothing earlier remains.
        let big = "channel:big".to_owned();
        let pages = HISTORY_KEEP as u64 / HISTORY_PAGE as u64;
        let base = pages * HISTORY_PAGE as u64;
        let full: Vec<_> = (base..base + HISTORY_PAGE as u64).map(archived).collect();
        messages
            .send(Msg::History(big.clone(), epoch, full))
            .unwrap();
        app.drain();
        for page in 0..pages - 1 {
            let before = app.history[&big].first().unwrap().seq;
            let start = base - (page + 1) * HISTORY_PAGE as u64;
            let earlier: Vec<_> = (start..start + HISTORY_PAGE as u64).map(archived).collect();
            messages
                .send(Msg::HistoryEarlier(big.clone(), epoch, earlier))
                .unwrap();
            app.drain();
            assert_eq!(app.history[&big].first().unwrap().seq, start);
            assert!(app.history[&big].first().unwrap().seq < before);
            assert!(!app.history_complete.contains(&big));
        }
        assert_eq!(app.history[&big].len(), HISTORY_KEEP);
        assert_eq!(
            app.history[&big].last().unwrap().seq,
            base + HISTORY_PAGE as u64 - 1
        );
        // The daemon's cap is reached: the page before is empty, and the
        // archive is complete.
        messages
            .send(Msg::HistoryEarlier(big.clone(), epoch, Vec::new()))
            .unwrap();
        app.drain();
        assert!(app.history_complete.contains(&big));
        assert_eq!(app.history[&big].len(), HISTORY_KEEP);

        // A prune: archives and the thread go, the open ones are asked for
        // again, and replies from before the prune are dropped.
        app.thread = Some((archived(3), Vec::new()));
        app.on_event(agentdocker_core::Event {
            seq: 1,
            at: Utc::now(),
            kind: EventKind::MessagesPruned { removed: 5 },
        });
        assert!(app.history.is_empty() && app.history_complete.is_empty());
        assert!(app.thread.is_none());
        assert!(
            requests
                .try_iter()
                .any(|cmd| matches!(cmd, Cmd::Thread(_, e) if e == epoch + 1))
        );
        messages
            .send(Msg::History(
                room.clone(),
                epoch,
                (1..=3).map(archived).collect(),
            ))
            .unwrap();
        messages
            .send(Msg::HistoryEarlier(big.clone(), epoch, vec![archived(9)]))
            .unwrap();
        messages
            .send(Msg::Thread(epoch, archived(3), Vec::new()))
            .unwrap();
        app.drain();
        assert!(app.history.is_empty(), "a reply from before the prune");
        assert!(app.thread.is_none());
        // The root itself was pruned: the thread closes.
        messages
            .send(Msg::ThreadGone(root.clone(), epoch + 1))
            .unwrap();
        app.drain();
        assert!(app.shell.thread.is_none());
    }

    /// The window's names are the naming module's: the tool, with the
    /// session's own id in company, never the branch. The rules themselves
    /// are tested there.
    #[test]
    fn sessions_are_named_by_tool_and_their_own_id() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let now = Utc::now();
        let mut first = record("codex-1111", "codex", Some(1111));
        first.id = agentdocker_core::AgentId::from("6f1c2a9b3d7e4c5f8a0b1c2d3e4f5a6b");
        first.created_at = now;
        first.vcs = Some(agentdocker_core::VcsState {
            branch: Some("main".into()),
            head: None,
            dirty: None,
            updated_at: now,
        });
        let mut second = record("codex-2222", "codex", Some(2222));
        second.id = agentdocker_core::AgentId::from("9b8a7c6d5e4f40312a1b2c3d4e5f6a7b");
        second.created_at = now + chrono::Duration::seconds(1);
        app.agents = vec![second.clone(), first.clone()];
        let first_name = format!("Codex · {}", naming::word_for(first.id.as_str()));
        let second_name = format!("Codex · {}", naming::word_for(second.id.as_str()));
        assert_ne!(first_name, second_name);
        assert_eq!(app.display_name(&first), first_name);
        assert_eq!(app.display_name(&second), second_name);
        first.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
        app.agents = vec![second.clone(), first.clone()];
        assert_eq!(app.display_name(&second), second_name, "nobody is renamed");
        app.agents = vec![first.clone()];
        assert_eq!(
            app.display_name(&first),
            first_name,
            "alone, the same name: it never depends on company"
        );
    }

    #[test]
    fn journal_lines_are_attributed_by_agent_id_not_by_name() {
        let (commands, _requests) = queue::channel();
        let (_messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(commands, results);
        let now = Utc::now();
        let mut older = record("codex-1", "codex", Some(1));
        older.created_at = now;
        let mut newer = record("codex-2", "codex", Some(2));
        newer.id = agentdocker_core::AgentId::from("newer-id");
        newer.created_at = now + chrono::Duration::seconds(1);
        app.agents = vec![older.clone(), newer.clone()];
        let entry: agentdocker_core::JournalEntry = serde_json::from_value(serde_json::json!({
            "project": "p", "seq": 7, "at": now, "agent": newer.id.as_str(), "agent_name": "codex-2",
            "kind": "note", "summary": "done", "summary_source": "explicit"
        }))
        .unwrap();
        let line = app.journal_author(&entry);
        assert!(
            line.contains(&format!("Codex · {}", naming::word_for("newer-id"))),
            "{line}"
        );
        assert!(!line.contains("codex-2"), "{line}");
        // A line whose author is not on record is left as it is.
        let unknown: agentdocker_core::JournalEntry = serde_json::from_value(serde_json::json!({
            "project": "p", "seq": 8, "at": now, "agent": "nobody", "agent_name": "codex-2",
            "kind": "note", "summary": "done", "summary_source": "explicit"
        }))
        .unwrap();
        assert!(app.journal_author(&unknown).contains("codex-2"));
        assert_eq!(app.name_of("nobody"), "an unknown session");
    }

    #[test]
    fn pause_readiness_notice_uses_unreached_wording_for_single_and_multiple_sessions() {
        use agentdocker_core::{AgentId, RecipientReadiness, SendIssue, SendReadiness};

        assert_eq!(
            App::pause_readiness_notice(&SendReadiness {
                recipients: 1,
                needs_attention: 0,
                details: Vec::new(),
            }),
            None
        );

        let one = RecipientReadiness {
            agent: AgentId::from("codex-a"),
            name: "codex-a".into(),
            runtime: "codex".into(),
            issue: SendIssue::NoReceiver,
            resume_session: None,
            fix: Some(agentdocker_core::readiness::interrupt_turn_fix(&record(
                "codex-a",
                "codex",
                Some(42),
            ))),
        };
        let single = App::pause_readiness_notice(&SendReadiness {
            recipients: 1,
            needs_attention: 1,
            details: vec![one.clone()],
        })
        .unwrap();
        assert!(
            single.starts_with("Paused · codex-a has not been told ("),
            "{single}"
        );

        let two = RecipientReadiness {
            agent: AgentId::from("claude-b"),
            name: "claude-b".into(),
            runtime: "claude-code".into(),
            ..one
        };
        let multi = App::pause_readiness_notice(&SendReadiness {
            recipients: 2,
            needs_attention: 2,
            details: vec![
                RecipientReadiness {
                    agent: AgentId::from("codex-a"),
                    name: "codex-a".into(),
                    runtime: "codex".into(),
                    ..two.clone()
                },
                two,
            ],
        })
        .unwrap();
        assert!(
            multi.starts_with("Paused · 2 sessions have not been told: codex-a ("),
            "{multi}"
        );

        let omitted = App::pause_readiness_notice(&SendReadiness {
            recipients: 2,
            needs_attention: 2,
            details: Vec::new(),
        })
        .unwrap();
        assert_eq!(omitted, "Paused · 2 sessions have not been told.");
    }

    #[test]
    fn routine_working_heartbeat_refreshes_in_place_without_daemon_roundtrip() {
        let (tx_cmd, commands) = queue::channel();
        let (messages, results) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(tx_cmd, results);
        let worker = record("worker-1", "codex", Some(100));
        let id = worker.id.clone();
        let id_str = id.to_string();
        let t0 = Utc::now() - chrono::Duration::seconds(30);
        let t1 = Utc::now();
        app.agents.push(worker);
        app.activity
            .insert(id_str.clone(), Activity::Working { since: t0 });
        for _ in commands.try_iter() {}

        // Routine Working heartbeat while already live & Working: updates
        // timestamp in place without queueing Cmd::Agents or Cmd::Activity.
        messages
            .send(Msg::Event(Box::new(agentdocker_core::Event {
                seq: 1,
                at: t1,
                kind: EventKind::AgentActivityReported {
                    agent: id.clone(),
                    observation: agentdocker_core::ActivityObservation {
                        activity: agentdocker_core::ReportedActivity::Working,
                        observed_at: t1,
                        reason: None,
                        detail: None,
                        source: None,
                        evidence: None,
                        tool: None,
                        turn_end: None,
                    },
                },
            })))
            .unwrap();
        app.drain();
        assert_eq!(
            app.activity.get(&id_str),
            Some(&Activity::Working { since: t1 })
        );
        assert!(
            commands.try_iter().next().is_none(),
            "routine Working heartbeat should not trigger redundant refreshes"
        );

        // Transition to Waiting(Permission) must still refresh immediately.
        let t2 = Utc::now();
        messages
            .send(Msg::Event(Box::new(agentdocker_core::Event {
                seq: 2,
                at: t2,
                kind: EventKind::AgentActivityReported {
                    agent: id,
                    observation: agentdocker_core::ActivityObservation {
                        activity: agentdocker_core::ReportedActivity::Waiting,
                        observed_at: t2,
                        reason: Some(agentdocker_core::WaitReason::Permission),
                        detail: Some("Bash: git status".into()),
                        source: None,
                        evidence: None,
                        tool: None,
                        turn_end: None,
                    },
                },
            })))
            .unwrap();
        app.drain();
        let queued: Vec<_> = commands.try_iter().collect();
        assert!(queued.iter().any(|c| matches!(c, Cmd::Agents)));
        assert!(queued.iter().any(|c| matches!(c, Cmd::Activity)));
    }
}
