//! Process supervision for managed agents, through a session owner.
//!
//! The daemon no longer holds a managed agent's child itself. Each `run`
//! starts a [session owner](crate::owner): a small process that prepares
//! the command behind the launch gate, owns the child, its terminal or
//! pipes and its log, and serves this daemon on the agent's session socket.
//! What this module keeps is the daemon's side of that conversation — the
//! controller — behind the same shape the rest of the daemon always used:
//! a [`Spawned`] with the child's identity, a stop handle, an optional
//! [`Session`] for `attach`, `activate` once the launch record is durable,
//! and `supervise` until the exit is recorded.
//!
//! Because the owner outlives the daemon, a daemon that restarts finds the
//! owner still there and reattaches (`reattach`) instead of relaunching.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use crate::sync::lock;
use std::time::Duration;

#[cfg(unix)]
use agentdocker_core::session::socket_path;
use agentdocker_core::session::{
    ExitReport, FORMAT, OwnerCommand, OwnerHello, OwnerReport, SessionOwner, Unacknowledged,
    endpoint, exit_path,
};
use agentdocker_core::{AgentId, AgentRecord, AgentStatus};
use agentdocker_host::ipc::{OwnedReadHalf, OwnedWriteHalf, Stream};
use anyhow::Context;
use chrono::Utc;
#[cfg(unix)]
use nix::sys::signal::kill;
#[cfg(unix)]
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch};

use crate::daemon::{Daemon, Ended, Supervision};
use crate::owner::Launch;

/// How long an owner may take to bind its socket and report the prepared
/// child. The launch gate's own deadline is shorter.
const OWNER_READY_WITHIN: Duration = Duration::from_secs(10);

/// The largest window a managed agent's screen is drawn at, whatever a
/// client asks the terminal to be: drawing allocates every cell at once,
/// and the judge reads only the bottom lines at the real width.
pub(crate) const SCREEN_COLS: u16 = 500;
pub(crate) const SCREEN_ROWS: u16 = 200;

/// What a client attaching late is shown before the live stream: enough
/// to see where the agent got to, not its whole history — the log has
/// that.
const SCROLLBACK: usize = 64 * 1024;

/// How the daemon runs an owner: as its own process (production), or as a
/// task in this process (tests, where the daemon binary is not on hand).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerMode {
    Process(std::path::PathBuf),
    InProcess,
}

impl OwnerMode {
    /// The daemon's own executable runs owners; tests keep them in-process.
    pub fn detect() -> Self {
        if cfg!(test) || std::env::var_os("AGENTDOCKER_OWNER_IN_PROCESS").is_some() {
            return Self::InProcess;
        }
        match std::env::current_exe() {
            Ok(path) => Self::Process(path),
            Err(_) => Self::InProcess,
        }
    }
}

enum OwnerLink {
    Process(std::process::Child),
    InProcess(tokio::task::JoinHandle<anyhow::Result<i32>>),
    /// Reattached after a daemon restart: the owner is nobody's child here.
    Detached,
}

/// Longest report line accepted from an owner: a scrollback replay is at
/// most 64 KiB of bytes rendered as JSON numbers, well under this.
const MAX_REPORT_BYTES: usize = 1024 * 1024;
/// How long one write to an owner may block before the link is dead.
const WRITE_WITHIN: Duration = Duration::from_secs(5);

struct Controller {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    /// A report read so far: kept across a cancelled read, so a frame split
    /// by another select branch winning resumes where it stopped.
    partial: Vec<u8>,
}

impl Controller {
    async fn connect(socket: &Path, within: Duration) -> anyhow::Result<Self> {
        let deadline = tokio::time::Instant::now() + within;
        let stream = loop {
            match Stream::connect(socket).await {
                Ok(stream) => break stream,
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    return Err(error).with_context(|| {
                        format!("session owner at {} did not answer", socket.display())
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            partial: Vec::new(),
        })
    }

    async fn send(&mut self, command: &OwnerCommand) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(command)?;
        line.push(b'\n');
        tokio::time::timeout(WRITE_WITHIN, self.writer.write_all(&line))
            .await
            .context("session owner stopped reading")?
            .context("session owner connection closed")
    }

    /// One line, bounded; `None` at EOF. Cancel-safe: bytes already read
    /// stay in `partial` until a whole frame is parsed.
    async fn line(&mut self) -> anyhow::Result<Option<String>> {
        read_frame(&mut self.reader, &mut self.partial, MAX_REPORT_BYTES)
            .await
            .context("session owner report")
    }

    async fn hello(&mut self) -> anyhow::Result<OwnerHello> {
        let line = tokio::time::timeout(WRITE_WITHIN, self.line())
            .await
            .context("session owner did not say hello in time")??
            .context("session owner closed before its hello")?;
        let hello: OwnerHello = serde_json::from_str(&line).context("malformed owner hello")?;
        anyhow::ensure!(hello.format == FORMAT, "unknown session owner format");
        Ok(hello)
    }

    async fn next(&mut self) -> anyhow::Result<Option<OwnerReport>> {
        loop {
            let Some(line) = self.line().await? else {
                return Ok(None);
            };
            match serde_json::from_str::<OwnerReport>(&line) {
                Ok(report) => return Ok(Some(report)),
                // A newer owner may say things this daemon does not know;
                // that is not a reason to abandon the child.
                Err(_) => continue,
            }
        }
    }
}

pub struct Spawned {
    pub pid: u32,
    pub process_started_at: chrono::DateTime<Utc>,
    /// The owner process, recorded on the agent so a restarted daemon can
    /// find it again.
    pub owner: SessionOwner,
    link: OwnerLink,
    controller: Controller,
    launch_error: Option<String>,
    /// How a launch that was not activated ended, where the owner's exit
    /// report proves it (its program never began).
    launch_ending: Option<agentdocker_core::RunEnd>,
    activated: bool,
    pub control: watch::Sender<Option<bool>>,
    stop: watch::Receiver<Option<bool>>,
    /// The daemon's end of the agent's terminal, when it was given one.
    pub session: Option<Session>,
    /// What the session's clients send, relayed to the owner by `supervise`.
    keystrokes: Option<mpsc::Receiver<Vec<u8>>>,
    resizes: Option<mpsc::Receiver<(u16, u16)>>,
    /// Where relayed output goes.
    output: Option<broadcast::Sender<Vec<u8>>>,
    scrollback: Option<Arc<std::sync::Mutex<VecDeque<u8>>>>,
    /// Bytes of output already relayed into the scrollback; an `Attach`
    /// after a reattach asks for what follows.
    relayed: u64,
}

/// A managed agent's terminal, as the daemon presents it: what it prints,
/// what can be typed at it, how big its window is, and what it printed
/// just before you looked. The bytes come from the owner; the shape is
/// the one `attach` always used.
#[derive(Clone)]
pub struct Session {
    /// Only the relay owns the sender. An attached client must not keep
    /// its own output stream alive after the terminal reaches EOF.
    output: broadcast::WeakSender<Vec<u8>>,
    /// Keystrokes on their way to the agent.
    pub input: mpsc::Sender<Vec<u8>>,
    resize: mpsc::Sender<(u16, u16)>,
    scrollback: Arc<std::sync::Mutex<VecDeque<u8>>>,
    /// The window size last asked for, so the screen can be drawn as the
    /// agent drew it, bounded by [`SCREEN_COLS`] and [`SCREEN_ROWS`]; a
    /// terminal nobody sized is the classic 80 by 24.
    size: Arc<std::sync::Mutex<(u16, u16)>>,
    /// Timestamp of the latest user `AttachInput` byte, stamped before
    /// queueing onto `input` so Surface A's PTY wake gate sees typing with
    /// zero channel lag (`D2`).
    last_user_input: Arc<std::sync::Mutex<Option<chrono::DateTime<Utc>>>>,
}

impl Session {
    pub fn note_user_input(&self, at: chrono::DateTime<Utc>) {
        let mut guard = self
            .last_user_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(guard.map_or(at, |prev| prev.max(at)));
    }

    pub fn latest_user_input(&self) -> Option<chrono::DateTime<Utc>> {
        *self
            .last_user_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tell the terminal its window changed, so full-screen agents relay
    /// out and get `SIGWINCH`.
    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.resize
            .try_send((cols, rows))
            .map_err(|_| std::io::Error::other("terminal is not accepting resizes"))?;
        if cols > 0 && rows > 0 {
            *self
                .size
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                (cols.min(SCREEN_COLS), rows.min(SCREEN_ROWS));
        }
        Ok(())
    }

    /// What the agent printed lately, as bytes, and the window it printed
    /// into: enough to draw its screen as it stands.
    pub fn screen(&self) -> (Vec<u8>, (u16, u16)) {
        let bytes = lock(&self.scrollback).iter().copied().collect();
        let size = *self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (bytes, size)
    }

    /// What to show now, and what comes next, taken together under one
    /// lock so a byte cannot fall between them or arrive twice.
    pub fn attach(&self) -> (Vec<u8>, broadcast::Receiver<Vec<u8>>) {
        let history = lock(&self.scrollback);
        let seen: Vec<u8> = history.iter().copied().collect();
        let live = self
            .output
            .upgrade()
            .map(|output| output.subscribe())
            .unwrap_or_else(|| broadcast::channel(1).1);
        drop(history);
        (seen, live)
    }
}

/// A run built by hand with the far end of its owner connection, for a
/// test of what a supervision does: as a launch leaves it before it is let
/// go (nothing activated, so its supervision stops it and ends at once),
/// or activated, as a reattachment finds it.
#[cfg(test)]
pub(crate) async fn spawned_for_test(
    owner: SessionOwner,
    pid: u32,
    started_at: chrono::DateTime<Utc>,
    activated: bool,
) -> (Spawned, Stream) {
    let (stream, peer) = agentdocker_host::ipc::pair().await.unwrap();
    let (reader, writer) = stream.into_split();
    let (control, stop) = watch::channel(None);
    let spawned = Spawned {
        pid,
        process_started_at: started_at,
        owner,
        link: OwnerLink::Detached,
        controller: Controller {
            reader: BufReader::new(reader),
            writer,
            partial: Vec::new(),
        },
        launch_error: (!activated).then(|| "command could not be launched".into()),
        launch_ending: (!activated).then_some(agentdocker_core::RunEnd::NeverStarted),
        activated,
        control,
        stop,
        session: None,
        keystrokes: None,
        resizes: None,
        output: None,
        scrollback: None,
        relayed: 0,
    };
    (spawned, peer)
}

#[cfg(test)]
impl Spawned {
    /// With a terminal of its own, as a run that was given one has.
    pub(crate) fn with_session_for_test(mut self, session: Session) -> Self {
        self.session = Some(session);
        self
    }

