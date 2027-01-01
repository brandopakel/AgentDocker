//! Minimal client for the agentd socket protocol.
//!
//! A client that cannot connect starts the daemon itself, the way
//! `ssh-agent` and `buildkitd` are started by their clients, unless
//! `AGENTDOCKER_NO_AUTOSTART` is set. See [`Client::with_start_timeout`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use agentdocker_core::{Request, Response, paths};
use agentdocker_host::dirs;
use agentdocker_host::ipc::Stream;
#[cfg(windows)]
use agentdocker_host::lock;
use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

mod event_stream;

/// How long the CLI waits for a daemon it started. Hooks use less: they
/// fail open and must not stall the editor. Windows gets longer: a cold
/// runner missed three seconds on a first start of a fresh `agentd.exe`
/// with the daemon's log not yet written — what held it up was not
/// observed (the system's scan of a new executable is one candidate), only
/// that three seconds was not enough there.
const START_TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 10 } else { 3 });

/// How long a request keeps retrying while the daemon answers
/// `transferring`: it has offered coordination to a successor, nothing was
/// applied, and the same socket answers again once the transfer settles.
/// Longer than the successor's own readiness deadline, so a retry outlives
/// the longest possible handover.
const TRANSFER_WINDOW: Duration = Duration::from_secs(35);

/// How long to look for a daemon on the same socket after a stream ended
/// without the daemon saying so. A replaced daemon's successor is already
/// serving; a stopped daemon takes its socket path with it.
const RESUME_WINDOW: Duration = Duration::from_secs(3);

/// Limit consecutive reconnects that produced no application data. A useful
/// stream resets the budget and resumes promptly after a successful handover.
#[derive(Default)]
pub(crate) struct StreamRetries(u32);

impl StreamRetries {
    pub(crate) async fn wait(&mut self, progressed: bool) -> Result<()> {
        if progressed {
            self.0 = 0;
            return Ok(());
        }
        if self.0 >= 5 {
            bail!("stream repeatedly closed without data; reconnect limit reached");
        }
        let delay = Duration::from_millis(250 * (1_u64 << self.0)).min(Duration::from_secs(2));
        self.0 += 1;
        tokio::time::sleep(delay).await;
        Ok(())
    }
}

/// Autostart spawned a daemon (or observed one already starting) and the wait
/// ran out before it answered. Distinct from an unreachable or fatally broken
/// daemon so `PreToolUse` write hooks can deny with a retry message rather than
/// failing open without a lease.
#[derive(Debug)]
pub struct StartTimedOut(pub String);

impl std::fmt::Display for StartTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartTimedOut {}

/// Whether `error` carries [`StartTimedOut`] anywhere in its cause chain.
pub fn is_start_timed_out(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<StartTimedOut>())
}

#[derive(Clone)]
pub struct Client {
    socket: PathBuf,
    /// How long to wait for a daemon this client starts; `None` never
    /// starts one.
    autostart: Option<Duration>,
}

impl Client {
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    pub fn new(socket: Option<PathBuf>) -> Self {
        let socket = socket.unwrap_or_else(|| dirs::socket_path(&dirs::home()));
        let disabled = std::env::var_os("AGENTDOCKER_TOKEN_FILE").is_some()
            || std::env::var_os("AGENTDOCKER_NO_AUTOSTART")
                .is_some_and(|value| !value.is_empty() && value != "0");
        Self {
            socket,
            autostart: if disabled { None } else { Some(START_TIMEOUT) },
        }
    }

    /// Wait this long for a daemon started on demand; `None` disables
    /// starting one. `AGENTDOCKER_NO_AUTOSTART` still wins.
    pub fn with_start_timeout(mut self, timeout: Option<Duration>) -> Self {
        if self.autostart.is_some() {
            self.autostart = timeout;
        }
        self
    }

