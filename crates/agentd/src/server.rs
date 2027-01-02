//! Unix-socket server: newline-delimited JSON requests in, responses out.

use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentdocker_core::{ErrorCode, Request, Response, paths};
use agentdocker_host::dirs;
use agentdocker_host::ipc::{Listener, OwnedReadHalf, OwnedWriteHalf, Stream};
use anyhow::Context;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::daemon::Daemon;

// The bundle itself is capped at IMPORT_BYTES. Allow a bounded amount of
// additional space for the request envelope, including its agent selector.
const HOST_REQUEST_BYTES: usize = agentdocker_core::handoff::IMPORT_BYTES + 64 * 1024;

struct Reader {
    inner: BufReader<OwnedReadHalf>,
    pending: Vec<u8>,
}

impl Reader {
    fn new(inner: OwnedReadHalf) -> Self {
        Self {
            inner: BufReader::new(inner),
            pending: Vec::new(),
        }
    }

    // Partial input belongs to the reader, so cancellation by a streaming
    // select does not discard it or reset the frame's byte budget.
    async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let bytes = self.inner.fill_buf().await?;
            if bytes.is_empty() {
                return self.finish_line();
            }
            let newline = bytes.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(bytes.len(), |index| index + 1);
            if count > HOST_REQUEST_BYTES - self.pending.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("request frame exceeds {HOST_REQUEST_BYTES} bytes"),
                ));
            }
            self.pending.extend_from_slice(&bytes[..count]);
            self.inner.consume(count);
            if newline.is_some() {
                return self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) -> io::Result<Option<String>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        let mut bytes = std::mem::take(&mut self.pending);
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

pub async fn bind(daemon: &Daemon) -> anyhow::Result<Listener> {
    dirs::secure_state_dir(&daemon.home.join(agentdocker_core::paths::LOGS_DIR))?;
    require_fits(&daemon.socket)?;
    prepare_socket_parent(&daemon.home, &daemon.socket)?;
    #[cfg(unix)]
    if daemon.socket.exists() {
        if Stream::connect(&daemon.socket).await.is_ok() {
            anyhow::bail!(
                "another agentd is already listening on {}",
                daemon.socket.display()
            );
        }
        std::fs::remove_file(&daemon.socket)?;
    }
    let listener = Listener::bind(&daemon.socket)
        .with_context(|| format!("cannot bind {}", daemon.socket.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(&daemon.socket, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %daemon.socket.display(), home = %daemon.home.display(), "agentd listening");
    Ok(listener)
}

pub async fn serve(daemon: Arc<Daemon>, listener: Listener) -> anyhow::Result<()> {
    accept(daemon, &listener, None).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Waiting,
    Ready,
    Failed,
}

type Gate = tokio::sync::watch::Receiver<Startup>;

/// Service the owner's check of our identity while recovering supervision.
/// Stop accepting before announcing failure and give waiting replies a bounded
/// chance to flush. Dropping the sender also fails closed on cancellation.
pub async fn during_startup(
    daemon: Arc<Daemon>,
    listener: &Listener,
    recover: impl Future<Output = ()>,
    cancel: impl Future<Output = ()>,
) -> anyhow::Result<bool> {
    let (tx, rx) = tokio::sync::watch::channel(Startup::Waiting);
    let result = tokio::select! {
        result = accept(daemon, listener, Some(rx)) => result.map(|()| false),
        () = cancel => Ok(false),
        () = recover => {
            tx.send_replace(Startup::Ready);
            return Ok(true);
        }
    };
    tx.send_replace(Startup::Failed);
    let _ = tokio::time::timeout(Duration::from_millis(250), tx.closed()).await;
    result
}

async fn accept(
    daemon: Arc<Daemon>,
    listener: &Listener,
    gate: Option<Gate>,
) -> anyhow::Result<()> {
    let mut delay = Duration::from_millis(10);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(connection) => {
                delay = Duration::from_millis(10);
                connection
            }
            // A burst of clients can exhaust descriptors for a moment, and
            // an aborted handshake is the client's business. Neither is a
            // reason to stop serving: returning from here ends the daemon
            // and, with it, every managed agent.
            Err(error) if transient_accept_failure(&error) => {
                warn!(%error, "temporary accept failure on the host socket; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let daemon = daemon.clone();
        let gate = gate.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_gated(daemon, stream, gate).await {
                debug!(%err, "connection closed with error");
            }
        });
    }
}

/// An accept failure that passes: interruption, a connection the client
/// dropped before it was taken, or no descriptor free to take it with.
fn transient_accept_failure(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted
    ) || descriptors_exhausted(error)
}

/// A client's launch or registration never brings a role with it: roles
/// are the person's to give (`role_assign`), and a spec is whatever the
/// client wrote. A record keeps the roles it already holds. Nor does it
/// bring who launched it: the daemon says that ([`Daemon::mark_launcher`]).
fn without_daemon_labels(request: &mut Request) {
    if let Request::Run { spec }
    | Request::RunContainer { spec, .. }
    | Request::Register { spec, .. }
    | Request::ResumeTerminal { spec, .. }
    | Request::ResumeSession { spec, .. } = request
    {
        spec.full_access = false;
        spec.labels.remove(agentdocker_core::agent::ROLE_LABEL);
        spec.labels
            .remove(agentdocker_core::agent::LAUNCHED_BY_LABEL);
    }
}

#[cfg(test)]
async fn handle(daemon: Arc<Daemon>, stream: Stream) -> io::Result<()> {
    handle_gated(daemon, stream, None).await
}