    /// With its owner a child process of this one, as a launch's is.
    pub(crate) fn with_owner_process_for_test(mut self, owner: std::process::Child) -> Self {
        self.link = OwnerLink::Process(owner);
        self
    }
}

/// The commands an owner was sent, read from the far end of its
/// connection until it closes or goes quiet.
#[cfg(test)]
pub(crate) async fn sent_for_test(peer: Stream) -> Vec<OwnerCommand> {
    let (reader, _writer) = peer.into_split();
    let mut reader = BufReader::new(reader);
    let mut partial = Vec::new();
    let mut sent = Vec::new();
    while let Ok(Ok(Some(frame))) = tokio::time::timeout(
        Duration::from_millis(500),
        read_frame(&mut reader, &mut partial, 64 * 1024),
    )
    .await
    {
        sent.push(serde_json::from_str(&frame).unwrap());
    }
    sent
}

#[cfg(test)]
impl Session {
    /// A terminal nothing is behind, for a test that only asks whose it is.
    pub(crate) fn for_test() -> Self {
        Session {
            output: broadcast::channel(1).0.downgrade(),
            input: mpsc::channel(1).0,
            resize: mpsc::channel(1).0,
            scrollback: Arc::default(),
            size: Arc::new(std::sync::Mutex::new((80, 24))),
            last_user_input: Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

/// The command a record runs: its launch command, except that an
/// Antigravity CLI session that has learned its conversation resumes it
/// (`--conversation`) rather than starting another with its first prompt
/// again. One that never learned one was never told its first prompt.
/// Any session-only `--settings` (a card's trusted worktree, or the
/// person's tool opt-in) is built fresh from the person's current agy
/// settings here rather than kept in `spec.command`.
fn command_of(daemon: &Daemon, record: &AgentRecord) -> anyhow::Result<Vec<String>> {
    let conversation = record
        .conversation
        .clone()
        .or_else(|| record.spec.labels.get("session_id").cloned());
    if record.spec.runtime == "antigravity"
        && agentdocker_core::identity::is_managed_antigravity_wrapper(&record.spec.command)
    {
        // Managed `agentdocker agy --managed-program <agy> -- <agy-args...>`
        // builds fresh `--settings` for the child `agy` itself after checking
        // `record.spec.allow_agentdocker_tools`, `record.trust_worktree`, and
        // `launched_by=user`, so do not splice `--settings` ahead of `agy`.
        // Update `--conversation` inside the child argument tail if the
        // session moved to a newer conversation (`/clear`).
        let mut command = record.spec.command.clone();
        if let Some(conversation) = conversation
            && let Some(sep) = command.iter().position(|word| word == "--")
        {
            let mut synthetic = vec!["agy".to_owned()];
            synthetic.extend(command[sep + 1..].iter().cloned());
            let updated =
                agentdocker_core::runtime::antigravity_relaunch(&synthetic, &conversation);
            command.truncate(sep + 1);
            command.extend(updated.into_iter().skip(1));
        }
        return Ok(command);
    }
    let base = match conversation {
        Some(conversation) if record.spec.runtime == "antigravity" => {
            agentdocker_core::runtime::antigravity_relaunch(&record.spec.command, &conversation)
        }
        _ => record.spec.command.clone(),
    };
    let worktree = record
        .trust_worktree
        .then_some(record.spec.workdir.as_deref())
        .flatten();
    daemon
        .antigravity_session_command(&record.spec, worktree, &base)
        .map_err(|refusal| match *refusal {
            agentdocker_core::Response::Error { message, .. } => anyhow::anyhow!("{message}"),
            other => anyhow::anyhow!("antigravity session refused: {other:?}"),
        })
}

fn launch_for(daemon: &Daemon, record: &AgentRecord) -> anyhow::Result<Launch> {
    Ok(Launch {
        format: FORMAT,
        agent: record.id.clone(),
        name: record.spec.name.clone(),
        command: command_of(daemon, record)?,
        env: record.spec.env.clone(),
        workdir: record.spec.workdir.clone(),
        tty: record.spec.tty,
        home: daemon.home.clone(),
        socket: daemon.socket.clone(),
        log: daemon.log_path(&record.id),
    })
}

/// Start an owner for the agent's command and learn the prepared child's
/// identity. The command does not run until [`Spawned::activate`].
/// Why a prepared command never ran: it was stopped before it was let go,
/// or it ended before the owner reported it running (its program could
/// not be executed). Any other activation failure may come after the
/// command started.
#[derive(Debug)]
pub enum NotActivated {
    Stopped,
    Exited(String),
}

impl std::fmt::Display for NotActivated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("launch was stopped before activation"),
            Self::Exited(status) => write!(f, "command exited before it was activated: {status}"),
        }
    }
}

impl std::error::Error for NotActivated {}

pub async fn spawn(daemon: &Daemon, record: &AgentRecord) -> anyhow::Result<Spawned> {
    anyhow::ensure!(!record.spec.command.is_empty(), "empty command");
    daemon.validate_native_launch(record)?;
    let launch = launch_for(daemon, record)?;
    let socket = endpoint(&daemon.home, &record.id);
    // The address is this launch's alone before an owner is started at
    // it: no earlier run's owner still serves there, and no stale exit
    // file is left to be read as this launch's exit.
    vacated(&daemon.home, &record.id).await?;
    let link = match daemon.owner_mode() {
        OwnerMode::InProcess => OwnerLink::InProcess(tokio::spawn(crate::owner::serve(launch))),
        OwnerMode::Process(executable) => {
            // The daemon's own program, as the daemon: through its `agentd`
            // name, or as `agentdocker daemon run` when it has none.
            let mut command = agentdocker_host::program::invocation(
                &executable,
                agentdocker_host::program::Role::Daemon,
            )
            .command();
            agentdocker_host::command::without_session(&mut command);
            command
                .arg("--session-owner")
                .env("AGENTDOCKER_HOME", &daemon.home)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::inherit());
            // Its own group: a signal meant for a managed agent's group,
            // or for the daemon's, must never reach the owner. On Windows
            // that is a detached process in its own group, holding none of
            // the daemon's handles.
            agentdocker_host::command::detach(&mut command);
            let mut child = command.spawn().context("cannot start the session owner")?;
            let mut stdin = child.stdin.take().expect("piped");
            let text = serde_json::to_vec(&launch)?;
            tokio::task::spawn_blocking(move || {
                use std::io::Write;
                stdin.write_all(&text).and_then(|()| stdin.flush())
            })
            .await?
            .context("cannot hand the launch to the session owner")?;
            OwnerLink::Process(child)
        }
    };
    let mut controller = Controller::connect(&socket, OWNER_READY_WITHIN).await?;
    let hello = controller.hello().await?;
    let child = hello
        .child
        .clone()
        .context("session owner reported no prepared child")?;
    daemon.validate_native_launch(record)?;
    let owner = SessionOwner {
        pid: hello.owner_pid,
        started_at: hello.owner_started_at,
    };
    let (control, stop) = watch::channel(None);
    let mut spawned = Spawned {
        pid: child.pid,
        process_started_at: child.started_at,
        owner,
        link,
        controller,
        launch_error: None,
        launch_ending: None,
        activated: false,
        control,
        stop,
        session: None,
        keystrokes: None,
        resizes: None,
        output: None,
        scrollback: None,
        relayed: 0,
    };
    if child.tty {
        spawned.open_session();
    }
    Ok(spawned)
}

/// How long a launch waits for the owner of an earlier run of its agent id
/// to leave the id's address: as long as a new owner would wait for the
/// id's lock itself.
const VACATED_WITHIN: Duration = Duration::from_secs(5);