    async fn connect(&self, request: &Request) -> Result<BufReader<Stream>> {
        if !paths::fits_socket(&self.socket) {
            bail!(
                "socket path {} is {} bytes; this OS allows {} — set AGENTDOCKER_SOCKET to a shorter path or use a shorter AGENTDOCKER_HOME",
                self.socket.display(),
                self.socket.as_os_str().len(),
                paths::SOCKET_PATH_MAX
            );
        }
        dirs::check_socket_parent(&self.socket).with_context(|| {
            format!("socket directory for {} is unusable", self.socket.display())
        })?;
        let stream = match Stream::connect(&self.socket).await {
            Ok(stream) => stream,
            Err(err) if absent(&err) && self.autostart.is_some() => {
                self.start_daemon(self.autostart.unwrap_or(START_TIMEOUT))
                    .await?
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "cannot reach agentd at {} (start it with `agentd`)",
                        self.socket.display()
                    )
                });
            }
        };
        let mut reader = BufReader::new(stream);
        if let Some(path) = std::env::var_os("AGENTDOCKER_TOKEN_FILE") {
            let token = std::fs::read_to_string(path)
                .context("cannot read restricted endpoint token file")?;
            let auth = serde_json::to_string(&Request::Authenticate {
                token: token.trim().to_owned(),
            })? + "\n";
            reader.get_mut().write_all(auth.as_bytes()).await?;
            let mut response = String::new();
            if reader.read_line(&mut response).await? == 0 {
                bail!("agentd closed the connection without answering");
            }
            if !matches!(into_result(decode(&response)?)?, Response::Ok) {
                bail!("restricted endpoint authentication failed");
            }
        }
        let mut line = agentdocker_core::protocol::request_json(request)?;
        line.push('\n');
        reader.get_mut().write_all(line.as_bytes()).await?;
        Ok(reader)
    }

    /// Start `agentd` for this socket when nobody listens, then wait for it
    /// to answer, every look inside one deadline
    /// ([`agentdocker_host::presence`]). Nothing here takes the daemon's
    /// lock: a client that finds nobody listening and no live recorded
    /// owner spawns a daemon, whose own lock attempt decides which one
    /// serves, so a client never turns a starting daemon away. A daemon
    /// that may be starting or stopping is looked at again; our child
    /// exiting as a duplicate (another took the lock first) is a reason to
    /// keep looking, and to spawn again only if nobody is serving; one that
    /// answers, even with a refusal, is connected to, so the caller hears
    /// its word on its own request.
    #[cfg(unix)]
    async fn start_daemon(&self, timeout: Duration) -> Result<Stream> {
        let home = dirs::home();
        self.start_with(&home, timeout, || spawn_agentd(&self.socket, &home))
            .await
    }

    /// Serialize explicit service replacement with on-demand startup. A
    /// process lock disappears on crash, including a killed restart client.
    #[cfg(unix)]
    pub(crate) fn hold_restart(&self, home: &Path) -> Result<agentdocker_host::lock::Lock> {
        let path = paths::daemon_restart_lock(&self.socket);
        prepare_home(home, &path)?;
        let _ = dirs::private_file(&path, true, false)?;
        agentdocker_host::lock::try_exclusive_present(&path)?
            .context("another daemon start or restart is already in progress")
    }

    #[cfg(unix)]
    pub(crate) async fn start_held(
        &self,
        home: &Path,
        hold: &agentdocker_host::lock::Lock,
        timeout: Duration,
    ) -> Result<()> {
        let lock = paths::daemon_restart_lock(&self.socket);
        anyhow::ensure!(hold.is_at(&lock)?, "lost the daemon restart lock");
        self.start_inner(home, timeout, true, || spawn_agentd(&self.socket, home))
            .await?;
        Ok(())
    }

    /// [`Client::start_daemon`], with its way of spawning a daemon given:
    /// what the tests stand in for.
    #[cfg(unix)]
    async fn start_with(
        &self,
        home: &Path,
        timeout: Duration,
        spawn: impl FnMut() -> Result<std::process::Child>,
    ) -> Result<Stream> {
        self.start_inner(home, timeout, false, spawn).await
    }

    #[cfg(unix)]
    async fn start_inner(
        &self,
        home: &Path,
        timeout: Duration,
        restart_held: bool,
        mut spawn: impl FnMut() -> Result<std::process::Child>,
    ) -> Result<Stream> {
        use agentdocker_host::presence::{self, Next};
        let mut starting = None;
        let lock_path = paths::daemon_lock(home, &self.socket);
        let log_path = paths::daemon_log(home);
        let deadline = Instant::now() + timeout;
        let mut child = presence::StartingChild::new(&log_path);
        let mut spawned_at: Option<Instant> = None;
        loop {
            dirs::check_socket_parent(&self.socket)?;
            if let Some(status) = child
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
            {
                let pid = child.child.take().expect("observed child").id();
                child.record_exit(pid, status);
                if !status.success() {
                    bail!(
                        "agentd exited ({status}) before listening on {}:\n{}",
                        self.socket.display(),
                        log_tail(&log_path, 6)
                    );
                }
            }
            let look = (Instant::now() + presence::ANSWER_WITHIN).min(deadline);
            let observation = presence::observe(&self.socket, &lock_path, look).await;
            let time_left = deadline
                .checked_duration_since(Instant::now())
                .filter(|rest| !rest.is_zero());
            match presence::next(&observation) {
                // The connection the caller gets, inside the same deadline:
                // a listener that stopped taking connections since the look
                // is waited on only until then.
                Next::Connect => match time_left {
                    None => {}
                    Some(rest) => {
                        match tokio::time::timeout(rest, Stream::connect(&self.socket)).await {
                            Ok(Ok(stream)) => {
                                child.child.take();
                                return Ok(stream);
                            }
                            // Gone or busy again between the look and the
                            // connection, or out of time: look again, or end.
                            Err(_) => {}
                            Ok(Err(err)) if absent(&err) || presence::busy(&err) => {}
                            Ok(Err(err)) => {
                                return Err(err).with_context(|| {
                                    format!("cannot reach agentd at {}", self.socket.display())
                                });
                            }
                        }
                    }
                },
                Next::Fail => bail!(
                    "cannot reach agentd at {}: {}",
                    self.socket.display(),
                    observation.words()
                ),
                // Nothing is started once the wait has run out.
                Next::Spawn
                    if time_left.is_some()
                        && child.child.is_none()
                        && spawned_at.is_none_or(|at| at.elapsed() >= presence::RESPAWN_AFTER) =>
                {
                    prepare_home(home, &lock_path)?;
                    if !restart_held && starting.is_none() {
                        starting = Some(agentdocker_host::lock::try_shared(&paths::daemon_restart_lock(&self.socket))?
                            .context("the daemon is restarting. Nothing was sent. Try again when it returns")?);
                        // The manager may have completed its restart between
                        // the last observation and our shared lock.
                        continue;
                    }
                    child.child = Some(spawn()?);
                    spawned_at = Some(Instant::now());
                }
                Next::Spawn | Next::Wait => {}
            }
            let Some(rest) = deadline
                .checked_duration_since(Instant::now())
                .filter(|rest| !rest.is_zero())
            else {
                child.reason = "startup timed out waiting for the socket to answer";
                return Err(StartTimedOut(format!(
                    "agentd did not come up at {} within {timeout:?}: {} (see {}):\n{}",
                    self.socket.display(),
                    observation.words(),
                    log_path.display(),
                    log_tail(&log_path, 6)
                ))
                .into());
            };
            tokio::time::sleep(rest.min(Duration::from_millis(50))).await;
        }
    }

    /// Start `agentd` for this socket if nobody has, then wait for it to
    /// listen. The lock beside the socket says whether a daemon exists:
    /// getting it means none does (it is released again at once, because
    /// the daemon must take it itself); not getting it means one is up or
    /// starting, so only the wait is needed. Two clients racing here may
    /// both spawn a daemon; the loser exits when it finds the lock taken.
    #[cfg(windows)]
    async fn start_daemon(&self, timeout: Duration) -> Result<Stream> {
        let home = dirs::home();
        let lock_path = paths::daemon_lock(&home, &self.socket);
        if let Some(parent) = lock_path.parent() {
            if parent == home {
                // The home is state, so it is made the way the daemon makes
                // it: private, and on Windows owned by the user — a plain
                // creation from an elevated shell belongs to the
                // Administrators group, which the daemon then refuses.
                dirs::secure_state_dir(&home)
                    .with_context(|| format!("home {} is unusable", home.display()))?;
            } else if parent == paths::socket_dir(&home) {
                dirs::ensure_private_dir(parent).with_context(|| {
                    format!("socket directory {} is unusable", parent.display())
                })?;
            } else {
                std::fs::create_dir_all(parent)?;
            }
        }
        let vacant = lock::try_exclusive(&lock_path)
            .with_context(|| format!("cannot take {}", lock_path.display()))?
            .is_some();
        let log_path = paths::daemon_log(&home);
        // Our own child, when we started one: its exit is known at once,
        // so a daemon that dies on startup fails this call in milliseconds
        // with its last words, not after the whole timeout.
        let child = if vacant {
            Some(spawn_agentd(&self.socket, &home)?)
        } else {
            None
        };
        wait_for_start(&self.socket, &log_path, timeout, child).await
    }

    /// Send one request and hand back the raw connection, for a caller
    /// that then speaks a duplex protocol on it. Nothing has been read
    /// yet, so no buffered bytes are lost.
    #[cfg_attr(windows, allow(dead_code))] // the attach relay's stream, Unix only today
    pub async fn open(&self, request: &Request) -> Result<Stream> {
        Ok(self.connect(request).await?.into_inner())
    }

    /// Send one request and read exactly one response. Error responses
    /// become `Err`.
    pub async fn call(&self, request: &Request) -> Result<Response> {
        into_result(self.call_raw(request).await?)
    }

    /// Like [`Client::call`], but hands back [`Response::Error`] as a value
    /// so the caller can act on its code. Only transport failures are `Err`.
    ///
    /// `transferring` is retried here, unchanged, for [`TRANSFER_WINDOW`]:
    /// the daemon has offered coordination to a successor and applied
    /// nothing, and whichever daemon answers next on the same socket takes
    /// the request as new. A caller only sees the code once the window is
    /// spent.
    pub async fn call_raw(&self, request: &Request) -> Result<Response> {
        // The first attempt is as long as the request itself takes: an
        // `ask` waits for its answer, a `validate` for its command. Only
        // the retries after a `transferring` answer are bounded, each by
        // what is left of the window.
        let mut response = self.call_once(request).await?;
        let deadline = Instant::now() + TRANSFER_WINDOW;
        let mut told = false;
        while retryable_refusal(&response) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if !told {
                if matches!(
                    &response,
                    Response::Error {
                        code: agentdocker_core::ErrorCode::StartupFailed,
                        ..
                    }
                ) {
                    eprintln!(
                        "agentdocker: daemon startup stopped. Nothing was applied. Retrying."
                    );
                } else {
                    eprintln!("agentdocker: the daemon is handing over to a successor; retrying");
                }
                told = true;
            }
            tokio::time::sleep(Duration::from_millis(250).min(remaining)).await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            response = match tokio::time::timeout(remaining, self.call_once(request)).await {
                Ok(answered) => answered?,
                // The window is spent mid-attempt: the last answer stands.
                Err(_) => break,
            };
        }
        Ok(response)
    }

    async fn call_once(&self, request: &Request) -> Result<Response> {
        let mut reader = self.connect(request).await?;
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agentd closed the connection without answering",
            )
            .into());
        }
        decode(&line)
    }

    /// After a stream ended without the daemon saying so: is a daemon
    /// still answering on this socket? A replaced daemon's successor is,
    /// at once; a stopped daemon is not, and nothing is started here.
    pub async fn still_served(&self) -> bool {
        let quiet = self.clone().with_start_timeout(None);
        let deadline = Instant::now() + RESUME_WINDOW;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            if matches!(
                tokio::time::timeout(remaining, quiet.call_once(&Request::Ping)).await,
                Ok(Ok(Response::Pong { .. }))
            ) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200).min(remaining)).await;
        }
    }

    /// Send one request and feed every response to `on_response` until the
    /// daemon ends the stream or `on_response` returns `false`.
    pub async fn stream(
        &self,
        request: &Request,
        mut on_response: impl FnMut(Response) -> Result<bool>,
    ) -> Result<()> {
        self.stream_after(request, async { Ok(()) }, |(), response| {
            on_response(response)
        })
        .await
    }

    /// Like [`Client::stream`], but a stream that ends without the daemon
    /// saying so, and with a daemon still answering on the socket, is
    /// subscribed again: that is a daemon replaced underneath a live
    /// stream, not the end of what was being watched. `resumed` is told
    /// each time, so the caller can say so, and may hand back the request
    /// to subscribe again with (a topic watcher's, after the last message
    /// it showed); otherwise live messages between the two subscriptions
    /// are not replayed, as the notice should say.
    pub async fn stream_resuming(
        &self,
        request: &Request,
        mut resumed: impl FnMut() -> Option<Request>,
        mut on_response: impl FnMut(Response) -> Result<bool>,
    ) -> Result<()> {
        // Whatever was replayed on the first subscription is not replayed
        // again on the successor: the stream carries on live from there.
        let mut again = match request {
            Request::Events { .. } => Request::Events {
                replay: 0,
                ready: false,
            },
            other => other.clone(),
        };
        let mut current = request;
        let mut retries = StreamRetries::default();
        loop {
            let mut progressed = false;
            let ended = self
                .stream_inner(current, async { Ok(()) }, |(), response| {
                    progressed = true;
                    on_response(response)
                })
                .await?;
            if ended != Ended::Silently {
                return Ok(());
            }
            let retry = retries.wait(progressed).await;
            // The daemon can shut down during backoff. Probe afterwards so
            // that a normal stop is not mistaken for a failed reconnection.
            if !self.still_served().await {
                return Ok(());
            }
            retry?;
            if let Some(next) = resumed() {
                again = next;
            }
            current = &again;
        }
    }

    /// Like [`Client::stream`], but events wait for the daemon's subscription
    /// acknowledgement before polling `then`. Its snapshot can therefore be
    /// deduplicated against the live tail without a subscription race.
    /// Falling behind returns an error, so incomplete output is never silent.
    pub async fn stream_after<T>(
        &self,
        request: &Request,
        then: impl Future<Output = Result<T>>,
        on_response: impl FnMut(&T, Response) -> Result<bool>,
    ) -> Result<()> {
        self.stream_inner(request, then, on_response)
            .await
            .map(|_| ())
    }

    async fn stream_inner<T>(
        &self,
        request: &Request,
        then: impl Future<Output = Result<T>>,
        mut on_response: impl FnMut(&T, Response) -> Result<bool>,
    ) -> Result<Ended> {
        let subscription = match request {
            Request::Events { replay, .. } => Request::Events {
                replay: *replay,
                ready: true,
            },
            other => other.clone(),
        };
        let mut reader = self.connect(&subscription).await?;
        if matches!(subscription, Request::Events { .. }) {
            let mut line = String::new();
            if reader.read_line(&mut line).await? == 0 {
                bail!("agentd closed the connection before subscription readiness");
            }
            if !matches!(into_result(decode(&line)?)?, Response::EventsReady) {
                bail!("agentd did not acknowledge event subscription readiness; update the daemon");
            }
        }
        let snapshot = then.await?;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                return Ok(Ended::Silently);
            }
            match into_result(decode(&line)?)? {
                Response::End => return Ok(Ended::ByDaemon),
                // A replay's bound is the caller's to explain; only a
                // live lag is handled here.
                Response::Lagged {
                    skipped,
                    replay: false,
                } => {
                    if matches!(request, Request::Events { .. }) {
                        bail!(
                            "event stream lost {skipped} events; rerun journal with --since to recover retained entries"
                        );
                    } else {
                        eprintln!(
                            "agentdocker: skipped {skipped} live messages; reconnect to resume delivery (messages addressed to an agent stay in its inbox, and topics replay what they kept)"
                        );
                    }
                }
                response => {
                    if !on_response(&snapshot, response)? {
                        return Ok(Ended::ByCaller);
                    }
                }
            }
        }
    }
}