async fn handle_gated(
    daemon: Arc<Daemon>,
    stream: Stream,
    mut gate: Option<Gate>,
) -> io::Result<()> {
    // Which process this is, as the kernel says, and when it was born:
    // what a request claims about who sent it is checked against it, and a
    // later process given the same pid is not taken for it.
    let peer = agentdocker_host::ipc::peer_pid(&stream)
        .ok()
        .map(|pid| (pid, agentdocker_host::procinfo::start_time(pid)));
    let (read_half, mut writer) = stream.into_split();
    let mut reader = Reader::new(read_half);

    loop {
        let line = match reader.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return write(
                    &mut writer,
                    &Response::error(ErrorCode::Invalid, error.to_string()),
                )
                .await;
            }
            Err(error) => return Err(error),
        };
        if line.trim().is_empty() {
            continue;
        }
        let frame: agentdocker_core::protocol::RequestFrame = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(err) => {
                let response =
                    Response::error(ErrorCode::Invalid, format!("malformed request: {err}"));
                write(&mut writer, &response).await?;
                continue;
            }
        };
        let mut request = frame.request;
        // A queued request owns the connection, like a waiting claim. Poll
        // disconnect first even if the wake and EOF are both already pending.
        let mut starting = false;
        if let Some(rx) = &mut gate {
            let probe = matches!(request, Request::Ping | Request::DaemonProcess);
            let phase = if probe {
                *rx.borrow_and_update()
            } else {
                // An accepted connection might first be polled after recovery.
                // Even then a client that gave up must win over the open gate.
                tokio::select! {
                    biased;
                    () = claim_eof(&mut reader) => return Ok(()),
                    phase = rx.wait_for(|phase| *phase != Startup::Waiting) => {
                        phase.map(|phase| *phase).unwrap_or(Startup::Failed)
                    }
                }
            };
            match phase {
                Startup::Ready => gate = None,
                Startup::Waiting => starting = true,
                Startup::Failed => {
                    let code = if frame.startup_retry {
                        ErrorCode::StartupFailed
                    } else {
                        ErrorCode::Unavailable
                    };
                    return write(&mut writer, &Response::error(code,
                        "The daemon stopped during startup. Nothing was applied. Try again when it starts.")).await;
                }
            }
        }
        without_daemon_labels(&mut request);
        if let Request::ResumeTerminal { launcher, .. } = &request
            && peer != Some((launcher.pid, Some(launcher.started_at)))
        {
            write(&mut writer, &Response::error(
                ErrorCode::Forbidden,
                "the reconnecting process does not match the socket peer. Run agentdocker reconnect in your own terminal",
            )).await?;
            continue;
        }
        if let Some(refusal) = daemon.admit_launch(&mut request) {
            write(&mut writer, &refusal).await?;
            continue;
        }
        if let Some(refusal) = daemon.person_refusal(peer, &request).await {
            write(&mut writer, &refusal).await?;
            continue;
        }
        if let Some(refusal) = daemon.agent_refusal(peer, &mut request).await {
            write(&mut writer, &refusal).await?;
            continue;
        }
        let mut authorized = match daemon.authorize_registration(peer, &request).await {
            Ok(authorized) => authorized,
            Err(refusal) => {
                write(&mut writer, &refusal).await?;
                continue;
            }
        };
        daemon.mark_launcher(peer, &mut request).await;
        if let Some(refusal) = daemon.authenticate_verdict(peer, &mut request).await {
            write(&mut writer, &refusal).await?;
            continue;
        }
        match daemon.authenticate_report(peer, &mut request).await {
            Err(answer) => {
                write(&mut writer, &answer).await?;
                continue;
            }
            Ok(Some(owner)) => authorized = Some(owner),
            Ok(None) => {}
        }
        match daemon.authenticate_model_report(peer, &mut request).await {
            Err(answer) => {
                write(&mut writer, &answer).await?;
                continue;
            }
            Ok(Some(reporter)) => authorized = Some(reporter),
            Ok(None) => {}
        }
        // Streaming requests own the connection until it closes.
        match request {
            Request::Subscribe {
                agent,
                topics,
                after_seq,
            } => {
                return stream_messages(
                    &daemon,
                    agent,
                    topics,
                    after_seq,
                    &mut reader,
                    &mut writer,
                )
                .await;
            }
            Request::Events { replay, ready } => {
                return stream_events(&daemon, replay, ready, &mut reader, &mut writer).await;
            }
            Request::ResumeEvents { after } => {
                return resume_events(&daemon, after.as_ref(), &mut reader, &mut writer).await;
            }
            Request::Logs {
                agent,
                follow,
                tail,
            } => return stream_logs(&daemon, &agent, follow, tail, &mut reader, &mut writer).await,
            Request::Attach { agent, cols, rows } => {
                return stream_attach(
                    &daemon,
                    &agent,
                    cols.zip(rows),
                    frame.handover_retry,
                    &mut reader,
                    &mut writer,
                )
                .await;
            }
            unary => {
                // A wait owns its connection: a claim's, or an ask's, whose
                // end must be known before its answer arrives, so the answer
                // goes to the queue rather than to nobody.
                // A standby's too: its connection closing ends it.
                let response = if matches!(
                    &unary,
                    Request::Claim { .. } | Request::Ask { .. } | Request::Standby { .. }
                ) {
                    tokio::select! {
                        biased;
                        () = claim_eof(&mut reader) => return Ok(()),
                        response = daemon.handle(unary) => response,
                    }
                } else {
                    daemon.handle_authorized(unary, authorized).await
                };
                let mut response =
                    agentdocker_core::protocol::handover_response(response, frame.handover_retry);
                if starting
                    && let Response::Pong {
                        starting,
                        authority,
                        restricted,
                        ..
                    } = &mut response
                {
                    *starting = true;
                    *authority = None;
                    *restricted = None;
                }
                write(&mut writer, &response).await?;
            }
        }
    }
}