/// Before an owner is started for `agent`: nobody serves at the id's
/// address, and no exit report of an earlier run is left there.
///
/// An owner holds the id's lock for as long as it lives and is bound to
/// the id's socket for as long. One whose run has ended and that waits to
/// be acknowledged is still there: a launch that started its own owner
/// meanwhile would connect to the earlier one, which answers as the owner
/// of the run that ended and reports that run's exit again, while the new
/// owner gives up on the lock. So the launch waits for the lock to be
/// free, which is the earlier owner gone (the daemon that opens lets go
/// the ones a daemon before it left waiting, [`acknowledge_owner`]), and
/// is refused where it does not come free: nothing is started and nothing
/// connected to. The stale report is removed while the lock is held here,
/// so not under an owner that might be writing it; if it cannot be
/// cleared, nothing launches. Where there is no lock there never was an
/// owner at this id, or a stopping daemon's sweep found none.
async fn vacated(home: &Path, agent: &AgentId) -> anyhow::Result<()> {
    let lock_path = socket_path(home, agent).with_extension("lock");
    let clear = || match std::fs::remove_file(exit_path(home, agent)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("cannot clear a stale exit report"),
    };
    let deadline = tokio::time::Instant::now() + VACATED_WITHIN;
    loop {
        match agentdocker_host::lock::try_exclusive_present(&lock_path) {
            Ok(Some(held)) if holds_name(&held, &lock_path) => {
                let cleared = clear();
                drop(held);
                return cleared;
            }
            // Won on a file the name no longer has: it excludes nobody,
            // and is taken again.
            Ok(Some(_)) => {}
            // An owner holds it.
            Ok(None) => {}
            // No lock to hold, or one that cannot be read: nothing says an
            // owner is here, and a new one finds out for itself.
            Err(_) => return clear(),
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "another session owner holds this agent: the owner of an earlier run has not left"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// One newline-delimited frame from `reader`, accumulating into `partial`
/// so a read cancelled mid-frame loses nothing: the next call continues.
/// `None` at a clean EOF; an EOF mid-frame or a frame past `max` is an
/// error. Shared by both ends of the owner wire.
pub(crate) async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    partial: &mut Vec<u8>,
    max: usize,
) -> anyhow::Result<Option<String>> {
    loop {
        if let Some(end) = partial.iter().position(|b| *b == b'\n') {
            let frame = partial.drain(..=end).collect::<Vec<u8>>();
            let text = String::from_utf8(frame[..frame.len() - 1].to_vec())
                .context("frame is not UTF-8")?;
            return Ok(Some(text));
        }
        anyhow::ensure!(partial.len() <= max, "frame exceeds {max} bytes");
        let budget = (max + 1 - partial.len()) as u64;
        let read = reader.take(budget).read_until(b'\n', partial).await?;
        if read == 0 {
            anyhow::ensure!(partial.is_empty(), "connection closed mid-frame");
            return Ok(None);
        }
    }
}

/// Whether the recorded owner process is still the one that was recorded:
/// same pid, same birth. A recycled pid is not an owner.
pub(crate) fn owner_alive(owner: &SessionOwner) -> bool {
    agentdocker_host::procinfo::start_time(owner.pid) == Some(owner.started_at)
}

/// The exit report at `path`, only if it is this agent's, from this owner,
/// about this child. Anything else is another generation's and is left
/// where it is, unread.
fn read_exit_file(
    path: &Path,
    agent: &AgentId,
    owner: &SessionOwner,
    child_pid: u32,
    child_started_at: chrono::DateTime<Utc>,
) -> Option<ExitReport> {
    let text = std::fs::read(path).ok()?;
    let report: ExitReport = serde_json::from_slice(&text).ok()?;
    let bound = report.agent == *agent
        && report.owner == *owner
        && report.child.pid == child_pid
        && report.child.started_at == child_started_at;
    if !bound {
        tracing::warn!(agent = %agent, path = %path.display(), "exit report belongs to another generation; ignored");
        return None;
    }
    Some(report)
}

/// Check that the owner answering on the socket is the one on the record,
/// holding the child on the record. Anything else is a stranger.
fn validate_identity(
    hello: &OwnerHello,
    agent: &AgentId,
    owner: &SessionOwner,
    child_pid: u32,
    child_started_at: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        hello.agent == *agent,
        "session owner serves a different agent"
    );
    anyhow::ensure!(
        hello.owner_pid == owner.pid && hello.owner_started_at == owner.started_at,
        "session owner identity differs from the record"
    );
    let child = hello.child.as_ref().context("owner has no child")?;
    anyhow::ensure!(
        child.pid == child_pid && child.started_at == child_started_at,
        "session owner holds a different child than the record"
    );
    Ok(())
}

/// Find an owner that outlived the previous daemon and take its child
/// back under supervision. The exit file answers for an owner that has
/// already finished. Identities are checked against the record: a
/// recycled owner pid or a different child is refused.
pub async fn reattach(daemon: &Daemon, record: &AgentRecord) -> anyhow::Result<Reattached> {
    let socket = endpoint(&daemon.home, &record.id);
    let exit = exit_path(&daemon.home, &record.id);
    let owner = record
        .owner
        .clone()
        .context("record has no session owner")?;
    let child_pid = record.pid.context("record has no child pid")?;
    let child_started_at = record
        .process_started_at
        .context("record has no child birth")?;
    if let Some(report) = read_exit_file(&exit, &record.id, &owner, child_pid, child_started_at) {
        // Finished while nobody watched; the owner may still be waiting to
        // hear that this was recorded.
        return Ok(Reattached::Exited(report));
    }
    anyhow::ensure!(
        owner_alive(&owner),
        "session owner process is gone without an exit report"
    );
    let mut controller = Controller::connect(&socket, Duration::from_millis(500)).await?;
    let hello = controller.hello().await?;
    validate_identity(&hello, &record.id, &owner, child_pid, child_started_at)?;
    let child = hello.child.clone().expect("validated");
    let (control, stop) = watch::channel(None);
    let mut spawned = Spawned {
        pid: child.pid,
        process_started_at: child.started_at,
        owner,
        link: OwnerLink::Detached,
        controller,
        launch_error: None,
        launch_ending: None,
        activated: false,
        control,
        stop,
        session: None,
        keystrokes: None,
        resizes: None,
        output: None,
        scrollback: None,
        relayed: 0,
    };
    if child.tty {
        spawned.open_session();
        // Show what it printed while nobody was looking.
        spawned
            .controller
            .send(&OwnerCommand::Attach { after: 0 })
            .await?;
    }
    spawned.activated = hello.activated;
    if !hello.activated {
        // A launch the old daemon never authorised: its record was never
        // committed as running either, so deny it rather than guess.
        spawned
            .controller
            .send(&OwnerCommand::Stop { force: true })
            .await?;
    }
    Ok(Reattached::Running(Box::new(spawned)))
}

pub enum Reattached {
    Running(Box<Spawned>),
    Exited(ExitReport),
}

/// A recovered exit is already durable before this runs. An available owner
/// can retire immediately; a slow owner must not delay recovery of other agents.
/// Keep the report if acknowledgement or cleanup cannot be completed safely.
pub(crate) async fn acknowledge_recovered_exit(home: std::path::PathBuf, report: ExitReport) {
    if owner_alive(&report.owner)
        && let Err(error) = acknowledge(&home, &report).await
    {
        tracing::warn!(agent = %report.agent, %error, "recovered exit is durable but owner acknowledgement failed; report kept");
        return;
    }
    retire_report(&home, &report).await;
}

/// Tell the owner that saved `report` it may go: connect to its address,
/// and acknowledge only the owner and child the report names.
async fn acknowledge(home: &Path, report: &ExitReport) -> anyhow::Result<()> {
    let socket = endpoint(home, &report.agent);
    let mut controller = Controller::connect(&socket, Duration::from_millis(500)).await?;
    let hello = controller.hello().await?;
    validate_identity(
        &hello,
        &report.agent,
        &report.owner,
        report.child.pid,
        report.child.started_at,
    )?;
    controller.send(&OwnerCommand::Acknowledge).await
}

/// The report the run `owed` names left at its address, if one is there.
/// Another generation's is not read as it.
fn saved_report(home: &Path, owed: &Unacknowledged) -> Option<ExitReport> {
    let text = std::fs::read(exit_path(home, &owed.agent)).ok()?;
    let report: ExitReport = serde_json::from_slice(&text).ok()?;
    owed.reported_by(&report).then_some(report)
}

/// Let go an owner whose run's exit is on the record, found by what the
/// store kept of it ([`Unacknowledged`]) and not by the agent's record,
/// which may have been relaunched or removed since: the path of a daemon
/// that reopens, and of an exit recovered from its report.
///
/// An owner that still lives is acknowledged for the report it saved,
/// and only for that: one with no report has not finished, or lost it,
/// and an acknowledgement ahead of the report would let it leave without
/// writing one. Nor is its address opened unless it was free to open
/// when this was decided (`address_free`: the agent id was not running
/// again): the address of an id that runs is that run's, whose owner
/// takes whoever connects for its controller. The caller decides it
/// under the state lock, before anything it goes on to start can take
/// the id; a launch that comes after waits for this owner to leave
/// ([`vacated`]). Where the acknowledgement fails everything is kept as
/// it was, for the next daemon that opens.
pub(crate) async fn acknowledge_owner(
    daemon: Arc<Daemon>,
    owed: Unacknowledged,
    address_free: bool,
) {
    let mut acknowledged = false;
    if owner_alive(&owed.owner) {
        let Some(report) = saved_report(&daemon.home, &owed) else {
            return;
        };
        if !address_free {
            return;
        }
        if let Err(error) = acknowledge(&daemon.home, &report).await {
            tracing::warn!(agent = %owed.agent, %error, "an exit is durable but its owner's acknowledgement failed; report kept");
            return;
        }
        acknowledged = true;
    }
    retire_owner(&daemon, &owed, acknowledged).await;
}

/// What is left to do for an owner once it was acknowledged or is known
/// to be gone (`released`; one that is no longer alive is found gone here
/// as well): remove the report of its run, if one is still at its
/// address, and then stop keeping it as owed ([`Daemon::let_go`]). It
/// stays owed while its report is still there (a lock that did not come
/// free in time), and while it lives and was not acknowledged.
pub(crate) async fn retire_owner(daemon: &Daemon, owed: &Unacknowledged, released: bool) {
    let released = || released || !owner_alive(&owed.owner);
    if released()
        && let Some(report) = saved_report(&daemon.home, owed)
    {
        retire_report(&daemon.home, &report).await;
    }
    if released() && saved_report(&daemon.home, owed).is_none() {
        daemon.let_go(owed);
    }
}

/// Remove a run's exit report, and no other's. The owner holds the id's
/// stable lock through its socket cleanup, so taking it both waits for that
/// owner to retire and excludes a newer one while the report is compared
/// and removed: a report a later run of the same agent id left is not this
/// one's to remove. Never unlink the lock itself.
pub(crate) async fn retire_report(home: &Path, report: &ExitReport) {
    // The owner's lock is beside its socket's path on every platform, a
    // pipe's endpoint having no place on disk to be beside.
    let lock_path =
        agentdocker_core::session::socket_path(home, &report.agent).with_extension("lock");
    let exit = exit_path(home, &report.agent);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        // The lock that is there, whatever its mode (the owner made it at
        // its umask): one a sweep has removed is not put back, and with it
        // gone there is no owner's file left here to compare.
        match agentdocker_host::lock::try_exclusive_present(&lock_path) {
            Ok(Some(held)) => match remove_report_under(&held, &lock_path, &exit, report) {
                Some(_) => return,
                // The lock was won on a file the name no longer has (a
                // stopping daemon's sweep unlinked it between the open and
                // the lock), or its name could not be checked: it excludes
                // nobody, so it is taken again, after a pause.
                None if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                None => return,
            },
            // Whoever holds the lock, there is nothing to wait for once
            // the report is no longer there to remove.
            Ok(None) if is_report(&exit, report) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            _ => return,
        }
    }
}

/// The exit file still holds this very report.
fn is_report(exit: &Path, report: &ExitReport) -> bool {
    read_exit_file(
        exit,
        &report.agent,
        &report.owner,
        report.child.pid,
        report.child.started_at,
    )
    .as_ref()
        == Some(report)
}

/// The lock that was taken is on the file its name has now. A lock is on
/// a file, not on a name: one won on a file unlinked between its open and
/// its lock excludes nobody who opens the name afterwards, a new owner
/// among them, and is no leave to remove anything.
fn holds_name(held: &agentdocker_host::lock::Lock, lock_path: &Path) -> bool {
    held.is_at(lock_path).unwrap_or(false)
}