fn retryable_refusal(response: &Response) -> bool {
    matches!(
        response,
        Response::Error {
            code: agentdocker_core::ErrorCode::Transferring
                | agentdocker_core::ErrorCode::StartupFailed,
            ..
        }
    )
}

/// How a stream came to an end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// The daemon said `end`: what was watched is over.
    ByDaemon,
    /// The connection closed with nothing said: the daemon went away.
    Silently,
    /// The caller asked to stop.
    ByCaller,
}

/// Retain startup ownership until the daemon accepts a connection. A failed or
/// cancelled startup reaps only the child this client created.
#[cfg(not(unix))]
struct StartingChild(Option<std::process::Child>);
#[cfg(not(unix))]
impl Drop for StartingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
async fn wait_for_start(
    socket: &Path,
    log_path: &Path,
    timeout: Duration,
    child: Option<std::process::Child>,
) -> Result<Stream> {
    let mut child = StartingChild(child);
    let deadline = Instant::now() + timeout;
    loop {
        dirs::check_socket_parent(socket)?;
        match Stream::connect(socket).await {
            Ok(stream) => {
                child.0.take();
                return Ok(stream);
            }
            Err(err) if absent(&err) && Instant::now() < deadline => {
                if let Some(status) = child.0.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
                    bail!(
                        "agentd exited ({status}) before listening on {}:\n{}",
                        socket.display(),
                        log_tail(log_path, 6)
                    );
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) if absent(&err) => {
                return Err(StartTimedOut(format!(
                    "agentd did not come up at {} within {timeout:?} (see {}):\n{}",
                    socket.display(),
                    log_path.display(),
                    log_tail(log_path, 6)
                ))
                .into());
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "agentd did not come up at {} within {timeout:?} (see {}):\n{}",
                        socket.display(),
                        log_path.display(),
                        log_tail(log_path, 6)
                    )
                });
            }
        }
    }
}