async fn write(writer: &mut OwnedWriteHalf, response: &Response) -> io::Result<()> {
    let mut line = serde_json::to_string(response).map_err(io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await
}

/// A pending claim owns the connection. EOF or additional input cancels it;
/// clients must await its response before sending another request. This also
/// bounds memory and cancels a peer that closes after sending partial input.
async fn claim_eof(reader: &mut Reader) {
    let _ = reader.inner.fill_buf().await;
}

/// Resolves when the client closes its side (or sends garbage).
async fn client_closed(reader: &mut Reader) {
    loop {
        match reader.next_line().await {
            Ok(Some(_)) => continue,
            _ => return,
        }
    }
}

/// The inbox backlog, then — after a `lagged` frame when the bounded
/// replay left some out — the kept topic messages, oldest first, then the
/// live stream. A topic message carries its sequence, replayed or live.
async fn stream_messages(
    daemon: &Arc<Daemon>,
    agent: Option<String>,
    topics: Vec<String>,
    after_seq: Option<u64>,
    reader: &mut Reader,
    writer: &mut OwnedWriteHalf,
) -> io::Result<()> {
    let (mut subscription, mut receiver) =
        match daemon.subscribe(agent.as_deref(), topics, after_seq) {
            Ok(opened) => opened,
            Err(response) => return write(writer, &response).await,
        };
    for message in subscription.take_backlog() {
        write(writer, &Response::Message { message, seq: None }).await?;
    }
    let replay = subscription.take_topic_replay();
    if replay.skipped > 0 {
        write(
            writer,
            &Response::Lagged {
                skipped: replay.skipped,
                replay: true,
            },
        )
        .await?;
    }
    for (seq, message) in replay.messages {
        write(
            writer,
            &Response::Message {
                message,
                seq: Some(seq),
            },
        )
        .await?;
    }
    loop {
        tokio::select! {
            () = client_closed(reader) => break,
            received = receiver.recv() => match received {
                Ok(posted) => {
                    if subscription.wants(&posted) {
                        let seq = posted.topic.as_ref().map(|post| post.seq);
                        write(writer, &Response::Message { message: posted.envelope, seq }).await?;
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    warn!(skipped, "subscriber fell behind the message bus");
                    write(writer, &Response::Lagged { skipped, replay: false }).await?;
                }
                Err(RecvError::Closed) => break,
            },
        }
    }
    Ok(())
}

async fn resume_events(
    daemon: &Arc<Daemon>,
    after: Option<&agentdocker_core::EventCursor>,
    reader: &mut Reader,
    writer: &mut OwnedWriteHalf,
) -> io::Result<()> {
    let (mut receiver, replay) = match daemon.resume_events(after) {
        Ok(snapshot) => snapshot,
        Err(error) => return write(writer, &error).await,
    };
    write(
        writer,
        &Response::EventsReadyAt {
            cursor: replay.start,
        },
    )
    .await?;
    for frame in replay.frames {
        write(writer, &frame).await?;
    }
    let mut cursor = replay.head;
    write(
        writer,
        &Response::EventsCaughtUp {
            cursor: cursor.clone(),
        },
    )
    .await?;
    loop {
        tokio::select! {
            () = client_closed(reader) => break,
            received = receiver.recv() => match received {
                Ok(event) => {
                    // These notifications intentionally have no durable event
                    // row. Their change/read-set APIs provide recovery; this
                    // stream carries only the retained coordination log.
                    if event.seq == 0 && matches!(event.kind,
                        agentdocker_core::EventKind::FileChanged { .. }
                        | agentdocker_core::EventKind::AgentStale { .. }
                        | agentdocker_core::EventKind::SecretReviewChanged { .. }
                        | agentdocker_core::EventKind::AgentRestartChanged { .. }) {
                        continue;
                    }
                    // The subscription and replay snapshot were taken under
                    // one lock; every subsequent publication must be next.
                    if event.seq != cursor.seq + 1 {
                        return write(writer, &Response::error(ErrorCode::EventHistoryLost, "live event sequence is not contiguous")).await;
                    }
                    let frame = match crate::store::event_replay::live_frame(&cursor.log, event) {
                        Ok(frame) => frame,
                        Err(error) => return write(writer, &Response::error(ErrorCode::EventHistoryLost, error.to_string())).await,
                    };
                    if let Response::EventAt { cursor: next, .. } = &frame { cursor = next.clone(); }
                    write(writer, &frame).await?;
                }
                Err(RecvError::Lagged(_)) => return write(writer, &Response::error(ErrorCode::EventHistoryLost, "live event subscriber fell behind; resume from its last complete cursor")).await,
                Err(RecvError::Closed) => break,
            },
        }
    }
    Ok(())
}

async fn stream_events(
    daemon: &Arc<Daemon>,
    replay: usize,
    ready: bool,
    reader: &mut Reader,
    writer: &mut OwnedWriteHalf,
) -> io::Result<()> {
    let mut receiver = daemon.subscribe_events();
    if ready {
        write(writer, &Response::EventsReady).await?;
    }
    // Subscribe first so nothing is missed, then drop live events the replay
    // already covered: seqs are strictly increasing.
    let replayed = daemon.recent_events(replay);
    let last_replayed = replayed.last().map(|event| event.seq);
    for event in replayed {
        write(writer, &Response::Event { event }).await?;
    }
    loop {
        tokio::select! {
            () = client_closed(reader) => break,
            received = receiver.recv() => match received {
                Ok(event) => {
                    if event.seq != 0 && last_replayed.is_some_and(|seen| event.seq <= seen) {
                        continue;
                    }
                    write(writer, &Response::Event { event }).await?;
                }
                Err(RecvError::Lagged(skipped)) => {
                    warn!(skipped, "event subscriber fell behind");
                    write(writer, &Response::Lagged { skipped, replay: false }).await?;
                }
                Err(RecvError::Closed) => break,
            },
        }
    }
    Ok(())
}

/// Connect a client's terminal to a managed agent's. Output flows out,
/// keystrokes and resizes flow in on the same connection, and closing it
/// detaches without disturbing the agent — the terminal belongs to the
/// daemon, not to whoever is looking at it.
async fn stream_attach(
    daemon: &Arc<Daemon>,
    agent: &str,
    size: Option<(u16, u16)>,
    handover_retry: bool,
    reader: &mut Reader,
    writer: &mut OwnedWriteHalf,
) -> io::Result<()> {
    let id = match daemon.resolve(agent) {
        Ok(id) => id,
        Err(response) => return write(writer, &response).await,
    };
    let Some(session) = daemon.session(&id) else {
        return write(
            writer,
            &Response::error(
                ErrorCode::Invalid,
                "that agent has no terminal; start it with `run --tty`",
            ),
        )
        .await;
    };
    if let Some((cols, rows)) = size {
        let _admitted = match daemon.admit_background() {
            Ok(guard) => guard,
            Err(response) => {
                return write(
                    writer,
                    &agentdocker_core::protocol::handover_response(*response, handover_retry),
                )
                .await;
            }
        };
        let _ = session.resize(cols, rows);
    }
    // What it printed already, and what it prints next, taken together so
    // nothing falls between them or arrives twice.
    let (seen, mut output) = session.attach();
    write(writer, &Response::EventsReady).await?;
    if !seen.is_empty() {
        let frame = Response::Output {
            data: agentdocker_core::protocol::encode_bytes(&seen),
        };
        write(writer, &frame).await?;
    }
    loop {
        tokio::select! {
            received = output.recv() => match received {
                Ok(bytes) => {
                    let frame = Response::Output {
                        data: agentdocker_core::protocol::encode_bytes(&bytes),
                    };
                    write(writer, &frame).await?;
                }
                // A slow reader misses bytes rather than stalling the
                // agent; say so instead of pretending the screen is whole.
                Err(RecvError::Lagged(skipped)) => {
                    write(writer, &Response::Lagged { skipped, replay: false }).await?;
                }
                Err(RecvError::Closed) => break,
            },
            line = reader.next_line() => match line {
                Ok(Some(line)) => match serde_json::from_str::<Request>(&line) {
                    Ok(Request::AttachInput { data }) => {
                        let _admitted = match daemon.admit_background() {
                            Ok(guard) => guard,
                            Err(response) => {
                                write(writer, &agentdocker_core::protocol::handover_response(*response, handover_retry)).await?;
                                continue;
                            }
                        };
                        if let Some(bytes) = agentdocker_core::protocol::decode_bytes(&data) {
                            session.note_user_input(chrono::Utc::now());
                            if session.input.send(bytes).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Request::AttachResize { cols, rows }) => {
                        let _admitted = match daemon.admit_background() {
                            Ok(guard) => guard,
                            Err(response) => {
                                write(writer, &agentdocker_core::protocol::handover_response(*response, handover_retry)).await?;
                                continue;
                            }
                        };
                        let _ = session.resize(cols, rows);
                    }
                    // Anything else on an attached connection is a mistake
                    // worth naming rather than ignoring.
                    Ok(_) | Err(_) => {
                        write(
                            writer,
                            &Response::error(
                                ErrorCode::Invalid,
                                "an attached connection carries attach_input and attach_resize only",
                            ),
                        )
                        .await?;
                    }
                },
                // The client detached, or the connection broke. The agent
                // keeps running either way.
                Ok(None) | Err(_) => break,
            },
        }
    }
    write(writer, &Response::End).await
}

async fn stream_logs(
    daemon: &Arc<Daemon>,
    agent: &str,
    follow: bool,
    tail: usize,
    reader: &mut Reader,
    writer: &mut OwnedWriteHalf,
) -> io::Result<()> {
    let id = match daemon.resolve(agent) {
        Ok(id) => id,
        Err(response) => return write(writer, &response).await,
    };
    if let Some(record) = daemon.container_record(&id) {
        if follow {
            return write(
                writer,
                &Response::error(
                    ErrorCode::Invalid,
                    "container logs currently support snapshots; omit --follow",
                ),
            )
            .await;
        }
        match daemon.container_logs(record, tail).await {
            Ok(text) => {
                for line in text.lines() {
                    write(writer, &Response::Log { line: line.into() }).await?;
                }
                return write(writer, &Response::End).await;
            }
            Err(e) => {
                return write(
                    writer,
                    &Response::error(ErrorCode::EngineUnavailable, e.to_string()),
                )
                .await;
            }
        }
    }
    let mut follower = Follower::open(daemon.log_path(&id));
    let mut existing = follower.read().await;
    // The earlier half only when it is wanted: everything, or a tail the
    // live file cannot fill on its own.
    if tail == 0 || existing.lines().count() < tail {
        existing.insert_str(0, &follower.earlier().await);
    }
    let lines: Vec<&str> = existing.lines().collect();
    let start = if tail == 0 {
        0
    } else {
        lines.len().saturating_sub(tail)
    };
    for line in &lines[start..] {
        write(
            writer,
            &Response::Log {
                line: (*line).to_owned(),
            },
        )
        .await?;
    }
    if !follow {
        return write(writer, &Response::End).await;
    }

    let mut pending = String::new();
    let mut quiet_after_exit = 0;
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            () = client_closed(reader) => break,
            _ = ticker.tick() => {
                let chunk = follower.read().await;
                let read = chunk.len();
                pending.push_str(&chunk);
                while let Some(newline) = pending.find('\n') {
                    let line = pending[..newline].to_owned();
                    pending.drain(..=newline);
                    write(writer, &Response::Log { line }).await?;
                }
                if read == 0 && !daemon.is_live(&id) {
                    // Give the log writer a couple of ticks to flush after exit.
                    quiet_after_exit += 1;
                    if quiet_after_exit >= 2 {
                        if !pending.is_empty() {
                            write(writer, &Response::Log { line: std::mem::take(&mut pending) }).await?;
                        }
                        write(writer, &Response::End).await?;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// A reader of a session log across its rotations. It holds the file it
/// reads, so a rotation (the owner renames the file to `<name>.1` and
/// starts a new one) cannot take unread lines away: each read drains the
/// held file, then, when the path names another file, drains the held
/// one once more (for what was written just before the rename), switches
/// to the new one and drains that from its start. Identity is the file's
/// (`same_file`), not its size: a new file that has already outgrown the
/// old one is still a new file. One rotation per read is followed; a
/// second in the same interval is beyond it.
struct Follower {
    path: PathBuf,
    held: Option<(File, same_file::Handle)>,
    /// The files already read, newest last, so the earlier half is not
    /// shown again when it is one of them.
    seen: Vec<same_file::Handle>,
}

impl Follower {
    fn open(path: PathBuf) -> Self {
        Self {
            path,
            held: None,
            seen: Vec::new(),
        }
    }

    /// Everything not yet read: the rest of the held file, then the whole
    /// of a new one when the path has moved on.
    async fn read(&mut self) -> String {
        self.read_with(|| ()).await
    }

    /// `read`, with `between` run after the held file is drained and
    /// before the path is checked: where a rotation lands in a test.
    async fn read_with(&mut self, between: impl FnOnce()) -> String {
        let mut text = String::new();
        if self.held.is_none() {
            let path = self.path.clone();
            self.held = self.hold(&path).await;
        }
        if let Some((file, _)) = &mut self.held {
            text.push_str(&Self::drain(file).await);
        }
        between();
        if let Some((mut fresh, handle)) = self.switched().await {
            if let Some((old, _)) = &mut self.held {
                text.push_str(&Self::drain(old).await);
            }
            text.push_str(&Self::drain(&mut fresh).await);
            self.held = Some((fresh, handle));
        }
        text
    }

    /// The rotated half, unless it is a file already read: a rotation
    /// between the two reads of the first snapshot would otherwise show
    /// the same text twice.
    async fn earlier(&mut self) -> String {
        let rotated = paths::rotated_log(&self.path);
        match self.hold(&rotated).await {
            Some((mut file, _)) => Self::drain(&mut file).await,
            None => String::new(),
        }
    }

    /// Open `path` and remember it as read; `None` when it is not there,
    /// or when it was read already (a rotated half that is the file this
    /// follower held).
    async fn hold(&mut self, path: &Path) -> Option<(File, same_file::Handle)> {
        let path = path.to_path_buf();
        let (file, handle, seen) = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&path).ok()?;
            let handle = same_file::Handle::from_file(file.try_clone().ok()?).ok()?;
            let seen = same_file::Handle::from_file(file.try_clone().ok()?).ok()?;
            Some((File::from_std(file), handle, seen))
        })
        .await
        .ok()
        .flatten()?;
        if self.seen.contains(&seen) {
            return None;
        }
        self.seen.push(seen);
        if self.seen.len() > 2 {
            self.seen.remove(0);
        }
        Some((file, handle))
    }

    /// The file the path names now, when it is not the one held.
    async fn switched(&mut self) -> Option<(File, same_file::Handle)> {
        let held = self.held.as_ref()?.1.as_file().try_clone().ok()?;
        let held = same_file::Handle::from_file(held).ok()?;
        let path = self.path.clone();
        let same = tokio::task::spawn_blocking(move || {
            same_file::Handle::from_path(&path).is_ok_and(|there| there == held)
        })
        .await
        .unwrap_or(true);
        if same {
            return None;
        }
        self.hold(&self.path.clone()).await
    }

    /// From the file's position to its end; the position moves with it.
    async fn drain(file: &mut File) -> String {
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).await.is_err() {
            return String::new();
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// A distinct socket prevents optional-token bypass through the host endpoint.
/// The restricted endpoint is optional: when it cannot be served the daemon
/// says so, marks container access off so new grants are refused, and
/// keeps serving the host socket. Never returns.
pub async fn restricted_endpoint(
    daemon: Arc<Daemon>,
    socket: PathBuf,
    inherited: Option<Listener>,
) {
    if let Err(err) = serve_restricted(daemon.clone(), socket.clone(), inherited).await {
        tracing::error!(%err, socket = %socket.display(), "restricted endpoint unavailable; container access is off");
        daemon.hold_restricted(Err(io::Error::other(format!("{err:#}"))));
        daemon.restricted_unavailable(format!("{err:#}"));
    }
    std::future::pending::<()>().await;
}

/// Bind the restricted endpoint on `socket`, or refuse when something else
/// already answers there.
pub async fn bind_restricted(daemon: &Daemon, socket: &Path) -> anyhow::Result<Listener> {
    if socket == daemon.socket {
        anyhow::bail!("restricted and host sockets must differ");
    }
    require_fits(socket)?;
    prepare_socket_parent(&daemon.home, socket)?;
    #[cfg(unix)]
    if socket.exists() {
        if Stream::connect(socket).await.is_ok() {
            anyhow::bail!("restricted endpoint is already listening");
        }
        std::fs::remove_file(socket)?;
    }
    let listener =
        Listener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serve the restricted endpoint on `socket`, binding it unless a
/// predecessor handed the listener over. Returns only on failure; the
/// daemon's main treats that as "container access is off", not as a
/// reason to stop serving the host socket.
pub async fn serve_restricted(
    daemon: Arc<Daemon>,
    socket: PathBuf,
    inherited: Option<Listener>,
) -> anyhow::Result<()> {
    let listener = match inherited {
        Some(listener) => listener,
        None => bind_restricted(&daemon, &socket).await?,
    };
    info!(socket = %socket.display(), "restricted endpoint listening");
    daemon.restricted_listening(socket.clone());
    // The listener is kept for a handover on Unix; Windows hands nothing
    // over and keeps nothing.
    #[cfg(unix)]
    daemon.hold_restricted(listener_fd(&listener));
    #[cfg(windows)]
    daemon.hold_restricted(Ok(()));
    let mut delay = Duration::from_millis(10);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(connection) => {
                delay = Duration::from_millis(10);
                connection
            }
            Err(error) if transient_accept_failure(&error) => {
                warn!(%error, "temporary accept failure on the restricted endpoint; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let daemon = daemon.clone();
        tokio::spawn(async move {
            // Bounded admission also limits unauthenticated, idle connections.
            let _ = tokio::time::timeout(
                Duration::from_secs(30),
                restricted_connection(daemon, stream),
            )
            .await;
        });
    }
}

/// Whether an accept failed for want of descriptors, which passes: a
/// Unix errno pair, and on Windows the handle limit's own error.
#[cfg(unix)]
fn descriptors_exhausted(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(nix::libc::ENFILE | nix::libc::EMFILE)
    )
}

/// `ERROR_TOO_MANY_OPEN_FILES`, `ERROR_NO_SYSTEM_RESOURCES` and `WSAEMFILE`.
#[cfg(windows)]
fn descriptors_exhausted(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(4 | 1450 | 10024))
}

/// A directory-mounted proxy reconnects to the restricted socket after daemon restart.
#[cfg(unix)]
pub(crate) async fn serve_workspace(listener: Listener, target: std::path::PathBuf) {
    let mut delay = Duration::from_millis(10);
    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(connection) => {
                delay = Duration::from_millis(10);
                connection
            }
            Err(error) if transient_accept_failure(&error) => {
                debug!(%error,"temporary workspace accept failure; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
                continue;
            }
            Err(error) => {
                warn!(%error,"workspace listener failed; reconciliation will rebuild it");
                return;
            }
        };
        let target = target.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(30), async move {
                let mut upstream = Stream::connect(target).await?;
                tokio::io::copy_bidirectional(&mut stream, &mut upstream).await
            })
            .await;
        });
    }
}
/// A socket path the kernel would refuse is refused here first, with the
/// limit and the way out spelled out.
fn require_fits(socket: &Path) -> anyhow::Result<()> {
    if paths::fits_socket(socket) {
        return Ok(());
    }
    anyhow::bail!(
        "socket path {} is {} bytes; this OS allows {} — set AGENTDOCKER_SOCKET to a shorter path or use a shorter AGENTDOCKER_HOME",
        socket.display(),
        socket.as_os_str().len(),
        paths::SOCKET_PATH_MAX
    )
}

/// The socket's directory, created: the home's own is simply made, the
/// short fallback under the runtime directory must be ours alone.
#[cfg(unix)]
fn prepare_socket_parent(home: &Path, socket: &Path) -> anyhow::Result<()> {
    let Some(parent) = socket.parent() else {
        return Ok(());
    };
    if parent == paths::socket_dir(home) && parent != home {
        dirs::ensure_private_dir(parent)
            .with_context(|| format!("socket directory {} is unusable", parent.display()))?;
    } else {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

#[cfg(windows)]
fn prepare_socket_parent(_home: &Path, socket: &Path) -> anyhow::Result<()> {
    dirs::check_socket_parent(socket).map_err(Into::into)
}

async fn restricted_frame(
    reader: &mut BufReader<Stream>,
) -> io::Result<agentdocker_core::protocol::RequestFrame> {
    let mut line = String::new();
    (&mut *reader)
        .take(1024 * 1024 + 1)
        .read_line(&mut line)
        .await?;
    if line.len() > 1024 * 1024 || !line.ends_with('\n') {
        return Err(io::Error::other("invalid frame length"));
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}
async fn restricted_reply(reader: &mut BufReader<Stream>, response: &Response) -> io::Result<()> {
    let mut line = serde_json::to_vec(response).map_err(io::Error::other)?;
    line.push(b'\n');
    reader.get_mut().write_all(&line).await
}

async fn restricted_connection(daemon: Arc<Daemon>, stream: Stream) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let token = match restricted_frame(&mut reader).await?.request {
        Request::Authenticate { token } => token,
        _ => {
            return restricted_reply(
                &mut reader,
                &Response::error(ErrorCode::Forbidden, "authentication required"),
            )
            .await;
        }
    };
    if let Err(response) = daemon.restricted_request(&token, Request::Ping) {
        return restricted_reply(&mut reader, &response).await;
    }
    restricted_reply(&mut reader, &Response::Ok).await?;
    let frame = restricted_frame(&mut reader).await?;
    let request = match daemon.restricted_request(&token, frame.request) {
        Ok(request) => request,
        Err(response) => return restricted_reply(&mut reader, &response).await,
    };
    let response = daemon.handle(request).await;
    let response = agentdocker_core::protocol::handover_response(response, frame.handover_retry);
    restricted_reply(&mut reader, &response).await
}

/// A second handle on a listening socket, for a later handover.
#[cfg(unix)]
pub(crate) fn listener_fd(listener: &Listener) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsFd;
    listener.as_fd().try_clone_to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{AgentSpec, EventKind, LeaseMode};

    fn append(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
    }

    #[tokio::test]
    async fn a_follower_reads_across_a_rotation_without_losing_the_moved_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent.log");
        let rotated = paths::rotated_log(&path);
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let mut follower = Follower::open(path.clone());
        assert_eq!(follower.read().await, "one\ntwo\n");
        assert_eq!(follower.earlier().await, "", "nothing rotated yet");
        // Written after the last read, then moved by a rotation the
        // follower did not see happen; the new file is already longer than
        // the old one was, so size says nothing.
        append(&path, "three\n");
        std::fs::rename(&path, &rotated).unwrap();
        std::fs::write(&path, "four four four four four\n").unwrap();
        assert_eq!(follower.read().await, "three\nfour four four four four\n");
        assert_eq!(follower.read().await, "");
        append(&path, "five\n");
        assert_eq!(follower.read().await, "five\n");
    }

    #[tokio::test]
    async fn a_rotation_between_the_drain_and_the_check_loses_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent.log");
        let rotated = paths::rotated_log(&path);
        std::fs::write(&path, "one\n").unwrap();
        let mut follower = Follower::open(path.clone());
        assert_eq!(follower.read().await, "one\n");
        // The owner's last line before the rename, the rename and the
        // first line after, all between this read's drain and its check.
        let text = follower
            .read_with(|| {
                append(&path, "tail\n");
                std::fs::rename(&path, &rotated).unwrap();
                std::fs::write(&path, "new\n").unwrap();
            })
            .await;
        assert_eq!(text, "tail\nnew\n");
        assert_eq!(follower.read().await, "");
    }

    #[tokio::test]
    async fn the_first_snapshot_does_not_show_a_file_it_read_as_its_own_earlier_half() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent.log");
        let rotated = paths::rotated_log(&path);
        // Rotated between the snapshot's drain and its check: the read
        // shows both files, and the "earlier" file is one of them.
        std::fs::write(&path, "old\n").unwrap();
        let mut follower = Follower::open(path.clone());
        let text = follower
            .read_with(|| {
                std::fs::rename(&path, &rotated).unwrap();
                std::fs::write(&path, "new\n").unwrap();
            })
            .await;
        assert_eq!(text, "old\nnew\n");
        assert_eq!(follower.earlier().await, "");
        // Rotated between the snapshot's two reads instead: the same.
        std::fs::write(&path, "held\n").unwrap();
        let mut follower = Follower::open(path.clone());
        assert_eq!(follower.read().await, "held\n");
        std::fs::rename(&path, &rotated).unwrap();
        std::fs::write(&path, "next\n").unwrap();
        assert_eq!(follower.earlier().await, "");
        assert_eq!(follower.read().await, "next\n");
        // An earlier half nobody read is shown.
        std::fs::write(&rotated, "before\n").unwrap();
        std::fs::write(&path, "live\n").unwrap();
        let mut follower = Follower::open(path.clone());
        assert_eq!(follower.read().await, "live\n");
        assert_eq!(follower.earlier().await, "before\n");
    }

    #[tokio::test]
    async fn attached_terminal_fences_input_and_resize_but_keeps_output() {
        async fn send(client: &mut BufReader<Stream>, request: Request, capable: bool) {
            let line = if capable {
                agentdocker_core::protocol::request_json(&request).unwrap()
            } else {
                serde_json::to_string(&request).unwrap()
            } + "\n";
            client.get_mut().write_all(line.as_bytes()).await.unwrap();
        }
        async fn next(client: &mut BufReader<Stream>) -> Response {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        for capable in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let daemon =
                Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
            let Response::Agent { agent } = daemon.handle(Request::Run { spec: AgentSpec {
                name: "terminal-fence".into(), tty: true, workdir: Some(tmp.path().into()),
                command: vec!["sh".into(), "-c".into(), "stty -echo; printf 'ready\\n'; while ! test -f go; do sleep .01; done; printf 'during-fence\\n'; read value; stty size; printf 'input:%s\\n' \"$value\"".into()],
                ..Default::default()
            }}).await else { panic!("terminal did not start") };
            let target = agent.id.to_string();
            let testing = daemon.clone();
            let go = tmp.path().join("go");
            let mut trial = tokio::spawn(async move {
                let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
                let serving = tokio::spawn(handle(testing.clone(), server));
                let mut client = BufReader::new(client);
                send(
                    &mut client,
                    Request::Attach {
                        agent: target.clone(),
                        cols: Some(80),
                        rows: Some(24),
                    },
                    capable,
                )
                .await;
                assert!(matches!(next(&mut client).await, Response::EventsReady));
                let mut text = String::new();
                while !text.contains("ready") {
                    if let Response::Output { data } = next(&mut client).await {
                        text.push_str(&String::from_utf8_lossy(
                            &agentdocker_core::protocol::decode_bytes(&data).unwrap(),
                        ));
                    }
                }
                testing.offer_transfer(1).unwrap();
                // A new viewer's initial resize is also a mutation, even
                // before its output stream has been established.
                let (new_client, new_server) = agentdocker_host::ipc::pair().await.unwrap();
                let new_serving = tokio::spawn(handle(testing.clone(), new_server));
                let mut new_client = BufReader::new(new_client);
                send(
                    &mut new_client,
                    Request::Attach {
                        agent: target,
                        cols: Some(132),
                        rows: Some(55),
                    },
                    capable,
                )
                .await;
                assert!(
                    matches!(next(&mut new_client).await, Response::Error { code, .. } if code == if capable { ErrorCode::Transferring } else { ErrorCode::Unavailable })
                );
                drop(new_client);
                new_serving.await.unwrap().unwrap();
                // Output is legal while fenced and shares this duplex stream
                // with input/resize errors. Force some output to be waiting
                // before sending a refused mutation, without consuming it.
                std::fs::write(go, "").unwrap();
                assert!(
                    !tokio::time::timeout(Duration::from_secs(5), client.fill_buf())
                        .await
                        .unwrap()
                        .unwrap()
                        .is_empty()
                );
                for request in [
                    Request::AttachInput {
                        data: agentdocker_core::protocol::encode_bytes(b"blocked\n"),
                    },
                    Request::AttachResize {
                        cols: 111,
                        rows: 44,
                    },
                ] {
                    send(&mut client, request, capable).await;
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            match next(&mut client).await {
                                Response::Output { data } => {
                                    text.push_str(&String::from_utf8_lossy(
                                        &agentdocker_core::protocol::decode_bytes(&data).unwrap(),
                                    ));
                                }
                                Response::Error { code, .. } => {
                                    assert_eq!(
                                        code,
                                        if capable {
                                            ErrorCode::Transferring
                                        } else {
                                            ErrorCode::Unavailable
                                        }
                                    );
                                    break;
                                }
                                other => panic!("expected fenced refusal or output: {other:?}"),
                            }
                        }
                    })
                    .await
                    .expect("fenced mutation did not receive its refusal");
                }
                while !text.contains("during-fence") {
                    if let Response::Output { data } = next(&mut client).await {
                        text.push_str(&String::from_utf8_lossy(
                            &agentdocker_core::protocol::decode_bytes(&data).unwrap(),
                        ));
                    }
                }
                assert!(testing.abort_transfer("trial continues"));
                send(
                    &mut client,
                    Request::AttachInput {
                        data: agentdocker_core::protocol::encode_bytes(b"accepted\n"),
                    },
                    capable,
                )
                .await;
                loop {
                    match next(&mut client).await {
                        Response::Output { data } => text.push_str(&String::from_utf8_lossy(
                            &agentdocker_core::protocol::decode_bytes(&data).unwrap(),
                        )),
                        Response::End => break,
                        other => panic!("unexpected terminal frame: {other:?}"),
                    }
                }
                assert!(text.contains("input:accepted"), "{text}");
                assert!(!text.contains("input:blocked"), "{text}");
                assert!(
                    text.contains("24 80"),
                    "refused resize changed the terminal: {text}"
                );
                drop(client);
                serving.await.unwrap().unwrap();
            });
            let result = tokio::time::timeout(Duration::from_secs(15), &mut trial).await;
            if result.is_err() {
                trial.abort();
                let _ = trial.await;
            }
            daemon.abort_transfer("test cleanup");
            let _ = daemon
                .handle(Request::Stop {
                    agent: agent.id.to_string(),
                    force: true,
                })
                .await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while daemon.is_live(&agent.id) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !daemon.is_live(&agent.id),
                "owned terminal survived cleanup"
            );
            result.unwrap().unwrap();
        }
    }

    #[test]
    fn a_client_launch_or_registration_brings_no_role_and_no_launcher() {
        let spec = AgentSpec {
            labels: [
                ("role".to_owned(), "reviewer".to_owned()),
                ("launched_by".to_owned(), "user".to_owned()),
                ("team".to_owned(), "a".to_owned()),
            ]
            .into(),
            ..Default::default()
        };
        for mut request in [
            Request::Run { spec: spec.clone() },
            Request::Register {
                spec: spec.clone(),
                pid: None,
                session: None,
            },
            Request::ResumeSession {
                agent: "a".into(),
                spec: spec.clone(),
            },
        ] {
            without_daemon_labels(&mut request);
            let (Request::Run { spec }
            | Request::Register { spec, .. }
            | Request::ResumeSession { spec, .. }) = &request
            else {
                unreachable!()
            };
            assert!(!spec.labels.contains_key("role"));
            assert!(!spec.labels.contains_key("launched_by"));
            assert_eq!(spec.labels["team"], "a", "other labels stay");
        }
    }

    /// Over the socket, a launch from the person's process (here the
    /// daemon's own, which is trusted) says the person launched it; a
    /// registration says nothing of it, whatever its spec wrote.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_launch_by_the_person_says_so_and_a_registration_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let task = tokio::spawn(handle(daemon.clone(), server));
        let mut client = BufReader::new(client);
        let claimed: std::collections::BTreeMap<String, String> =
            [("launched_by".to_owned(), "user".to_owned())].into();
        for (request, launched) in [
            (
                Request::Run {
                    spec: AgentSpec {
                        name: "launched".into(),
                        command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
                        ..Default::default()
                    },
                },
                true,
            ),
            (
                Request::Register {
                    spec: AgentSpec {
                        name: "registered".into(),
                        labels: claimed,
                        ..Default::default()
                    },
                    pid: None,
                    session: None,
                },
                false,
            ),
        ] {
            let line = serde_json::to_string(&request).unwrap() + "\n";
            client.get_mut().write_all(line.as_bytes()).await.unwrap();
            let mut reply = String::new();
            client.read_line(&mut reply).await.unwrap();
            let Ok(Response::Agent { agent }) = serde_json::from_str::<Response>(&reply) else {
                panic!("{reply}")
            };
            assert_eq!(agent.launched_by_person(), launched, "{agent:?}");
        }
        drop(client);
        let _ = task.await;
    }

    async fn startup_request(daemon: Arc<Daemon>, gate: Gate, line: &str) -> BufReader<Stream> {
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        client
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        tokio::spawn(handle_gated(daemon, server, Some(gate)));
        BufReader::new(client)
    }

    async fn startup_reply(client: &mut BufReader<Stream>) -> Response {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn startup_probes_write_nothing_and_only_connected_clients_are_admitted() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        let db = rusqlite::Connection::open(tmp.path().join(paths::STATE_DB_FILE)).unwrap();
        let counts = || {
            ["agents", "journal", "events"].map(|table| {
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
            })
        };
        let before = counts();
        let (tx, gate) = tokio::sync::watch::channel(Startup::Waiting);
        let request = |line: &'static str| startup_request(daemon.clone(), gate.clone(), line);
        let mut waiting = request(r#"{"op":"register","spec":{"name":"waiting"}}"#).await;
        let abandoned = request(r#"{"op":"register","spec":{"name":"abandoned"}}"#).await;
        let mut ping = request(r#"{"op":"ping"}"#).await;
        let mut owner = request(r#"{"op":"daemon_process"}"#).await;
        assert!(matches!(
            startup_reply(&mut ping).await,
            Response::Pong {
                starting: true,
                authority: None,
                restricted: None,
                ..
            }
        ));
        assert!(matches!(startup_reply(&mut owner).await,
            Response::DaemonProcess { pid, .. } if pid == std::process::id()));
        assert_eq!(before, counts());
        drop(abandoned);
        tokio::task::yield_now().await;
        tx.send_replace(Startup::Ready);
        assert!(matches!(
            startup_reply(&mut waiting).await,
            Response::Agent { .. }
        ));
        assert_eq!(counts()[0], before[0] + 1);
        assert!(matches!(
            daemon
                .handle(Request::Inspect {
                    agent: "abandoned".into()
                })
                .await,
            Response::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn startup_drops_abandoned_claims_and_waits_to_send() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "worker".into(),
                    ..Default::default()
                },
                pid: None,
                session: None,
            })
            .await
        else {
            panic!()
        };
        let (tx, gate) = tokio::sync::watch::channel(Startup::Waiting);
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let abandoned = tokio::spawn(handle_gated(daemon.clone(), server, Some(gate.clone())));
        client
            .write_all(b"{\"op\":\"claim\",\"agent\":\"worker\",\"resource\":\"task:held\"}\n")
            .await
            .unwrap();
        let mut send = startup_request(daemon.clone(),gate,
            r#"{"op":"send","from":"worker","to":"worker","kind":"chat","payload":{"text":"hello"}}"#).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), send.fill_buf())
                .await
                .is_err()
        );
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), abandoned)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tx.send_replace(Startup::Ready);
        let reply = startup_reply(&mut send).await;
        assert!(matches!(reply, Response::Sent { .. }), "{reply:?}");
        let leases = daemon
            .handle(Request::Leases {
                agent: Some(agent.id.to_string()),
                resource: None,
            })
            .await;
        assert!(
            matches!(leases, Response::Leases { ref leases, .. } if leases.is_empty()),
            "{leases:?}"
        );
    }

    #[tokio::test]
    async fn startup_cancel_refuses_waiters_even_on_sender_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        for capable in [true, false] {
            let (tx, gate) = tokio::sync::watch::channel(Startup::Waiting);
            let line = format!(
                r#"{{"op":"register","spec":{{"name":"never"}},"startup_retry":{capable}}}"#
            );
            let mut client = startup_request(daemon.clone(), gate, &line).await;
            tokio::task::yield_now().await;
            if capable {
                drop(tx);
            } else {
                tx.send_replace(Startup::Failed);
            }
            let Response::Error { code, message, .. } = startup_reply(&mut client).await else {
                panic!()
            };
            assert!(message.contains("Nothing was applied"));
            assert_eq!(
                code,
                if capable {
                    ErrorCode::StartupFailed
                } else {
                    ErrorCode::Unavailable
                }
            );
        }
        assert!(matches!(
            daemon
                .handle(Request::Inspect {
                    agent: "never".into()
                })
                .await,
            Response::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn handover_refusal_is_decodable_for_legacy_clients_and_safe_to_retry() {
        for capable in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let daemon =
                Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
            daemon.offer_transfer(1).unwrap();
            let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
            let task = tokio::spawn(handle(daemon.clone(), server));
            let mut client = BufReader::new(client);
            let request = Request::Register {
                spec: AgentSpec {
                    name: "retry-once".into(),
                    ..Default::default()
                },
                pid: None,
                session: None,
            };
            let line = if capable {
                agentdocker_core::protocol::request_json(&request).unwrap()
            } else {
                serde_json::to_string(&request).unwrap()
            } + "\n";
            client.get_mut().write_all(line.as_bytes()).await.unwrap();
            let mut reply = String::new();
            client.read_line(&mut reply).await.unwrap();
            let response: Response = serde_json::from_str(&reply).unwrap();
            assert!(
                matches!(response, Response::Error { code, .. } if code == if capable { ErrorCode::Transferring } else { ErrorCode::Unavailable })
            );
            assert!(matches!(
                daemon
                    .handle(Request::Inspect {
                        agent: "retry-once".into()
                    })
                    .await,
                Response::Error {
                    code: ErrorCode::NotFound,
                    ..
                }
            ));
            assert!(daemon.abort_transfer("candidate refused"));
            client.get_mut().write_all(line.as_bytes()).await.unwrap();
            reply.clear();
            client.read_line(&mut reply).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<Response>(&reply).unwrap(),
                Response::Agent { .. }
            ));
            drop(client);
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn checked_event_resume_covers_disconnect_replay_and_concurrent_live_tail() {
        async fn next(client: &mut BufReader<Stream>) -> Response {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        async fn connect(
            daemon: Arc<Daemon>,
            after: Option<agentdocker_core::EventCursor>,
        ) -> (BufReader<Stream>, tokio::task::JoinHandle<io::Result<()>>) {
            let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
            let task = tokio::spawn(handle(daemon, server));
            let mut client = BufReader::new(client);
            client
                .get_mut()
                .write_all(
                    (serde_json::to_string(&Request::ResumeEvents { after }).unwrap() + "\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            (client, task)
        }
        async fn register(daemon: &Arc<Daemon>, name: &str) {
            assert!(matches!(
                daemon
                    .handle(Request::Register {
                        spec: AgentSpec {
                            name: name.into(),
                            ..AgentSpec::default()
                        },
                        pid: None,
                        session: None,
                    })
                    .await,
                Response::Agent { .. }
            ));
        }
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        let (mut client, task) = connect(daemon.clone(), None).await;
        let Response::EventsReadyAt { cursor: start } = next(&mut client).await else {
            panic!()
        };
        assert!(
            matches!(next(&mut client).await, Response::EventsCaughtUp { cursor } if cursor == start)
        );
        drop(client);
        task.await.unwrap().unwrap();
        register(&daemon, "during-disconnect").await;
        let replay_head = daemon.recent_events(1).last().unwrap().seq;
        let (mut client, task) = connect(daemon.clone(), Some(start.clone())).await;
        assert!(
            matches!(next(&mut client).await, Response::EventsReadyAt { cursor } if cursor == start)
        );
        // Publication after readiness races with replay on the wire, but must
        // follow the captured replay head exactly once.
        daemon
            .record_fs_changes(
                vec![crate::daemon::Observed {
                    checkout: crate::daemon::Checkout {
                        project: "fixture".into(),
                        dir: tmp.path().to_path_buf(),
                        worktree: None,
                    },
                    path: "changed.txt".into(),
                    kind: agentdocker_core::ChangeKind::Modified,
                }],
                Vec::new(),
            )
            .await;
        register(&daemon, "during-replay").await;
        let final_head = daemon.recent_events(1).last().unwrap().seq;
        let mut previous = start;
        let mut caught_up = false;
        while previous.seq < final_head {
            match next(&mut client).await {
                Response::EventAt { cursor, event } => {
                    assert_eq!(cursor.log, previous.log);
                    assert_eq!(cursor.seq, previous.seq + 1);
                    assert_eq!(event.seq, cursor.seq);
                    previous = cursor;
                }
                Response::EventsCaughtUp { cursor } => {
                    assert!(!caught_up);
                    assert_eq!(cursor, previous);
                    assert_eq!(cursor.seq, replay_head);
                    caught_up = true;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(caught_up);
        drop(client);
        task.await.unwrap().unwrap();
        previous.log = "f".repeat(32);
        let (mut client, task) = connect(daemon, Some(previous)).await;
        assert!(matches!(
            next(&mut client).await,
            Response::Error {
                code: ErrorCode::EventHistoryLost,
                ..
            }
        ));
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn host_frames_are_bounded_before_decoding_with_or_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        for newline in [false, true] {
            let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
            let task = tokio::spawn(handle(daemon.clone(), server));
            let mut client = BufReader::new(client);
            let mut frame = vec![b' '; HOST_REQUEST_BYTES + 1];
            if newline {
                frame.push(b'\n');
            }
            let _ = client.get_mut().write_all(&frame).await;
            let mut reply = String::new();
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut reply))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                serde_json::from_str::<Response>(&reply).unwrap(),
                Response::Error { code: ErrorCode::Invalid, message, .. }
                    if message.contains("request frame exceeds")
            ));
            task.await.unwrap().unwrap();
        }

        // A frame exactly at the limit remains valid, and the byte budget
        // resets for the next request on the same connection.
        let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let task = tokio::spawn(handle(daemon, server));
        let mut client = BufReader::new(client);
        let mut frame = b"{\"op\":\"ping\"}".to_vec();
        frame.resize(HOST_REQUEST_BYTES - 1, b' ');
        frame.push(b'\n');
        client.get_mut().write_all(&frame).await.unwrap();
        for second in [false, true] {
            if second {
                client
                    .get_mut()
                    .write_all(b"{\"op\":\"ping\"}\n")
                    .await
                    .unwrap();
            }
            let mut reply = String::new();
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut reply))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                serde_json::from_str::<Response>(&reply).unwrap(),
                Response::Pong { .. }
            ));
        }
        drop(client);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelled_host_read_retains_partial_input_and_its_byte_budget() {
        async fn cancel_after_reading(reader: &mut Reader, bytes: usize) {
            use std::future::{Future, poll_fn};
            use std::task::Poll;

            tokio::time::timeout(
                Duration::from_secs(10),
                poll_fn(|cx| {
                    // Drop the read future whenever it yields, as a streaming
                    // select does. Keep polling until the requested bytes have
                    // arrived; elapsed time does not establish read progress.
                    let polled = {
                        let mut line = std::pin::pin!(reader.next_line());
                        line.as_mut().poll(cx)
                    };
                    assert!(
                        polled.is_pending(),
                        "unterminated frame completed: {polled:?}"
                    );
                    assert!(reader.pending.len() <= bytes);
                    if reader.pending.len() == bytes {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("reader made no progress to the cancellation boundary");
        }

        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let (read, _write) = server.into_split();
        let mut reader = Reader::new(read);
        client.write_all(b"{\"op\":").await.unwrap();
        cancel_after_reading(&mut reader, b"{\"op\":".len()).await;
        client.write_all(b"\"ping\"}\r\n").await.unwrap();
        assert_eq!(
            reader.next_line().await.unwrap().unwrap(),
            "{\"op\":\"ping\"}"
        );

        let sending = tokio::spawn(async move {
            for chunk in vec![b' '; HOST_REQUEST_BYTES].chunks(32 * 1024) {
                client.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
            client
        });
        cancel_after_reading(&mut reader, HOST_REQUEST_BYTES).await;
        let mut client = tokio::time::timeout(Duration::from_secs(2), sending)
            .await
            .expect("the frame writer must finish before checking cancellation")
            .unwrap();
        assert_eq!(reader.pending.len(), HOST_REQUEST_BYTES);
        client.write_all(b"\n").await.unwrap();
        assert_eq!(
            reader.next_line().await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn restricted_socket_requires_auth_and_rechecks_revocation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "worker".into(),
                    workdir: Some(root),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await;
        let Response::Access { token, grant, .. } = daemon
            .handle(Request::GrantAccess {
                agent: "worker".into(),
                container_root: "/workspace".into(),
                ttl_secs: 60,
            })
            .await
        else {
            panic!()
        };
        let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let task = tokio::spawn(restricted_connection(daemon.clone(), server));
        let mut client = BufReader::new(client);
        client
            .get_mut()
            .write_all(b"{\"op\":\"ping\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&line).unwrap(),
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        task.await.unwrap().unwrap();
        let (client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let task = tokio::spawn(restricted_connection(daemon.clone(), server));
        let mut client = BufReader::new(client);
        let auth = serde_json::to_string(&Request::Authenticate {
            token: token.clone(),
        })
        .unwrap()
            + "\n";
        client.get_mut().write_all(auth.as_bytes()).await.unwrap();
        line.clear();
        client.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Response>(&line).unwrap(),
            Response::Ok
        );
        // A valid credential must not allow an oversized operation through the
        // frame reader. The connection closes without acquiring its lease.
        let (oversized, server) = agentdocker_host::ipc::pair().await.unwrap();
        let oversized_task = tokio::spawn(restricted_connection(daemon.clone(), server));
        let mut oversized = BufReader::new(oversized);
        oversized
            .get_mut()
            .write_all(auth.as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        oversized.read_line(&mut reply).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&reply).unwrap(),
            Response::Ok
        ));
        let frame = serde_json::to_string(&Request::Claim {
            agent: "worker".into(),
            resource: "path:/workspace/oversized".into(),
            mode: LeaseMode::Exclusive,
            amount: None,
            ttl_secs: 60,
            wait_secs: 0,
            priority: 0,
            note: Some("x".repeat(1024 * 1024)),
            automatic: false,
            actor: None,
            fresh: false,
        })
        .unwrap()
            + "\n";
        let _ = oversized.get_mut().write_all(frame.as_bytes()).await;
        reply.clear();
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            oversized.read_line(&mut reply),
        )
        .await
        .unwrap();
        assert!(matches!(closed, Ok(0) | Err(_)));
        assert!(oversized_task.await.unwrap().is_err());
        assert!(
            matches!(daemon.handle(Request::Leases { agent: Some("worker".into()), resource: None }).await, Response::Leases { leases } if leases.is_empty())
        );

        daemon.handle(Request::RevokeAccess { grant }).await;
        client
            .get_mut()
            .write_all(b"{\"op\":\"ping\"}\n")
            .await
            .unwrap();
        line.clear();
        client.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&line).unwrap(),
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn disconnected_waiter_never_acquires_after_release() {
        let tmp = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        for name in ["holder", "waiter"] {
            daemon
                .handle(Request::Register {
                    spec: AgentSpec {
                        name: name.into(),
                        ..AgentSpec::default()
                    },
                    pid: None,
                    session: None,
                })
                .await;
        }
        daemon
            .handle(Request::Claim {
                agent: "holder".into(),
                resource: "task:wait".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await;
        let mut events = daemon.subscribe_events();
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let running = tokio::spawn(handle(daemon.clone(), server));
        client.write_all(b"{\"op\":\"claim\",\"agent\":\"waiter\",\"resource\":\"task:wait\",\"wait_secs\":5}\n").await.unwrap();
        while !matches!(
            events.recv().await.unwrap().kind,
            EventKind::LeaseConflict { .. }
        ) {}
        // Partial pipelined input must not hide the subsequent disconnect.
        client.write_all(b"{\"op\":").await.unwrap();
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        daemon
            .handle(Request::ReleaseAll {
                agent: "holder".into(),
                summary: None,
                summary_source: agentdocker_core::SummarySource::Explicit,
                only_automatic: false,
                actor: None,
            })
            .await;
        assert!(
            matches!(daemon.handle(Request::Leases{agent:Some("waiter".into()),resource:None}).await,Response::Leases{leases} if leases.is_empty())
        );
    }

    /// An ask whose client went away is over: its answer, arriving later,
    /// is the queue's, with nothing held for a connection that no longer
    /// exists.
    #[tokio::test]
    async fn a_disconnected_ask_leaves_its_answer_to_the_queue() {
        let tmp = tempfile::TempDir::new().unwrap();
        let daemon = Arc::new(Daemon::open(tmp.path().into(), tmp.path().join("sock")).unwrap());
        for name in ["asker", "recipient"] {
            daemon
                .handle(Request::Register {
                    spec: AgentSpec {
                        name: name.into(),
                        ..AgentSpec::default()
                    },
                    pid: None,
                    session: None,
                })
                .await;
        }
        let mut events = daemon.subscribe_events();
        let (mut client, server) = agentdocker_host::ipc::pair().await.unwrap();
        let running = tokio::spawn(handle(daemon.clone(), server));
        client
            .write_all(b"{\"op\":\"ask\",\"from\":\"asker\",\"to\":\"recipient\",\"question\":\"Ready?\",\"timeout_secs\":60}\n")
            .await
            .unwrap();
        let question = loop {
            if let EventKind::QuestionOpened { question, .. } = events.recv().await.unwrap().kind {
                break question;
            }
        };
        assert!(daemon.question_waiting(&question));
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            !daemon.question_waiting(&question),
            "the wait ended with the connection"
        );
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: question.clone(),
                text: "Yes".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer failed");
        };
        let Response::Messages { messages } = daemon
            .handle(Request::Inbox {
                agent: "asker".into(),
                drain: false,
            })
            .await
        else {
            panic!("inbox failed");
        };
        assert!(
            messages.iter().any(|m| m.id == answer),
            "the queue's, at once"
        );
        assert!(daemon.recent_events(20).iter().any(|e| matches!(&e.kind,
            EventKind::AnswerRouted { answer: a, route: agentdocker_core::AnswerRoute::Queue, .. } if *a == answer)));
    }

    #[tokio::test]
    async fn a_restricted_endpoint_that_cannot_bind_turns_container_access_off() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "worker".into(),
                    workdir: Some(root),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await;
        // Too long for the kernel: refused up front, with the limit named.
        let long = PathBuf::from(format!("/tmp/{}.sock", "x".repeat(paths::SOCKET_PATH_MAX)));
        let err = serve_restricted(daemon.clone(), long.clone(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("bytes"), "{err}");
        assert!(!long.exists());

        // Through the daemon's wrapper the host side keeps going: the
        // failure is announced, pinged as "off", and grants are refused.
        let mut events = daemon.subscribe_events();
        let endpoint = tokio::spawn(restricted_endpoint(daemon.clone(), long, None));
        let announced = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = events.recv().await
                    && matches!(event.kind, EventKind::RestrictedEndpointUnavailable { .. })
                {
                    return;
                }
            }
        })
        .await;
        assert!(
            announced.is_ok(),
            "restricted_endpoint_unavailable announced"
        );
        assert!(matches!(
            daemon.handle(Request::Ping).await,
            Response::Pong {
                restricted: None,
                ..
            }
        ));
        assert!(matches!(
            daemon
                .handle(Request::GrantAccess {
                    agent: "worker".into(),
                    container_root: "/workspace".into(),
                    ttl_secs: 60,
                })
                .await,
            Response::Error {
                code: ErrorCode::Unavailable,
                ..
            }
        ));
        endpoint.abort();

        // A socket that fits is served, announced, and reported.
        let good = tmp.path().join("container.sock");
        let mut events = daemon.subscribe_events();
        let endpoint = tokio::spawn(restricted_endpoint(daemon.clone(), good.clone(), None));
        let announced = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = events.recv().await
                    && matches!(&event.kind, EventKind::RestrictedEndpointListening { socket } if *socket == good)
                {
                    return;
                }
            }
        })
        .await;
        assert!(announced.is_ok(), "restricted_endpoint_listening announced");
        let up = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(daemon.handle(Request::Ping).await, Response::Pong { restricted: Some(ref s), .. } if *s == good) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(up.is_ok(), "restricted endpoint reported once serving");
        endpoint.abort();
    }
}