/// Under the id's lock: remove the exit file if it still holds `report`.
/// `None` when the lock held is not the one the name has now, in which
/// case nothing was compared or removed; otherwise whether it was removed.
fn remove_report_under(
    held: &agentdocker_host::lock::Lock,
    lock_path: &Path,
    exit: &Path,
    report: &ExitReport,
) -> Option<bool> {
    if !holds_name(held, lock_path) {
        return None;
    }
    let ours = is_report(exit, report);
    if ours {
        let _ = std::fs::remove_file(exit);
    }
    Some(ours)
}

/// Under the id's lock: remove the id's socket. Nothing is removed when
/// the lock held is not the one the name has now.
#[cfg(unix)]
fn remove_socket_under(
    held: &agentdocker_host::lock::Lock,
    lock_path: &Path,
    socket: &Path,
) -> bool {
    holds_name(held, lock_path) && std::fs::remove_file(socket).is_ok()
}

/// Remove the agent id's socket when no owner serves on it. An owner holds
/// the id's stable lock for as long as it lives and removes its own socket
/// under it; this takes what an owner that died left, and leaves alone the
/// socket of a later run's owner, which holds the lock.
#[cfg(unix)]
fn remove_unowned_socket(home: &Path, agent: &AgentId) {
    let socket = socket_path(home, agent);
    let lock_path = socket.with_extension("lock");
    // The lock that is there, whatever its mode: one a sweep has removed
    // is not put back.
    if let Ok(Some(held)) = agentdocker_host::lock::try_exclusive_present(&lock_path) {
        remove_socket_under(&held, &lock_path, &socket);
    }
}

impl Spawned {
    fn open_session(&mut self) {
        let (output, _) = broadcast::channel::<Vec<u8>>(256);
        let (input, keystrokes) = mpsc::channel::<Vec<u8>>(64);
        let (resize, resizes) = mpsc::channel::<(u16, u16)>(8);
        let scrollback = Arc::new(std::sync::Mutex::new(VecDeque::<u8>::new()));
        self.session = Some(Session {
            output: output.downgrade(),
            input,
            resize,
            scrollback: scrollback.clone(),
            size: Arc::new(std::sync::Mutex::new((80, 24))),
            last_user_input: Arc::new(std::sync::Mutex::new(None)),
        });
        self.keystrokes = Some(keystrokes);
        self.resizes = Some(resizes);
        self.output = Some(output);
        self.scrollback = Some(scrollback);
    }

    /// The durable identity and event must already be committed. Dropping an
    /// unactivated Spawned closes its controller; the owner's gate then
    /// times out and the command never executes.
    pub async fn activate(&mut self, action: &str) -> anyhow::Result<()> {
        let result = self
            .activate_inner()
            .await
            .with_context(|| format!("command could not be {action}"));
        if let Err(error) = &result {
            self.launch_error = Some(format!("{error:#}"));
        }
        result
    }

    async fn activate_inner(&mut self) -> anyhow::Result<()> {
        if self.stop.borrow().is_some() {
            return Err(NotActivated::Stopped.into());
        }
        self.controller.send(&OwnerCommand::Activate).await?;
        // Nothing but activation, or an early exit, can arrive here: output
        // begins only once the command runs.
        loop {
            match self.controller.next().await? {
                Some(OwnerReport::Activated) => break,
                Some(OwnerReport::Exited { status }) => {
                    self.launch_ending = exit_ending(&status);
                    return Err(NotActivated::Exited(describe_exit(&status)).into());
                }
                Some(_) => continue,
                None => anyhow::bail!("session owner closed during activation"),
            }
        }
        self.activated = true;
        if self.session.is_some() {
            self.controller
                .send(&OwnerCommand::Attach {
                    after: self.relayed,
                })
                .await?;
        }
        Ok(())
    }

    fn relay<'a>(&mut self, offset: u64, bytes: &'a [u8]) -> &'a [u8] {
        // Offsets make a replay after a reconnect idempotent: only bytes
        // past what this daemon already showed are added.
        let end = offset + bytes.len() as u64;
        if end <= self.relayed {
            return &[];
        }
        let skip = usize::try_from(self.relayed.saturating_sub(offset)).unwrap_or(0);
        let fresh = &bytes[skip.min(bytes.len())..];
        self.relayed = end;
        self.show(fresh);
        fresh
    }

    /// Bytes `..to` scrolled out of the owner's retention while nobody was
    /// attached: say so on the screen, and resume counting at `to` so the
    /// bytes that follow are not mistaken for already shown.
    fn note_gap(&mut self, to: u64) {
        if to > self.relayed {
            self.show(b"\r\n[agentdocker: output gap; see logs]\r\n");
            self.relayed = to;
        }
    }

    fn show(&self, bytes: &[u8]) {
        if let (Some(scrollback), Some(output)) = (&self.scrollback, &self.output) {
            let mut history = lock(scrollback);
            history.extend(bytes.iter().copied());
            let excess = history.len().saturating_sub(SCROLLBACK);
            history.drain(..excess);
            let _ = output.send(bytes.to_vec());
        }
    }

    /// Reconnect to the same owner after the transport dropped: the owner
    /// and child must be the ones this supervision started with, and the
    /// screen resumes from the last byte shown.
    async fn reconnect(&mut self, home: &Path, id: &AgentId) -> anyhow::Result<()> {
        let socket = endpoint(home, id);
        let mut controller = Controller::connect(&socket, Duration::from_secs(10)).await?;
        let hello = controller.hello().await?;
        validate_identity(&hello, id, &self.owner, self.pid, self.process_started_at)?;
        // Reconnection is incomplete until the owner's retained stop state is
        // sent. On failure discard this connection and keep retrying, without
        // returning to terminal traffic or consuming a new watch notification.
        let pending = *self.stop.borrow();
        if let Some(force) = pending {
            controller.send(&OwnerCommand::Stop { force }).await?;
        }
        if self.session.is_some() {
            controller
                .send(&OwnerCommand::Attach {
                    after: self.relayed,
                })
                .await?;
        }
        self.controller = controller;
        Ok(())
    }
}

/// How supervision ended: with the owner's exit report, or without one.
enum Outcome {
    Exited(ExitReport),
    /// It failed, with the evidence of how where there is any, and
    /// whether an owner waits for its report to be acknowledged.
    Failed {
        reason: String,
        ending: Option<agentdocker_core::RunEnd>,
        owner_waits: bool,
    },
}

struct SupervisedPtyDriver {
    tracker: agentdocker_core::pty_channel::ComposerTracker,
    last_typed_at: Option<chrono::DateTime<Utc>>,
    last_reported_screen: Option<agentdocker_core::PtyScreenObservation>,
    last_reported_typing: Option<chrono::DateTime<Utc>>,
    last_reported_idle_since: Option<chrono::DateTime<Utc>>,
    last_report_at: Option<chrono::DateTime<Utc>>,
    wake_in_flight: Option<chrono::DateTime<Utc>>,
    ctrl_u_sent_at: Option<chrono::DateTime<Utc>>,
}

impl SupervisedPtyDriver {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            tracker: agentdocker_core::pty_channel::ComposerTracker::new(cols, rows),
            last_typed_at: None,
            last_reported_screen: None,
            last_reported_typing: None,
            last_reported_idle_since: None,
            last_report_at: None,
            wake_in_flight: None,
            ctrl_u_sent_at: None,
        }
    }

    fn note_typed(&mut self, at: chrono::DateTime<Utc>) {
        self.last_typed_at = Some(self.last_typed_at.map_or(at, |prev| prev.max(at)));
    }

    fn sync_session_typing(&mut self, session: Option<&Session>) {
        if let Some(at) = session.and_then(Session::latest_user_input) {
            self.note_typed(at);
        }
    }
}