/// No socket file, or nobody listening on it.
fn absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// Launch the daemon detached: its own process group, stdio on the daemon
/// log, the same home as this client. This executable's own daemon is
/// preferred, so a build in `target/` starts the matching one — through its
/// `agentd` link, or as `agentdocker daemon run` — else `agentd` on `PATH`.
fn spawn_agentd(socket: &Path, home: &Path) -> Result<std::process::Child> {
    let daemon = agentdocker_host::installation::daemon_to_start(
        agentdocker_host::procinfo::executable_path()
            .ok()
            .as_deref(),
    );
    let exe = &daemon.program;
    agentdocker_host::dirs::secure_state_dir(home)?;
    let log_path = paths::daemon_log(home);
    let log = agentdocker_host::dirs::private_file(&log_path, true, true)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    let mut command = daemon.command();
    agentdocker_host::command::detach(&mut command);
    // The daemon outlives whichever session's command started it.
    agentdocker_host::command::without_session(&mut command);
    command
        .arg("--socket")
        .arg(socket)
        .arg("--home")
        .arg(home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("cannot start {}", exe.display()))
}

/// Make the home and the lock's directory as the daemon makes them, on the
/// one path allowed to create state: a client that has decided to spawn.
#[cfg(unix)]
fn prepare_home(home: &Path, lock_path: &Path) -> Result<()> {
    if let Some(parent) = lock_path.parent() {
        if parent == home {
            dirs::secure_state_dir(home)
                .with_context(|| format!("home {} is unusable", home.display()))?;
        } else if parent == paths::socket_dir(home) {
            dirs::ensure_private_dir(parent)
                .with_context(|| format!("socket directory {} is unusable", parent.display()))?;
        } else {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// How much of the daemon log's end is read for an error message.
const LOG_TAIL_BYTES: u64 = 16 * 1024;

/// The last `lines` of the daemon log, for an error message; empty when
/// there is no log. Only the log's last [`LOG_TAIL_BYTES`] are read, so a
/// log that grew for months costs nothing here.
fn log_tail(path: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(LOG_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 {
        // The window opened mid-line; that fragment is not a line.
        match text.find('\n') {
            Some(cut) => {
                text.drain(..=cut);
            }
            None => return String::new(),
        }
    }
    let all: Vec<&str> = text.lines().collect();
    let first = all.len().saturating_sub(lines);
    all[first..]
        .iter()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How adapters (MCP server, hooks) reach agentd. Abstracted so their logic
/// can be tested without a daemon. Daemon-level errors come back as
/// [`Response::Error`]; only transport failures are `Err`.
pub trait Backend {
    fn call(&self, request: Request) -> impl Future<Output = Result<Response>>;
    /// Only transports that observe actual output opt into reporting it.
    /// Custom/mock backends do not fabricate a successful output observation.
    fn record_emission(
        &self,
        _agent: &str,
        _emission: agentdocker_core::usage::emission::Emission,
    ) -> impl Future<Output = ()> {
        async {}
    }
    /// Messages a hook read from the queue but did not put in front of
    /// the model: a transport that acknowledges what it read leaves these
    /// queued. Others have nothing to leave.
    fn withhold(&self, _messages: &[agentdocker_core::MessageId]) {}
    /// Why a hook could not tell who may deliver its session's messages,
    /// when it could not: said in the session's context, since its
    /// messages then stay queued. Others always can.
    fn delivery_undecided(&self) -> Option<String> {
        None
    }
    /// Look up another agent (for example, an ended message sender) without
    /// treating the returned record as the caller's own session.
    fn inspect_other(&self, agent: String) -> impl Future<Output = Result<Response>> {
        self.call(Request::Inspect { agent })
    }
}

impl Backend for Client {
    async fn record_emission(
        &self,
        agent: &str,
        emission: agentdocker_core::usage::emission::Emission,
    ) {
        let quiet = self.clone().with_start_timeout(None);
        // No autostart, retry or output replay. A lost report leaves coverage
        // partial; accounting must not make a completed delivery fail.
        let _ = tokio::time::timeout(
            Duration::from_millis(50),
            quiet.call_once(&Request::RecordEmission {
                agent: agent.to_owned(),
                emission,
            }),
        )
        .await;
    }

    async fn call(&self, request: Request) -> Result<Response> {
        let response = self.call_raw(&request).await?;
        // An app update may leave a pre-schema18 daemon serving active agents.
        // Preserve its existing read-only queue path only for explicit protocol
        // non-support. Availability/storage/identity errors must never bypass a gate.
        if let Request::DeliveryQueue { agent } = request
            && matches!(&response, Response::Error { code: agentdocker_core::ErrorCode::Invalid, message, .. }
                if message.starts_with("malformed request: unknown variant `delivery_queue`"))
        {
            return self
                .call_raw(&Request::Inbox {
                    agent,
                    drain: false,
                })
                .await;
        }
        Ok(response)
    }
}

#[cfg(test)]
mod emission_tests {
    use super::*;
    use agentdocker_core::usage::emission::{Channel, Emission};

    #[tokio::test]
    async fn emission_reporting_is_bounded_and_does_not_retry_uncertain_writes() {
        let dir = tempfile::Builder::new()
            .prefix("ad-emit-")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let path = dir.path().join("s");
        let listener = agentdocker_host::ipc::Listener::bind(&path).unwrap();
        let client = Client::new(Some(path));
        let emission = Emission {
            id: "a".repeat(32),
            channel: Channel::Mcp,
            bytes: 42,
        };
        let reporting = async {
            client.record_emission("fixture", emission).await;
        };
        let observing = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["op"], "record_emission");
            assert_eq!(request["agent"], "fixture");
            assert_eq!(request["emission"]["bytes"], 42);
            // Hold the response indefinitely; the report's own budget closes
            // this connection, rather than retrying or delaying output forever.
            let mut eof = String::new();
            assert_eq!(reader.read_line(&mut eof).await.unwrap(), 0);
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(reporting, observing);
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }
}

/// The daemon's answer as a result: an error answer keeps its code, words
/// and details as a [`RemoteError`], so the status a command ends with is
/// the answer's class wherever the answer was read.
pub fn into_result(response: Response) -> Result<Response> {
    match response {
        Response::Error {
            code,
            message,
            details,
        } => Err(RemoteError {
            code,
            message,
            details,
        }
        .into()),
        other => Ok(other),
    }
}

/// The daemon refused or could not do what was asked: its code, its
/// words and any details, kept whole so the command line can exit by the
/// code's class and a script can tell one refusal from another.
#[derive(Clone, Debug)]
pub struct RemoteError {
    pub code: agentdocker_core::ErrorCode,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({:?})", self.message, self.code)?;
        if let Some(details) = &self.details
            && let Ok(text) = serde_json::to_string_pretty(details)
        {
            write!(f, "\n{text}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RemoteError {}

/// The daemon refused with a code this client is older than: the code as
/// it was sent, and its words. Kept apart from a failure to reach or read
/// the daemon, so a newer daemon's refusal is never reported as either.
#[derive(Clone, Debug)]
pub struct UnknownCode {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for UnknownCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}, a code this client is too old to know)",
            self.message, self.code
        )
    }
}

impl std::error::Error for UnknownCode {}

/// One line the daemon answered: its response, or [`UnknownCode`] for an
/// error whose code this client does not know.
pub fn decode(line: &str) -> Result<Response> {
    let error = match serde_json::from_str::<Response>(line) {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    let unknown = serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .filter(|value| value["type"] == "error")
        .and_then(|value| {
            let code = value["code"].as_str()?;
            serde_json::from_value::<agentdocker_core::ErrorCode>(value["code"].clone())
                .is_err()
                .then(|| UnknownCode {
                    code: code.to_owned(),
                    message: value["message"].as_str().unwrap_or_default().to_owned(),
                })
        });
    Err(unknown.map_or_else(|| error.into(), Into::into))
}

/// The exit status a command ends with, by the class of what went wrong,
/// so an agent driving the command line can branch without parsing
/// text: 0 done; 1 something unexpected (an internal error, or a failure
/// that is not the daemon's answer); 2 a usage error (the argument
/// parser's own); 3 nothing by that name, or too many; 4 held or taken
/// by somebody else, including a deadlock; 5 refused — not the caller's
/// to do, or the project is paused; 6 not now — the daemon, its storage,
/// an engine or a build is unavailable, busy, handing over, timed out or
/// cancelled.
pub const EXIT_UNEXPECTED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_HELD: i32 = 4;
pub const EXIT_REFUSED: i32 = 5;
pub const EXIT_UNAVAILABLE: i32 = 6;

pub fn exit_code(code: &agentdocker_core::ErrorCode) -> i32 {
    use agentdocker_core::ErrorCode::*;
    match code {
        Invalid | LaunchFailed => EXIT_USAGE,
        NotFound | Ambiguous => EXIT_NOT_FOUND,
        Conflict | NameTaken | Deadlock => EXIT_HELD,
        Forbidden | Paused | IdentityMismatch => EXIT_REFUSED,
        StorageUnavailable | Unavailable | EngineUnavailable | BuildFailed | Backpressure
        | Timeout | Cancelled | Transferring | StartupFailed | EventHistoryLost => EXIT_UNAVAILABLE,
        Internal | Unconfirmed => EXIT_UNEXPECTED,
    }
}

/// The exit status for whatever a command ended with: the daemon's
/// answer by its class, anything else as unexpected.
pub fn exit_code_for(error: &anyhow::Error) -> i32 {
    error
        .downcast_ref::<RemoteError>()
        .map_or(EXIT_UNEXPECTED, |remote| exit_code(&remote.code))
}

#[cfg(test)]
mod exit_tests {
    use super::*;
    use agentdocker_core::ErrorCode;

    /// A refusal by a code this client does not know is told as that
    /// refusal, its code and words kept, not as a line that could not be
    /// read; anything else that does not read stays a decoding failure.
    #[test]
    fn an_error_code_newer_than_the_client_is_reported_as_itself() {
        let error = decode(
            r#"{"type":"error","code":"newer_refusal","message":"not from inside that session"}"#,
        )
        .unwrap_err();
        let unknown = error
            .downcast_ref::<UnknownCode>()
            .expect("an unknown code");
        assert_eq!(unknown.code, "newer_refusal");
        assert_eq!(unknown.message, "not from inside that session");
        assert!(error.to_string().contains("newer_refusal"), "{error}");

        let known = decode(r#"{"type":"error","code":"forbidden","message":"no"}"#).unwrap();
        assert!(matches!(
            known,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        for unreadable in [
            r#"{"type":"nonsense"}"#,
            "not json",
            r#"{"type":"error","code":7}"#,
        ] {
            let error = decode(unreadable).unwrap_err();
            assert!(
                error.downcast_ref::<UnknownCode>().is_none(),
                "{unreadable}"
            );
        }
    }

    /// Every answer the daemon can give lands in one class, and only the
    /// daemon's answers are classed — anything else is unexpected.
    #[test]
    fn every_error_code_has_a_class_and_only_remote_errors_are_classed() {
        let classes = [
            (ErrorCode::Invalid, EXIT_USAGE),
            (ErrorCode::NotFound, EXIT_NOT_FOUND),
            (ErrorCode::Ambiguous, EXIT_NOT_FOUND),
            (ErrorCode::Conflict, EXIT_HELD),
            (ErrorCode::NameTaken, EXIT_HELD),
            (ErrorCode::Deadlock, EXIT_HELD),
            (ErrorCode::Forbidden, EXIT_REFUSED),
            (ErrorCode::Paused, EXIT_REFUSED),
            (ErrorCode::IdentityMismatch, EXIT_REFUSED),
            (ErrorCode::StorageUnavailable, EXIT_UNAVAILABLE),
            (ErrorCode::Unavailable, EXIT_UNAVAILABLE),
            (ErrorCode::EngineUnavailable, EXIT_UNAVAILABLE),
            (ErrorCode::BuildFailed, EXIT_UNAVAILABLE),
            (ErrorCode::Backpressure, EXIT_UNAVAILABLE),
            (ErrorCode::Timeout, EXIT_UNAVAILABLE),
            (ErrorCode::Cancelled, EXIT_UNAVAILABLE),
            (ErrorCode::Transferring, EXIT_UNAVAILABLE),
            (ErrorCode::StartupFailed, EXIT_UNAVAILABLE),
            (ErrorCode::EventHistoryLost, EXIT_UNAVAILABLE),
            (ErrorCode::Internal, EXIT_UNEXPECTED),
            (ErrorCode::Unconfirmed, EXIT_UNEXPECTED),
            (ErrorCode::LaunchFailed, EXIT_USAGE),
        ];
        for (code, status) in classes {
            assert_eq!(exit_code(&code), status, "{code:?}");
            let error: anyhow::Error = RemoteError {
                code,
                message: "why".into(),
                details: Some(serde_json::json!({"held_by": "x"})),
            }
            .into();
            assert_eq!(exit_code_for(&error), status);
            let text = format!("{error:#}");
            assert!(
                text.starts_with("why (") && text.contains("held_by"),
                "{text}"
            );
        }
        assert_eq!(
            exit_code_for(&anyhow::anyhow!("cannot reach agentd")),
            EXIT_UNEXPECTED
        );
        // A caller's context around the daemon's answer does not hide it.
        let wrapped: anyhow::Error = anyhow::Error::from(RemoteError {
            code: ErrorCode::Paused,
            message: "the project is paused".into(),
            details: None,
        })
        .context("pull as an agent");
        assert_eq!(exit_code_for(&wrapped), EXIT_REFUSED);
        assert!(format!("{wrapped:#}").contains("the project is paused (Paused)"));
    }
}

#[cfg(test)]
pub mod mock {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use agentdocker_core::{Request, Response};
    use anyhow::Result;

    use super::Backend;

    /// Records requests and replays canned responses in order, answering
    /// `Response::Ok` once they run out.
    #[derive(Default)]
    pub struct Mock {
        pub requests: Mutex<Vec<Request>>,
        pub responses: Mutex<VecDeque<Response>>,
    }

    impl Mock {
        pub fn with(responses: Vec<Response>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        pub fn requests(&self) -> Vec<Request> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Backend for Mock {
        fn call(&self, request: Request) -> impl Future<Output = Result<Response>> {
            self.requests.lock().unwrap().push(request);
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Response::Ok);
            async move { Ok(response) }
        }
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn old_daemon_queue_reads_fall_back_only_for_explicit_protocol_non_support() {
        for (message, fallback) in [
            (
                "malformed request: unknown variant `delivery_queue`, expected `inbox`",
                true,
            ),
            ("provider availability unavailable", false),
            ("provider report is stale", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let socket = tmp.path().join("sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let client = Client::new(Some(socket)).with_start_timeout(None);
            let peer = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(matches!(
                    serde_json::from_str::<Request>(&line).unwrap(),
                    Request::DeliveryQueue { .. }
                ));
                let error = Response::error(agentdocker_core::ErrorCode::Invalid, message);
                reader
                    .get_mut()
                    .write_all(format!("{}\n", serde_json::to_string(&error).unwrap()).as_bytes())
                    .await
                    .unwrap();
                if fallback {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut reader = tokio::io::BufReader::new(stream);
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    assert!(
                        matches!(serde_json::from_str::<Request>(&line).unwrap(), Request::Inbox { agent, drain: false } if agent == "retained")
                    );
                    reader
                        .get_mut()
                        .write_all(b"{\"type\":\"messages\",\"messages\":[]}\n")
                        .await
                        .unwrap();
                }
            };
            let (response, ()) = tokio::join!(
                Backend::call(
                    &client,
                    Request::DeliveryQueue {
                        agent: "retained".into()
                    }
                ),
                peer
            );
            assert_eq!(
                matches!(response.unwrap(), Response::Messages { .. }),
                fallback
            );
        }
    }

    #[tokio::test]
    async fn snapshot_waits_for_subscription_acknowledgement() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let polled = Arc::new(AtomicBool::new(false));
        let snapshot_polled = polled.clone();
        let client = Client::new(Some(socket)).with_start_timeout(None);
        let task = tokio::spawn(async move {
            client
                .stream_after(
                    &Request::Events {
                        replay: 0,
                        ready: false,
                    },
                    async move {
                        snapshot_polled.store(true, Ordering::SeqCst);
                        Ok(17)
                    },
                    |snapshot, response| {
                        assert_eq!(*snapshot, 17);
                        assert!(matches!(response, Response::Ok));
                        Ok(false)
                    },
                )
                .await
        });
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<Request>(&line).unwrap(),
            Request::Events { ready: true, .. }
        ));
        // The request has reached the server, but the snapshot must stay unpolled.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!polled.load(Ordering::SeqCst));
        for response in [Response::EventsReady, Response::Ok] {
            peer.get_mut()
                .write_all((serde_json::to_string(&response).unwrap() + "\n").as_bytes())
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(polled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn lost_event_stream_returns_failure_instead_of_incomplete_success() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client::new(Some(socket)).with_start_timeout(None);
        let task = tokio::spawn(async move {
            client
                .stream(
                    &Request::Events {
                        replay: 0,
                        ready: true,
                    },
                    |_| Ok(true),
                )
                .await
        });
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        for response in [
            Response::EventsReady,
            Response::Lagged {
                skipped: 3,
                replay: false,
            },
        ] {
            peer.get_mut()
                .write_all((serde_json::to_string(&response).unwrap() + "\n").as_bytes())
                .await
                .unwrap();
        }
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("lost 3 events"));
    }

    /// On a message stream, a bounded topic replay's `lagged` reaches the
    /// caller, which can say what it means; a live lag is still handled
    /// here and never handed on, and the stream goes on after both.
    #[tokio::test]
    async fn a_replay_lag_reaches_the_caller_and_a_live_lag_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client::new(Some(socket)).with_start_timeout(None);
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            client
                .stream(
                    &Request::Subscribe {
                        agent: Some("reader".into()),
                        topics: vec!["t".into()],
                        after_seq: None,
                    },
                    |response| {
                        seen.push(response);
                        Ok(true)
                    },
                )
                .await
                .map(|()| seen)
        });
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        let message = agentdocker_core::Envelope::new(
            "user",
            agentdocker_core::Destination::Topic("t".into()),
            "notice",
            serde_json::json!({"text": "kept"}),
            None,
            chrono::Utc::now(),
        );
        for response in [
            Response::Lagged {
                skipped: 7,
                replay: true,
            },
            Response::Message {
                message: message.clone(),
                seq: Some(8),
            },
            Response::Lagged {
                skipped: 2,
                replay: false,
            },
            Response::End,
        ] {
            peer.get_mut()
                .write_all((serde_json::to_string(&response).unwrap() + "\n").as_bytes())
                .await
                .unwrap();
        }
        let seen = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            seen,
            [
                Response::Lagged {
                    skipped: 7,
                    replay: true
                },
                Response::Message {
                    message,
                    seq: Some(8)
                },
            ]
        );
    }

    #[test]
    fn log_tail_reads_only_the_end_and_whole_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("agentd.log");
        let body: String = (0..5000)
            .map(|i| format!("line {i} {}\n", "x".repeat(20)))
            .collect();
        assert!(body.len() as u64 > LOG_TAIL_BYTES);
        std::fs::write(&log, &body).unwrap();
        let tail = log_tail(&log, 3);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("  line 4997 "), "{tail}");
        assert!(lines[2].starts_with("  line 4999 "), "{tail}");
        assert!(
            lines.iter().all(|l| l.ends_with(&"x".repeat(20))),
            "whole lines only"
        );
        assert_eq!(log_tail(&tmp.path().join("missing"), 3), "");
        std::fs::write(&log, "one\ntwo\n").unwrap();
        assert_eq!(log_tail(&log, 5), "  one\n  two");
    }

    #[tokio::test]
    async fn untrusted_existing_fallback_socket_is_rejected_without_connecting() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h".repeat(120));
        let parent = paths::socket_dir(&home);
        dirs::ensure_private_dir(&parent).unwrap();
        let socket = parent.join(paths::HOST_SOCKET);
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = Client::new(Some(socket.clone()))
            .with_start_timeout(None)
            .call(&Request::Ping)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("writable by others"), "{err:#}");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        drop(listener);
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir(parent).unwrap();
    }

    /// A pong, as a daemon answers `ping`, on a thread of its own.
    fn answering(socket: &Path) -> std::os::unix::net::UnixListener {
        use std::io::{BufRead, Write};
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let serving = listener.try_clone().unwrap();
        std::thread::spawn(move || {
            for stream in serving.incoming() {
                let Ok(stream) = stream else { return };
                let mut line = String::new();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let _ = writeln!(
                    &stream,
                    r#"{{"type":"pong","version":"0.0.0","uptime_secs":0}}"#
                );
            }
        });
        listener
    }

    #[tokio::test]
    async fn an_autostart_cannot_race_a_service_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let client = Client::new(Some(tmp.path().join("sock")));
        let hold = client.hold_restart(&home).unwrap();
        let error = client
            .start_with(&home, Duration::from_secs(1), || {
                panic!("an autostart raced the service manager")
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("restarting"), "{error:#}");
        drop(hold);
        assert!(client.hold_restart(&home).is_ok());
    }

    #[tokio::test]
    async fn startup_cancellation_records_the_pid_and_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        dirs::secure_state_dir(&home).unwrap();
        let client = Client::new(Some(tmp.path().join("sock")));
        let (send, recv) = tokio::sync::oneshot::channel();
        let mut send = Some(send);
        let start = client.start_with(&home, Duration::from_secs(10), || {
            let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
            send.take().unwrap().send(child.id()).unwrap();
            Ok(child)
        });
        let pid = tokio::select! {
            pid = recv => pid.unwrap(),
            result = start => panic!("unexpected start result {result:?}"),
        };
        let log = std::fs::read_to_string(paths::daemon_log(&home)).unwrap();
        assert!(
            log.contains(&format!("pid={pid} startup cancelled")),
            "{log}"
        );
    }

    #[tokio::test]
    async fn startup_timeout_reaps_our_child_and_success_releases_it() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let home = tmp.path().join("home");
        dirs::secure_state_dir(&home).unwrap();
        let client = Client::new(Some(socket.clone()));
        let mut pid = 0u32;
        let error = client
            .start_with(&home, Duration::from_millis(30), || {
                let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
                pid = child.id();
                Ok(child)
            })
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("did not come up"),
            "{error:#}"
        );
        assert!(
            is_start_timed_out(&error),
            "startup timeout must carry typed StartTimedOut: {error:#}"
        );
        let log = std::fs::read_to_string(paths::daemon_log(&home)).unwrap();
        assert!(
            log.contains(&format!("pid={pid} startup timed out")),
            "{log}"
        );
        // A daemon that exits fatally before listening is unreachable, not slow.
        let exited = client
            .start_with(&home, Duration::from_secs(1), || {
                std::process::Command::new("/bin/sh")
                    .args(["-c", "exit 1"])
                    .spawn()
                    .map_err(anyhow::Error::from)
            })
            .await
            .unwrap_err();
        assert!(
            !is_start_timed_out(&exited),
            "non-zero daemon exit must not read as StartTimedOut: {exited:#}"
        );
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            -1,
            "timed-out child was reaped"
        );
        let mut listener = None;
        let stream = client
            .start_with(&home, Duration::from_secs(2), || {
                let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
                pid = child.id();
                listener = Some(answering(&socket));
                Ok(child)
            })
            .await
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            0,
            "successful daemon stays alive"
        );
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
        }
        drop(stream);
        drop(listener);
    }

    #[tokio::test]
    async fn a_socket_path_too_long_for_the_os_fails_fast_and_says_why() {
        let long = PathBuf::from(format!("/tmp/{}.sock", "x".repeat(paths::SOCKET_PATH_MAX)));
        let client = Client::new(Some(long));
        let started = Instant::now();
        let err = client.call(&Request::Ping).await.unwrap_err();
        assert!(
            !is_start_timed_out(&err),
            "path error is unreachable: {err:#}"
        );
        let err = err.to_string();
        assert!(err.contains("bytes"), "{err}");
        assert!(err.contains("AGENTDOCKER_SOCKET"), "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "no daemon was waited for"
        );
    }
}