/// Relay until the owner reports the exit or is gone for good. A dropped
/// transport is not an exit: while the owner process lives, reconnect and
/// carry on, so a daemon hiccup never releases a running agent's leases.
async fn relay_until_exit(
    daemon: &Daemon,
    id: &AgentId,
    spawned: &mut Spawned,
    keystrokes: &mut Option<mpsc::Receiver<Vec<u8>>>,
    resizes: &mut Option<mpsc::Receiver<(u16, u16)>>,
) -> Outcome {
    use agentdocker_core::pty_channel::{
        PTY_CTRL_U, PTY_WAKE_BYTES, PtyChannelReport, PtyChannelSurface, PtyScreenObservation,
        ScreenMatch, WAKE_IN_FLIGHT_TIMEOUT, decide_wake, should_clear_timed_out_wake,
    };
    let mut pty_driver = if spawned.session.is_some()
        && daemon.is_supervised_antigravity(id, spawned.process_started_at)
    {
        let (cols, rows) = spawned.session.as_ref().map_or((80, 24), |s| s.screen().1);
        Some(SupervisedPtyDriver::new(cols, rows))
    } else {
        None
    };
    let mut pty_tick = tokio::time::interval(Duration::from_millis(200));
    pty_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let exit_file = exit_path(&daemon.home, id);
    let exit_report = |spawned: &Spawned| {
        read_exit_file(
            &exit_file,
            id,
            &spawned.owner,
            spawned.pid,
            spawned.process_started_at,
        )
    };
    loop {
        let dropped = loop {
            tokio::select! {
                biased;
                // A chatty terminal or full keyboard can keep the other
                // branches ready indefinitely. A pending stop goes first;
                // its owner's grace period starts only after it is sent.
                Ok(()) = spawned.stop.changed() => {
                    let pending = *spawned.stop.borrow_and_update();
                    if let Some(force) = pending
                        && let Err(error) = spawned.controller.send(&OwnerCommand::Stop { force }).await
                    {
                        // The reconnect path retains the desired stop state.
                        break Some(error);
                    }
                }
                report = spawned.controller.next() => match report {
                    Ok(Some(OwnerReport::Output { offset, bytes })) => {
                        let fresh = spawned.relay(offset, &bytes);
                        if let Some(driver) = pty_driver.as_mut()
                            && !fresh.is_empty()
                        {
                            driver.tracker.feed(fresh, Utc::now());
                        }
                    }
                    Ok(Some(OwnerReport::Gap { from, to })) => {
                        tracing::info!(agent = %id, from, to, "terminal output skipped ahead after a gap");
                        spawned.note_gap(to);
                    }
                    Ok(Some(OwnerReport::InputDropped)) => {
                        // Said on the screen and in the event stream: bytes
                        // the client saw accepted were not typed, and nothing
                        // replays them.
                        tracing::warn!(agent = %id, "terminal input was dropped: the agent is not reading its terminal");
                        spawned.show(b"\r\n[agentdocker: input dropped, the agent is not reading its terminal; retype it]\r\n");
                        daemon.emit(agentdocker_core::EventKind::AgentInputDropped {
                            agent: id.clone(),
                            reason: "the terminal's input queue was full".into(),
                        });
                    }
                    Ok(Some(OwnerReport::OutputFailed { reason })) => {
                        tracing::warn!(agent = %id, %reason, "agent output capture failed");
                        daemon.emit(agentdocker_core::EventKind::AgentOutputFailed {
                            agent: id.clone(),
                            reason,
                        });
                    }
                    Ok(Some(OwnerReport::Exited { status })) => return Outcome::Exited(status),
                    Ok(Some(_)) => {}
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                },
                Some(bytes) = async { keystrokes.as_mut().expect("guarded").recv().await }, if keystrokes.is_some() => {
                    if let Some(driver) = pty_driver.as_mut() {
                        driver.note_typed(Utc::now());
                    }
                    if let Err(error) = spawned.controller.send(&OwnerCommand::Input { bytes }).await {
                        // The frame may or may not have reached the owner. Say
                        // so, never replay it, keep typing possible, and let
                        // the reconnect below bring a fresh stream.
                        spawned.show(b"\r\n[agentdocker: input delivery uncertain; check the terminal before retrying]\r\n");
                        daemon.emit(agentdocker_core::EventKind::AgentInputDropped {
                            agent: id.clone(),
                            reason: format!("delivery uncertain: {error:#}"),
                        });
                        break Some(error);
                    }
                }
                Some((cols, rows)) = async { resizes.as_mut().expect("guarded").recv().await }, if resizes.is_some() => {
                    if let Some(driver) = pty_driver.as_mut() {
                        driver.tracker.resize(cols, rows);
                    }
                    if let Err(error) = spawned.controller.send(&OwnerCommand::Resize { cols, rows }).await {
                        break Some(error);
                    }
                }
                _ = pty_tick.tick(), if pty_driver.is_some() => {
                    let driver = pty_driver.as_mut().expect("guarded");
                    // Drain any queued user keystrokes before evaluating wake gates (`D2`).
                    let mut send_err = None;
                    if let Some(rx) = keystrokes.as_mut() {
                        while let Ok(bytes) = rx.try_recv() {
                            driver.note_typed(Utc::now());
                            if let Err(error) = spawned.controller.send(&OwnerCommand::Input { bytes }).await {
                                spawned.show(b"\r\n[agentdocker: input delivery uncertain; check the terminal before retrying]\r\n");
                                daemon.emit(agentdocker_core::EventKind::AgentInputDropped {
                                    agent: id.clone(),
                                    reason: format!("delivery uncertain: {error:#}"),
                                });
                                send_err = Some(error);
                                break;
                            }
                        }
                    }
                    if let Some(error) = send_err {
                        break Some(error);
                    }
                    driver.sync_session_typing(spawned.session.as_ref());
                    let now = Utc::now();
                    let Some(snap) = daemon.supervised_pty_snapshot(id, spawned.process_started_at, now) else {
                        continue;
                    };
                    if snap.wake_in_flight.is_none() {
                        driver.wake_in_flight = None;
                        driver.ctrl_u_sent_at = None;
                    }
                    if let Some(sent_at) = driver.ctrl_u_sent_at {
                        if now - sent_at >= chrono::Duration::milliseconds(200) {
                            let cleared = matches!(
                                driver.tracker.settled_match(now),
                                Some(ScreenMatch::EmptyIdle { .. })
                            );
                            driver.wake_in_flight = None;
                            driver.ctrl_u_sent_at = None;
                            driver.last_report_at = Some(now);
                            daemon.report_supervised_pty_channel(
                                id,
                                spawned.process_started_at,
                                now,
                                PtyChannelReport::WakeTimedOut {
                                    surface: PtyChannelSurface::Supervised,
                                    cleared_to_idle: cleared,
                                },
                            );
                        }
                        continue;
                    }
                    if let Some(injected_at) = driver.wake_in_flight
                        && now - injected_at >= WAKE_IN_FLIGHT_TIMEOUT
                    {
                        if should_clear_timed_out_wake(
                            &driver.tracker,
                            injected_at,
                            driver.last_typed_at,
                            now,
                        ) {
                            if let Err(error) = spawned
                                .controller
                                .send(&OwnerCommand::Input {
                                    bytes: PTY_CTRL_U.to_vec(),
                                })
                                .await
                            {
                                break Some(error);
                            }
                            driver.ctrl_u_sent_at = Some(now);
                        } else {
                            let cleared = matches!(
                                driver.tracker.settled_match(now),
                                Some(ScreenMatch::EmptyIdle { .. })
                            );
                            driver.wake_in_flight = None;
                            driver.last_report_at = Some(now);
                            daemon.report_supervised_pty_channel(
                                id,
                                spawned.process_started_at,
                                now,
                                PtyChannelReport::WakeTimedOut {
                                    surface: PtyChannelSurface::Supervised,
                                    cleared_to_idle: cleared,
                                },
                            );
                        }
                        continue;
                    }

                    let typing_until = match agentdocker_core::typing::decide(driver.last_typed_at, now) {
                        agentdocker_core::typing::Hold::Until(until) => Some(until),
                        agentdocker_core::typing::Hold::Deliver => None,
                    };
                    if let Some(screen) = driver.tracker.observation_at(now) {
                        let heartbeat_due = driver
                            .last_report_at
                            .is_none_or(|at| now - at >= chrono::Duration::seconds(30));
                        let unrecognised_tick = screen == PtyScreenObservation::Unrecognised
                            && !snap.paused
                            && snap.lifecycle.allows_wake()
                            && agentdocker_core::pty_channel::unrecognised_report_due(
                                driver.last_report_at,
                                now,
                            );
                        // While the hooks say a turn runs, an idle composer
                        // drawn anew is news: how a cancelled turn, which
                        // ends with no hook, is known.
                        let idle_since = driver.tracker.idle_since(now);
                        let stood_anew = !snap.lifecycle.allows_wake()
                            && idle_since.is_some()
                            && idle_since != driver.last_reported_idle_since;
                        if driver.last_reported_screen != Some(screen)
                            || driver.last_reported_typing != typing_until
                            || unrecognised_tick
                            || stood_anew
                            || heartbeat_due
                        {
                            driver.last_reported_screen = Some(screen);
                            driver.last_reported_typing = typing_until;
                            driver.last_reported_idle_since = idle_since;
                            driver.last_report_at = Some(now);
                            daemon.report_supervised_pty_channel(
                                id,
                                spawned.process_started_at,
                                now,
                                PtyChannelReport::State {
                                    surface: PtyChannelSurface::Supervised,
                                    screen,
                                    typing_until,
                                    idle_since,
                                },
                            );
                        }
                    }

                    // Re-check user input immediately before writing wake bytes (`D2`).
                    driver.sync_session_typing(spawned.session.as_ref());
                    let inbox_clear = keystrokes.as_ref().is_none_or(|rx| rx.is_empty());
                    let now_inject = Utc::now();
                    if inbox_clear
                        && matches!(
                            decide_wake(
                                &snap.lifecycle,
                                snap.turn_end,
                                &driver.tracker,
                                driver.last_typed_at,
                                driver.wake_in_flight.is_some(),
                                snap.paused,
                                !snap.deliverable_messages.is_empty(),
                                now_inject,
                            ),
                            agentdocker_core::pty_channel::WakeDecision::InjectWake
                        )
                    {
                        if let Err(error) = spawned
                            .controller
                            .send(&OwnerCommand::Input {
                                bytes: PTY_WAKE_BYTES.to_vec(),
                            })
                            .await
                        {
                            break Some(error);
                        }
                        driver.wake_in_flight = Some(now_inject);
                        driver.last_report_at = Some(now_inject);
                        daemon.report_supervised_pty_channel(
                            id,
                            spawned.process_started_at,
                            now_inject,
                            PtyChannelReport::WakeInjected {
                                surface: PtyChannelSurface::Supervised,
                                messages: snap.deliverable_messages,
                            },
                        );
                    }
                }
            }
        };
        // The transport went away. The exit file, if any, is the truth;
        // otherwise a living owner is reconnected and a dead one is lost.
        if let Some(report) = exit_report(spawned) {
            return Outcome::Exited(report);
        }
        if let Some(error) = &dropped {
            tracing::warn!(agent = %id, %error, "session owner link failed");
        }
        // Transport unavailable is not the agent gone: keep trying for as
        // long as the owner process lives, and only its death, or its exit
        // report, ends supervision.
        loop {
            if let Some(report) = exit_report(spawned) {
                return Outcome::Exited(report);
            }
            if !owner_alive(&spawned.owner) {
                return Outcome::Failed {
                    reason: "session owner lost".into(),
                    ending: None,
                    owner_waits: false,
                };
            }
            // A daemon that has offered coordination away does not compete
            // for the owner: the successor is attaching, and reconnecting
            // would supersede it in turn. If the offer is aborted the fence
            // lifts and this loop takes the owner back.
            if daemon.fenced() {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            match spawned.reconnect(&daemon.home, id).await {
                Ok(()) => {
                    tracing::info!(agent = %id, "reconnected to the session owner");
                    break;
                }
                Err(error) => {
                    tracing::warn!(agent = %id, %error, "session owner unreachable; retrying while it lives");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }
}

/// Relay between the owner and the daemon until the exit is recorded.
pub fn supervise(
    daemon: Arc<Daemon>,
    supervision: Supervision,
    mut spawned: Spawned,
) -> tokio::task::JoinHandle<()> {
    // Counted before the task exists, so a shutdown that looks between the
    // two finds it; and to the task's last line, its tidying included.
    let at_work = daemon.supervising();
    tokio::spawn(async move {
        let _at_work = at_work;
        let id = supervision.agent.clone();
        let outcome = if !spawned.activated {
            // The launch record never became durable: tell the owner to deny
            // exec now rather than at its own deadline; reaping the link
            // below waits for it to go.
            let reason = spawned
                .launch_error
                .take()
                .unwrap_or_else(|| "launch was not activated".into());
            let _ = spawned
                .controller
                .send(&OwnerCommand::Stop { force: true })
                .await;
            // Its owner is acknowledged once the failure is recorded, below.
            Outcome::Failed {
                reason,
                ending: spawned.launch_ending.take(),
                owner_waits: true,
            }
        } else {
            let mut keystrokes = spawned.keystrokes.take();
            let mut resizes = spawned.resizes.take();
            relay_until_exit(&daemon, &id, &mut spawned, &mut keystrokes, &mut resizes).await
        };
        // Everything from here names this supervision, not the agent id: a
        // relaunch, a restart or another receiver may hold the id by now,
        // and its terminal, control, record, files and restart are not this
        // one's to end. (Its own terminal goes with its control, when the
        // end is recorded.)
        let mut retired = None;
        let mut acknowledged = false;
        let ended = match outcome {
            Outcome::Exited(report) => {
                // Durable first, then acknowledged: an exit the store did not
                // keep stays in the exit file for a daemon that can keep it,
                // and with it the evidence of how it ended.
                let ended =
                    daemon.end_supervised(&supervision, exit_status(&report), exit_ending(&report));
                match ended {
                    // An exit of a run the record no longer carries has
                    // nowhere to be written: its owner is let go as well.
                    Ended::Recorded { .. } | Ended::Superseded { same_run: false } => {
                        acknowledged = spawned
                            .controller
                            .send(&OwnerCommand::Acknowledge)
                            .await
                            .is_ok();
                        retired = Some(report);
                    }
                    Ended::NotWritten => {
                        tracing::warn!(agent = %id, "exit not recorded durably; the owner's exit report is kept");
                    }
                    Ended::Superseded { same_run: true } => {
                        tracing::debug!(agent = %id, "another receiver holds this run; its exit is that one's to record");
                    }
                }
                ended
            }
            Outcome::Failed {
                reason,
                ending,
                owner_waits,
            } => {
                // Durable first, then acknowledged, as an exit is. A command
                // that could not be executed left an exit report the owner
                // waits to have acknowledged, holding the id's lock while it
                // waits: once this failure is the record's, the owner may go
                // at once rather than at its own deadline, and a relaunch
                // under the same id (a session brought back after a wrong
                // path) is not answered "did not answer" meanwhile. A
                // failure the store did not keep acknowledges nothing, so the
                // report waits for a daemon that can keep it. An owner whose
                // command never ran ignores the acknowledgement.
                let ended =
                    daemon.end_supervised(&supervision, AgentStatus::Failed { reason }, ending);
                match ended {
                    Ended::Recorded { .. } | Ended::Superseded { same_run: false } => {
                        if owner_waits {
                            acknowledged = spawned
                                .controller
                                .send(&OwnerCommand::Acknowledge)
                                .await
                                .is_ok();
                        }
                    }
                    Ended::NotWritten if owner_waits => {
                        tracing::warn!(agent = %id, "launch failure not recorded durably; the owner's report is not acknowledged");
                    }
                    Ended::NotWritten | Ended::Superseded { same_run: true } => {}
                }
                ended
            }
        };
        // Another receiver serves this very run: its owner is that
        // receiver's now, to acknowledge in its own time. The owner is not
        // killed for outliving this supervision, and nothing of its is
        // tidied; a child handle is still waited for, off to the side, so
        // no zombie is left when it does go.
        if ended == (Ended::Superseded { same_run: true }) {
            if let OwnerLink::Process(mut child) = spawned.link {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            return;
        }
        // The owner finishes on its own once acknowledged; reap it here so
        // no zombie outlives the supervision that started it.
        let gone = match spawned.link {
            OwnerLink::Process(mut child) => tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) if std::time::Instant::now() >= deadline => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    }
                }
            })
            .await
            .is_ok(),
            OwnerLink::InProcess(task) => tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .is_ok(),
            // Not this daemon's to wait for: gone when its process is.
            OwnerLink::Detached => false,
        };
        // The owner is gone, or going: its report is removed under the
        // id's lock, compared first, and its socket only where no owner
        // holds that lock.
        if let Some(report) = retired {
            retire_report(&daemon.home, &report).await;
        }
        // And the owner is no longer owed anything, where its run's exit
        // is the one on the record: the report an owner saved for a
        // launch that failed goes here, by whose it is, and what the
        // store kept of the owner goes once nothing of the run is left.
        // An owner that outlived all this is found by the next daemon
        // that opens.
        if let Some(owed) = daemon.unacknowledged_by(&supervision) {
            retire_owner(&daemon, &owed, acknowledged || gone).await;
        }
        #[cfg(unix)]
        remove_unowned_socket(&daemon.home, &id);
        // After the exit is recorded, so a reader of the event stream
        // sees the agent end before it sees it start again. Only for the
        // ending this supervision recorded or found: a run that came and
        // went since is restarted, or not, on its own ending.
        // And on the ending the record holds, which is not this
        // supervision's own word where the end was found already written.
        if let Ended::Recorded {
            finished_at,
            status,
        } = ended
        {
            daemon.consider_restart_of(&id, &status, finished_at);
        }
    })
}

/// An exit report as a person reads it in a reason: the code or signal
/// it ended with, or that the program could not be executed at all (a
/// wrong path, a missing tool — the report then has neither), never the
/// report's fields spelled out.
pub(crate) fn describe_exit(report: &ExitReport) -> String {
    match (report.code, report.signal) {
        #[cfg(windows)]
        (Some(code), _) if code as u32 == agentdocker_host::launch::ENDED_BY_OWNER => {
            "it was ended".to_owned()
        }
        (Some(code), _) => format!("it ended with exit code {code}"),
        (None, Some(signal)) => format!("it was ended by signal {signal}"),
        (None, None) if report.log_flushed => {
            "the program could not be executed (is the path right and the tool installed?)"
                .to_owned()
        }
        (None, None) => "it could not be waited for".to_owned(),
    }
}

pub(crate) fn exit_status(report: &ExitReport) -> AgentStatus {
    match (report.code, report.signal) {
        (None, None) if !report.log_flushed => AgentStatus::Failed {
            reason: "the command could not be waited for".into(),
        },
        _ => AgentStatus::Exited { code: report.code },
    }
}

/// How the run ended, where the report proves it: the signal its owner
/// saw end it, or the owner's proof that the program never began. Nothing
/// else in a report proves a cause (a report with neither code nor signal
/// may be a wait that failed), so the rest is `None`, unknown.
pub(crate) fn exit_ending(report: &ExitReport) -> Option<agentdocker_core::RunEnd> {
    use agentdocker_core::RunEnd;
    if report.never_ran == Some(true) {
        return Some(RunEnd::NeverStarted);
    }
    match (report.code, report.signal) {
        (None, Some(signal)) => Some(RunEnd::Signal { signal }),
        _ => None,
    }
}

/// Whether a validated dedicated group still has any processes. Uncertainty
/// retains protection rather than reporting a running writer as exited.
/// On Windows the group is the child's job, which only its owner holds;
/// the daemon asks whether the group's leader is alive, and the owner is
/// what ends the job's descendants before it reports the exit.
pub(crate) fn group_exists(group: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(group) = i32::try_from(group) else {
            return false;
        };
        group > 0
            && matches!(
                kill(Pid::from_raw(-group), None),
                Ok(()) | Err(nix::errno::Errno::EPERM)
            )
    }
    #[cfg(windows)]
    {
        group > 0 && agentdocker_host::procinfo::alive(group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Antigravity CLI session that learned its conversation is
    /// relaunched resuming the latest it was in (after a /clear, that one),
    /// never told its first prompt again and with `--continue`/`-c` dropped;
    /// one that never learned one is relaunched as it was first, since its
    /// first prompt was never taken. Session `--settings` is built fresh
    /// from the person's current `settings.json` at every launch so later
    /// deny/ask or trust edits take effect on relaunch, and an unreadable
    /// settings file refuses the relaunch.
    #[test]
    fn an_antigravity_relaunch_resumes_its_latest_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(dir.path().join("home"), dir.path().join("sock")).unwrap();
        let settings_dir = daemon
            .runtime_roots()
            .home
            .join(".gemini")
            .join("antigravity-cli");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let settings_file = settings_dir.join("settings.json");
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let canonical = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        std::fs::write(
            &settings_file,
            serde_json::json!({
                "trustedWorkspaces": ["/work/app"],
                "permissions": {"deny": ["mcp(a/*)"]}
            })
            .to_string(),
        )
        .unwrap();
        let words = |words: &[&str]| {
            words
                .iter()
                .map(|w| (*w).to_owned())
                .collect::<Vec<String>>()
        };
        let mut labels = std::collections::BTreeMap::new();
        labels.insert(
            agentdocker_core::agent::LAUNCHED_BY_LABEL.into(),
            agentdocker_core::HUMAN.into(),
        );
        let mut record = AgentRecord::new(
            agentdocker_core::AgentSpec {
                name: "card-1".into(),
                runtime: "antigravity".into(),
                command: words(&["/bin/agy", "--continue", "-i", "Work on card AD-1"]),
                workdir: Some(worktree),
                labels,
                allow_agentdocker_tools: true,
                ..Default::default()
            },
            true,
            chrono::Utc::now(),
        );
        record.trust_worktree = true;

        let first = command_of(&daemon, &record).unwrap();
        assert_eq!(first[0], "/bin/agy");
        assert_eq!(first[1], "--settings");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&first[2]).unwrap(),
            serde_json::json!({
                "trustedWorkspaces": ["/work/app", canonical],
                "permissions": {"deny": ["mcp(a/*)"], "allow": ["mcp(agentdocker/*)"]}
            })
        );
        assert_eq!(first[3..], ["--continue", "-i", "Work on card AD-1"]);

        record
            .spec
            .labels
            .insert("session_id".into(), "first".into());
        let resumed = command_of(&daemon, &record).unwrap();
        assert_eq!(resumed[3..], ["--conversation", "first"]);

        // Later edits to the person's settings.json take effect on relaunch.
        std::fs::write(
            &settings_file,
            serde_json::json!({
                "trustedWorkspaces": ["/work/app", "/work/other"],
                "permissions": {"deny": ["mcp(a/*)", "mcp(b/*)"], "ask": ["command(*)"]}
            })
            .to_string(),
        )
        .unwrap();
        record.conversation = Some("after-clear".into());
        let after_clear = command_of(&daemon, &record).unwrap();
        assert_eq!(after_clear[1], "--settings");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&after_clear[2]).unwrap(),
            serde_json::json!({
                "trustedWorkspaces": ["/work/app", "/work/other", canonical],
                "permissions": {
                    "deny": ["mcp(a/*)", "mcp(b/*)"],
                    "ask": ["command(*)"],
                    "allow": ["mcp(agentdocker/*)"]
                }
            })
        );
        assert_eq!(after_clear[3..], ["--conversation", "after-clear"]);

        // An unreadable settings file refuses the relaunch rather than
        // dropping the person's rules.
        std::fs::write(&settings_file, "not json").unwrap();
        assert!(command_of(&daemon, &record).is_err());

        record.spec.runtime = "claude-code".into();
        record.spec.allow_agentdocker_tools = false;
        record.trust_worktree = false;
        assert_eq!(
            command_of(&daemon, &record).unwrap(),
            record.spec.command,
            "another runtime as it was"
        );
    }

    #[test]
    fn managed_antigravity_wrapper_updates_conversation_without_splicing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let daemon =
            crate::daemon::Daemon::open(dir.path().to_path_buf(), dir.path().join("s")).unwrap();
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("session_id".into(), "conv-initial".into());
        labels.insert(
            agentdocker_core::agent::LAUNCHED_BY_LABEL.into(),
            agentdocker_core::HUMAN.into(),
        );
        let mut record = AgentRecord::new(
            agentdocker_core::AgentSpec {
                name: "neon".into(),
                runtime: "antigravity".into(),
                command: vec![
                    "/usr/local/bin/agentdocker".into(),
                    "agy".into(),
                    "--managed-program".into(),
                    "/opt/agy".into(),
                    "--".into(),
                    "--model".into(),
                    "gemini-example-high".into(),
                    "--conversation".into(),
                    "conv-initial".into(),
                ],
                labels,
                allow_agentdocker_tools: true,
                tty: true,
                ..Default::default()
            },
            true,
            chrono::Utc::now(),
        );
        record.conversation = Some("conv-after-clear".into());
        let built = command_of(&daemon, &record).unwrap();
        assert_eq!(
            built,
            vec![
                "/usr/local/bin/agentdocker",
                "agy",
                "--managed-program",
                "/opt/agy",
                "--",
                "--model",
                "gemini-example-high",
                "--conversation",
                "conv-after-clear",
            ],
            "managed wrapper updates --conversation after -- and never splices --settings ahead of agy"
        );
    }
    use agentdocker_core::session::ChildIdentity;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_reconnect_keeps_stop_owed_before_terminal_reattachment() {
        use agentdocker_host::procinfo;
        let dir = tempfile::tempdir().unwrap();
        let id = AgentId::from("stop-reconnect");
        let socket = endpoint(dir.path(), &id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = agentdocker_host::ipc::Listener::bind(&socket).unwrap();
        let now = procinfo::start_time(std::process::id()).unwrap();
        let owner = SessionOwner {
            pid: std::process::id(),
            started_at: now,
        };
        let hello = OwnerHello {
            format: FORMAT,
            agent: id.clone(),
            owner_pid: owner.pid,
            owner_started_at: now,
            child: Some(ChildIdentity {
                pid: owner.pid,
                started_at: now,
                tty: true,
            }),
            activated: true,
            output_offset: 0,
        };
        let (original, _peer) = agentdocker_host::ipc::pair().await.unwrap();
        let (reader, writer) = original.into_split();
        let (control, stop) = watch::channel(None);
        let mut spawned = Spawned {
            pid: owner.pid,
            process_started_at: now,
            owner,
            link: OwnerLink::Detached,
            controller: Controller {
                reader: BufReader::new(reader),
                writer,
                partial: Vec::new(),
            },
            launch_error: None,
            launch_ending: None,
            activated: true,
            control,
            stop,
            session: None,
            keystrokes: None,
            resizes: None,
            output: None,
            scrollback: None,
            relayed: 0,
        };
        spawned.open_session();
        spawned
            .session
            .as_ref()
            .unwrap()
            .input
            .try_send(b"queued draft".to_vec())
            .unwrap();
        spawned.control.send(Some(true)).unwrap();
        // The initial attempt already observed the watch update. Retries must
        // retain its desired state even with no further notification.
        assert_eq!(*spawned.stop.borrow_and_update(), Some(true));
        for refuse in [true, true, false] {
            let (finished, mut attempt_finished) = tokio::sync::oneshot::channel();
            let peer = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = serde_json::to_vec(&hello).unwrap();
                bytes.push(b'\n');
                stream.write_all(&bytes).await.unwrap();
                if refuse {
                    // Close after a complete valid handshake, before the
                    // caller sends its stop. Read-side shutdown alone may
                    // discard writes successfully on some Unix platforms.
                    drop(stream);
                    let _ = (&mut attempt_finished).await;
                    return Vec::new();
                }
                let mut reader = BufReader::new(stream);
                let mut partial = Vec::new();
                let mut commands = Vec::new();
                for _ in 0..2 {
                    let line = read_frame(&mut reader, &mut partial, 1024)
                        .await
                        .unwrap()
                        .unwrap();
                    commands.push(serde_json::from_str::<OwnerCommand>(&line).unwrap());
                }
                let _ = (&mut attempt_finished).await;
                commands
            };
            let (result, commands) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    async {
                        let result = spawned.reconnect(dir.path(), &id).await;
                        let _ = finished.send(());
                        result
                    },
                    peer
                )
            })
            .await
            .unwrap();
            if refuse {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("session owner connection closed")
                );
                assert!(commands.is_empty());
            } else {
                result.unwrap();
                assert!(matches!(
                    commands.as_slice(),
                    [
                        OwnerCommand::Stop { force: true },
                        OwnerCommand::Attach { after: 0 }
                    ]
                ));
            }
            assert_eq!(*spawned.stop.borrow(), Some(true));
            assert_eq!(spawned.keystrokes.as_ref().unwrap().len(), 1);
        }
    }

    /// A full terminal queue must not put an already-requested stop behind
    /// more input or output. Exercise the real relay with an owner wire peer,
    /// keeping both report and input branches ready before its first poll.
    #[tokio::test]
    async fn pending_stop_precedes_ready_terminal_traffic() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let daemon =
                Daemon::open(dir.path().join("state"), dir.path().join("daemon.sock")).unwrap();
            let id = AgentId::from("stop-priority");
            let now = chrono::Utc::now();
            let (stream, peer) = agentdocker_host::ipc::pair().await.unwrap();
            let (reader, writer) = stream.into_split();
            let (control, stop) = watch::channel(None);
            let mut output = serde_json::to_vec(&OwnerReport::Output {
                offset: 0,
                bytes: b"still writing".to_vec(),
            })
            .unwrap();
            output.push(b'\n');
            let owner = SessionOwner {
                pid: std::process::id(),
                started_at: now,
            };
            let report = ExitReport {
                agent: id.clone(),
                owner: owner.clone(),
                child: ChildIdentity {
                    pid: std::process::id(),
                    started_at: now,
                    tty: true,
                },
                code: Some(0),
                signal: None,
                log_flushed: true,
                at: now,
                never_ran: None,
            };
            let mut spawned = Spawned {
                pid: std::process::id(),
                process_started_at: now,
                owner,
                link: OwnerLink::Detached,
                controller: Controller {
                    reader: BufReader::new(reader),
                    writer,
                    partial: output,
                },
                launch_error: None,
                launch_ending: None,
                activated: true,
                control,
                stop,
                session: None,
                keystrokes: None,
                resizes: None,
                output: None,
                scrollback: None,
                relayed: 0,
            };
            spawned.open_session();
            let session = spawned.session.as_ref().unwrap();
            session.input.try_send(vec![b'x'; 65536]).unwrap();
            session.resize.try_send((100, 30)).unwrap();
            spawned.control.send(Some(force)).unwrap();
            let mut keys = spawned.keystrokes.take();
            let mut sizes = spawned.resizes.take();
            let (finished, mut relay_finished) = tokio::sync::oneshot::channel();
            let peer = async {
                let (reader, mut writer) = peer.into_split();
                let mut reader = BufReader::new(reader);
                let first = read_frame(&mut reader, &mut Vec::new(), 512 * 1024)
                    .await
                    .unwrap()
                    .unwrap();
                // Always finish the relay, including the failing control.
                let mut exit = serde_json::to_vec(&OwnerReport::Exited { status: report }).unwrap();
                exit.push(b'\n');
                writer.write_all(&exit).await.unwrap();
                // Keep both halves alive and consume in-flight input until the
                // relay observes exit, like a real owner awaiting its ACK.
                let mut partial = Vec::new();
                loop {
                    tokio::select! {
                        _ = &mut relay_finished => break,
                        result = read_frame(&mut reader, &mut partial, 512 * 1024) => {
                            assert!(result.unwrap().is_some());
                        }
                    }
                }
                serde_json::from_str::<OwnerCommand>(&first).unwrap()
            };
            let (outcome, first) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    async {
                        let result =
                            relay_until_exit(&daemon, &id, &mut spawned, &mut keys, &mut sizes)
                                .await;
                        let _ = finished.send(());
                        result
                    },
                    peer
                )
            })
            .await
            .expect("terminal traffic must not strand a pending stop");
            assert!(matches!(outcome, Outcome::Exited(_)));
            assert!(matches!(first, OwnerCommand::Stop { force: seen } if seen == force));
            assert_eq!(spawned.relayed, b"still writing".len() as u64);
        }
    }

    /// The owner makes its lock at the daemon's umask, which under 002 is
    /// group-writable. The report and the socket are still removed under
    /// it: a lock is not refused for its mode, or every ordinary exit
    /// would leave its report behind for good.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_report_is_retired_under_a_lock_made_at_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("state");
        let agent = AgentId::generate();
        let socket = socket_path(&home, &agent);
        let lock_path = socket.with_extension("lock");
        let exit = exit_path(&home, &agent);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"").unwrap();
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o664)).unwrap();
        let now = Utc::now();
        let report = ExitReport {
            agent: agent.clone(),
            owner: SessionOwner {
                pid: 4242,
                started_at: now,
            },
            child: ChildIdentity {
                pid: 4243,
                started_at: now,
                tty: false,
            },
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: now,
            never_ran: None,
        };
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        retire_report(&home, &report).await;
        assert!(!exit.exists(), "the report is removed");
        remove_unowned_socket(&home, &agent);
        assert!(!socket.exists(), "and the socket");
        assert!(lock_path.exists(), "the lock itself is never unlinked here");
        // With no lock there at all, nothing is made and nothing removed.
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        retire_report(&home, &report).await;
        assert!(exit.exists() && !lock_path.exists());
    }

    /// A lock is on a file, not on a name. One taken on a lock file that
    /// was unlinked and replaced since (a stopping daemon's sweep, then a
    /// new owner) excludes nobody, and under it nothing is removed: not
    /// the socket the new owner serves on, and not an exit report. Under
    /// the lock the name has now, both are.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_replaced_file_is_no_leave_to_remove_anything() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("agent.lock");
        let socket = dir.path().join("agent.sock");
        let exit = dir.path().join("agent.exit");
        let now = Utc::now();
        let report = ExitReport {
            agent: AgentId::generate(),
            owner: SessionOwner {
                pid: 4242,
                started_at: now,
            },
            child: ChildIdentity {
                pid: 4243,
                started_at: now,
                tty: false,
            },
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: now,
            never_ran: None,
        };
        let write = || {
            std::fs::write(&socket, b"").unwrap();
            std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        };
        write();
        // The descriptor a cleanup opened before the sweep.
        let obsolete = agentdocker_host::lock::try_exclusive(&lock_path)
            .unwrap()
            .unwrap();
        std::fs::remove_file(&lock_path).unwrap();
        // The new owner's lock, on the file the name has now.
        let current = agentdocker_host::lock::try_exclusive(&lock_path)
            .unwrap()
            .expect("a new file under the old name is free to lock");
        assert!(!holds_name(&obsolete, &lock_path));
        assert!(holds_name(&current, &lock_path));

        assert!(!remove_socket_under(&obsolete, &lock_path, &socket));
        assert_eq!(
            remove_report_under(&obsolete, &lock_path, &exit, &report),
            None
        );
        assert!(socket.exists() && exit.exists(), "nothing was removed");

        // Another generation's report under the right lock: compared, kept.
        let mut other = report.clone();
        other.owner.pid = 5000;
        assert_eq!(
            remove_report_under(&current, &lock_path, &exit, &other),
            Some(false)
        );
        assert!(exit.exists());
        assert_eq!(
            remove_report_under(&current, &lock_path, &exit, &report),
            Some(true)
        );
        assert!(remove_socket_under(&current, &lock_path, &socket));
        assert!(!socket.exists() && !exit.exists());
    }

    /// A launch that fails before activation is recorded, with its owner's
    /// proof of how it ended, before its owner is acknowledged: at the
    /// acknowledgement the store holds the failure and its event. A store
    /// that cannot keep it acknowledges nothing, so the owner's report
    /// waits in its exit file for a daemon that can.
    #[tokio::test]
    async fn a_failed_activation_is_durable_before_its_owner_is_acknowledged() {
        use agentdocker_core::RunEnd;
        for store_fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Arc::new(
                Daemon::open(dir.path().join("state"), dir.path().join("daemon.sock")).unwrap(),
            );
            let mut record = AgentRecord::new(
                agentdocker_core::AgentSpec {
                    name: "unexecuted".into(),
                    ..Default::default()
                },
                true,
                Utc::now(),
            );
            // Running, as launch completion commits it before activation.
            record.status = AgentStatus::Running;
            let id = record.id.clone();
            assert!(matches!(
                daemon.insert_record_for_test(record),
                agentdocker_core::Response::Agent { .. }
            ));
            if store_fails {
                daemon.reject_writes_for_test();
            }
            let now = Utc::now();
            let (stream, peer) = agentdocker_host::ipc::pair().await.unwrap();
            let (reader, writer) = stream.into_split();
            let (control, stop) = watch::channel(None);
            let spawned = Spawned {
                pid: std::process::id(),
                process_started_at: now,
                owner: SessionOwner {
                    pid: std::process::id(),
                    started_at: now,
                },
                link: OwnerLink::Detached,
                controller: Controller {
                    reader: BufReader::new(reader),
                    writer,
                    partial: Vec::new(),
                },
                launch_error: Some("command could not be launched".into()),
                launch_ending: Some(RunEnd::NeverStarted),
                activated: false,
                control,
                stop,
                session: None,
                keystrokes: None,
                resizes: None,
                output: None,
                scrollback: None,
                relayed: 0,
            };
            // Installed first, as every launch does before it supervises.
            let supervising = daemon.supervision_of(&id, &spawned);
            daemon.install(&supervising, spawned.control.clone(), None, false);
            let supervision = supervise(daemon.clone(), supervising, spawned);
            let (reader, _writer) = peer.into_split();
            let mut reader = BufReader::new(reader);
            let mut partial = Vec::new();
            let first = tokio::time::timeout(
                Duration::from_secs(5),
                read_frame(&mut reader, &mut partial, 64 * 1024),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            assert_eq!(
                serde_json::from_str::<OwnerCommand>(&first).unwrap(),
                OwnerCommand::Stop { force: true }
            );
            let second = tokio::time::timeout(
                Duration::from_millis(500),
                read_frame(&mut reader, &mut partial, 64 * 1024),
            )
            .await;
            let durable = daemon
                .stored_agents_for_test()
                .into_iter()
                .find(|a| a.id == id)
                .unwrap();
            if store_fails {
                assert!(
                    !matches!(&second, Ok(Ok(Some(_)))),
                    "nothing is acknowledged when nothing was kept: {second:?}"
                );
                assert_eq!(durable.status, AgentStatus::Running);
                assert_eq!(durable.ending, None);
            } else {
                let ack = second.unwrap().unwrap().unwrap();
                assert_eq!(
                    serde_json::from_str::<OwnerCommand>(&ack).unwrap(),
                    OwnerCommand::Acknowledge
                );
                assert!(
                    matches!(durable.status, AgentStatus::Failed { .. }),
                    "{:?}",
                    durable.status
                );
                assert_eq!(durable.ending, Some(RunEnd::NeverStarted));
                assert!(daemon.recent_events(10).iter().any(|event| matches!(
                    &event.kind,
                    agentdocker_core::EventKind::AgentExited {
                        agent,
                        ending: Some(RunEnd::NeverStarted),
                        ..
                    } if *agent == id
                )));
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), supervision).await;
        }
    }

    /// A launch that ends before it is activated is described as a person
    /// reads it — its exit code, its signal, or that the program could
    /// not be executed — and never as the report's fields spelled out.
    #[test]
    fn an_exit_before_activation_is_described_in_words() {
        let now = chrono::Utc::now();
        let report = |code, signal, log_flushed| ExitReport {
            agent: AgentId::from("6f1c2a9b3d7e4c5f8a0b1c2d3e4f5a6b".to_owned()),
            owner: SessionOwner {
                pid: 4242,
                started_at: now,
            },
            child: ChildIdentity {
                pid: 4243,
                started_at: now,
                tty: true,
            },
            code,
            signal,
            log_flushed,
            at: now,
            never_ran: None,
        };
        assert_eq!(
            describe_exit(&report(Some(127), None, true)),
            "it ended with exit code 127"
        );
        assert_eq!(
            describe_exit(&report(None, Some(9), true)),
            "it was ended by signal 9"
        );
        let unexecuted = describe_exit(&report(None, None, true));
        assert!(unexecuted.contains("could not be executed"), "{unexecuted}");
        assert!(!unexecuted.contains("ExitReport"), "{unexecuted}");
        assert_eq!(
            describe_exit(&report(None, None, false)),
            "it could not be waited for"
        );

        // How it ended comes only from what proves it. A wait that failed
        // after a flushed log and a command that never ran leave identical
        // older fields; only the owner's mark tells them apart.
        use agentdocker_core::RunEnd;
        let waited = report(None, None, true);
        let never = ExitReport {
            never_ran: Some(true),
            ..waited.clone()
        };
        assert_eq!(exit_ending(&waited), None);
        assert_eq!(exit_ending(&never), Some(RunEnd::NeverStarted));
        assert_eq!(
            exit_status(&waited),
            exit_status(&never),
            "status unchanged"
        );
        assert_eq!(
            exit_ending(&report(None, Some(15), true)),
            Some(RunEnd::Signal { signal: 15 })
        );
        assert_eq!(exit_ending(&report(Some(1), None, true)), None);
        assert_eq!(exit_ending(&report(None, None, false)), None);
        assert_eq!(
            exit_ending(&ExitReport {
                never_ran: Some(false),
                ..waited
            }),
            None
        );
    }

    /// A frame split across reads, with the read cancelled between the
    /// halves as another select branch winning would cancel it, still
    /// arrives whole: the partial bytes are the connection's, not the
    /// call's. Split UTF-8 and a following frame are included.
    #[tokio::test]
    async fn a_cancelled_read_keeps_the_partial_frame() {
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let (reader, _writer) = server.into_split();
        let mut reader = BufReader::new(reader);
        let mut partial = Vec::new();
        let whole = "{\"event\":\"output\",\"offset\":0,\"bytes\":[195,169]} caf\u{e9}\n{\"event\":\"activated\"}\n";
        let bytes = whole.as_bytes();
        // Cut inside the two-byte é.
        let cut = whole.find("caf").unwrap() + 4;
        client.write_all(&bytes[..cut]).await.unwrap();
        // The first read sees no newline yet and is cancelled by a deadline.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(100),
            read_frame(&mut reader, &mut partial, 1024),
        )
        .await;
        assert!(cancelled.is_err(), "no whole frame yet");
        assert_eq!(partial, &bytes[..cut], "the half read stays");
        client.write_all(&bytes[cut..]).await.unwrap();
        let first = read_frame(&mut reader, &mut partial, 1024)
            .await
            .unwrap()
            .unwrap();
        assert!(first.ends_with("caf\u{e9}"), "{first}");
        let second = read_frame(&mut reader, &mut partial, 1024)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, "{\"event\":\"activated\"}");
        assert!(partial.is_empty());
        // An oversized frame is refused, never buffered without bound.
        client.write_all(&vec![b'x'; 2048]).await.unwrap();
        let error = read_frame(&mut reader, &mut partial, 1024)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error}");
        // EOF mid-frame is an error, EOF between frames is the end.
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let (reader, _writer) = server.into_split();
        let mut reader = BufReader::new(reader);
        let mut partial = Vec::new();
        client
            .write_all(b"{\"event\":\"activated\"}\nhalf")
            .await
            .unwrap();
        drop(client);
        assert!(
            read_frame(&mut reader, &mut partial, 1024)
                .await
                .unwrap()
                .is_some()
        );
        assert!(read_frame(&mut reader, &mut partial, 1024).await.is_err());
    }
}
