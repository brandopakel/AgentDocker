//! A blocking client for the daemon's NDJSON protocol, enough for a window
//! that asks questions from a worker thread and follows the event stream
//! from another. Starts the daemon on demand the way the CLI does.

use agentdocker_host::ipc::BlockingStream as Stream;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use agentdocker_core::{Event, Request, Response, paths};
use agentdocker_host::dirs;
#[cfg(windows)]
use agentdocker_host::lock;
use anyhow::{Context, Result, bail};

#[derive(Clone, Debug)]
pub struct Client {
    socket: PathBuf,
    home: PathBuf,
    autostart: bool,
}

/// A daemon reply proves the connection worked even when the request failed.
#[derive(Debug)]
pub struct RemoteError {
    pub code: agentdocker_core::ErrorCode,
    pub message: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&explain(&self.message))
    }
}

/// What an older daemon means when it cannot parse a request this app
/// sends: it has never heard of it. The window says so, and what fixes it.
pub const OLDER_DAEMON: &str = "The background service is older than this app and cannot do this yet. Restart it from the notice at the bottom of the window.";

/// A daemon error in words a person can act on. The daemon's own sentence is
/// kept, except where it is a parser's list of every request it knows.
pub fn explain(message: &str) -> String {
    if message.starts_with("malformed request: unknown variant") {
        OLDER_DAEMON.to_owned()
    } else {
        message.to_owned()
    }
}
impl std::error::Error for RemoteError {}

const START_TIMEOUT: Duration = Duration::from_secs(3);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request keeps being sent again while the daemon answers
/// `transferring`: it has offered coordination to a successor and applied
/// nothing, and the same socket answers again once the transfer settles.
/// Longer than a successor may take to say it serves (the daemon waits
/// 30 s for that), as the CLI's window is, so a slow handover costs the
/// window patience, not a visible failure.
const TRANSFER_WINDOW: Duration = Duration::from_secs(35);
/// The window has two threads that reconnect on their own schedules; one
/// daemon start attempt per this long is enough for both.
const START_COOLDOWN: Duration = Duration::from_secs(15);

/// When the last start attempt was made, whichever thread made it.
static LAST_SPAWN: Mutex<Option<Instant>> = Mutex::new(None);

/// Admit one start of the daemon for the whole window: refused when
/// another was admitted within [`START_COOLDOWN`].
#[cfg(unix)]
fn admit_start(socket: &Path) -> Result<()> {
    if !may_spawn() {
        bail!(
            "agentd is not listening at {} (a start was attempted moments ago)",
            socket.display()
        );
    }
    Ok(())
}

/// Whether this caller may try to start the daemon now.
fn may_spawn() -> bool {
    let mut last = LAST_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if last.is_some_and(|at| now.duration_since(at) < START_COOLDOWN) {
        return false;
    }
    *last = Some(now);
    true
}

impl Client {
    #[cfg(test)]
    pub(crate) fn isolated(socket: PathBuf) -> Self {
        Self {
            home: socket.parent().unwrap().to_owned(),
            socket,
            autostart: false,
        }
    }

    /// A client for the daemon a notification came from, which may not
    /// be this instance's. It starts nothing: the daemon that posted the
    /// notification is the one to answer, or the reply has nowhere to go.
    #[cfg(any(target_os = "macos", test))]
    pub fn at(home: PathBuf, socket: PathBuf) -> Self {
        Self {
            socket,
            home,
            autostart: false,
        }
    }

    pub fn from_env() -> Self {
        let home = dirs::home();
        Self {
            socket: dirs::socket_path(&home),
            home,
            autostart: !std::env::var_os("AGENTDOCKER_NO_AUTOSTART")
                .is_some_and(|value| !value.is_empty() && value != "0"),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Send one request and hand back the raw connection, for a caller
    /// that then speaks a duplex protocol on it — `attach`.
    pub fn open(&self, request: &Request) -> Result<Stream> {
        self.open_with_read_timeout(request, None)
    }

    pub(crate) fn open_with_read_timeout(
        &self,
        request: &Request,
        read_timeout: Option<Duration>,
    ) -> Result<Stream> {
        let mut stream = self.connect()?;
        // Set this before sending: on macOS a fast peer can close while its
        // reply is buffered, after which changing SO_RCVTIMEO returns EINVAL.
        stream.set_read_timeout(read_timeout)?;
        // The read side stays unbounded — an attach is a long silence
        // punctuated by output — but the write side must not be. Every
        // keystroke goes down this socket from a thread of its own, and a
        // daemon that stopped draining would block it there forever.
        stream.set_write_timeout(Some(CALL_TIMEOUT))?;
        let mut line = agentdocker_core::protocol::request_json(request)?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        Ok(stream)
    }

    /// One request, one reply; an error reply is an `Err`. A
    /// `transferring` reply is the daemon handing over to a successor with
    /// nothing applied, so the same request is sent again, unchanged, for
    /// [`TRANSFER_WINDOW`] before that reply is the answer.
    pub fn call(&self, request: &Request) -> Result<Response> {
        let deadline = Instant::now() + TRANSFER_WINDOW;
        loop {
            let reply = self.call_once(request)?;
            let retryable = matches!(
                &reply,
                Response::Error {
                    code: agentdocker_core::ErrorCode::Transferring
                        | agentdocker_core::ErrorCode::StartupFailed,
                    ..
                }
            );
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !retryable || remaining.is_zero() {
                return match reply {
                    Response::Error { code, message, .. } => {
                        Err(RemoteError { code, message }.into())
                    }
                    response => Ok(response),
                };
            }
            std::thread::sleep(Duration::from_millis(250).min(remaining));
        }
    }

    fn call_once(&self, request: &Request) -> Result<Response> {
        let stream = self.connect()?;
        stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        stream.set_write_timeout(Some(CALL_TIMEOUT))?;
        let mut reader = BufReader::new(stream);
        let mut line = agentdocker_core::protocol::request_json(request)?;
        line.push('\n');
        reader.get_mut().write_all(line.as_bytes())?;
        let mut reply = String::new();
        if reader.read_line(&mut reply)? == 0 {
            bail!("agentd closed the connection without answering");
        }
        Ok(serde_json::from_str::<Response>(&reply)?)
    }

    /// Follow the event stream until the daemon ends it, the connection
    /// drops, or `on` returns `false`.
    pub fn events(
        &self,
        replay: usize,
        mut on_ready: impl FnMut(),
        mut on: impl FnMut(Event) -> bool,
    ) -> Result<()> {
        let stream = self.connect()?;
        stream.set_write_timeout(Some(CALL_TIMEOUT))?;
        let mut reader = BufReader::new(stream);
        let mut line = serde_json::to_string(&Request::Events {
            replay,
            ready: true,
        })?;
        line.push('\n');
        reader.get_mut().write_all(line.as_bytes())?;
        let mut buffer = String::new();
        loop {
            buffer.clear();
            if reader.read_line(&mut buffer)? == 0 {
                return Ok(());
            }
            // A frame this build cannot read is skipped, not fatal.
            // `EventKind::Unknown` already absorbs an unfamiliar event
            // kind; this covers the rest of the same problem — a newer
            // daemon answering with a response variant that did not
            // exist when this window was built. Losing one line is a
            // gap in what is shown; losing the stream makes the app
            // report a working daemon as disconnected.
            let Ok(response) = serde_json::from_str::<Response>(&buffer) else {
                continue;
            };
            match response {
                Response::EventsReady => on_ready(),
                Response::Event { event } => {
                    if !on(event) {
                        return Ok(());
                    }
                }
                Response::End => return Ok(()),
                Response::Error { message, .. } => bail!("{message}"),
                Response::Lagged { skipped, .. } => {
                    bail!("event stream missed {skipped} events; reconnecting to refresh snapshots")
                }
                _ => {}
            }
        }
    }

    /// Connect, starting the daemon when nobody listens, as the CLI does.
    fn connect(&self) -> Result<Stream> {
        check_socket(&self.socket)?;
        match Stream::connect(&self.socket) {
            Ok(stream) => return Ok(stream),
            Err(err) if absent(&err) => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot reach agentd at {}", self.socket.display()));
            }
        }
        if !self.autostart {
            bail!(
                "agentd is not listening at {} (autostart is disabled)",
                self.socket.display()
            );
        }
        self.start()
    }

    /// Start `agentd` when nobody listens, then wait for it to answer, as
    /// the CLI does ([`agentdocker_host::presence`]): nothing here takes
    /// the daemon's lock; a spawned daemon's own lock attempt decides which
    /// one serves; a daemon that may be starting or stopping is looked at
    /// again inside the one deadline; one that answers, even with a
    /// refusal, is connected to. One start per [`START_COOLDOWN`] for the
    /// whole window, whichever thread asks.
    #[cfg(unix)]
    fn start(&self) -> Result<Stream> {
        self.start_with(
            START_TIMEOUT,
            || admit_start(&self.socket),
            || spawn_agentd(&self.socket, &self.home),
        )
    }

    /// [`Client::start`], with its deadline, its admission and its way of
    /// spawning given: what the tests stand in for. A start is admitted
    /// once ([`admit_start`], one per [`START_COOLDOWN`] for the whole
    /// window), at its first spawn; a spawn again after our child exited as
    /// a duplicate belongs to the same admitted start, spaced by
    /// [`presence::RESPAWN_AFTER`] inside the same deadline.
    #[cfg(unix)]
    fn start_with(
        &self,
        timeout: Duration,
        admit: impl FnOnce() -> Result<()>,
        mut spawn: impl FnMut() -> Result<Child>,
    ) -> Result<Stream> {
        use agentdocker_host::presence::{self, Next};
        let lock_path = paths::daemon_lock(&self.home, &self.socket);
        let deadline = Instant::now() + timeout;
        let mut admit = Some(admit);
        let mut spawned_at: Option<Instant> = None;
        let log_path = paths::daemon_log(&self.home);
        let mut child = presence::StartingChild::new(&log_path);
        loop {
            check_socket(&self.socket)?;
            if let Some(process) = child.child.as_mut()
                && let Some(status) = process.try_wait()?
            {
                let pid = child.child.take().expect("observed child").id();
                child.record_exit(pid, status);
                if !status.success() {
                    bail!("agentd exited during startup ({status})");
                }
            }
            let look = (Instant::now() + presence::ANSWER_WITHIN).min(deadline);
            let observation = presence::observe_blocking(&self.socket, &lock_path, look);
            let time_left = deadline
                .checked_duration_since(Instant::now())
                .filter(|rest| !rest.is_zero());
            match presence::next(&observation) {
                // Inside the same deadline: a listener that stopped taking
                // connections since the look is waited on only until then.
                Next::Connect if time_left.is_none() => {}
                Next::Connect => match presence::connect_within(&self.socket, deadline) {
                    Ok(stream) => {
                        // The app stays open, so reap our detached daemon if
                        // it later exits.
                        if let Some(mut process) = child.child.take() {
                            std::thread::spawn(move || {
                                let _ = process.wait();
                            });
                        }
                        return Ok(stream);
                    }
                    Err(err) if absent(&err) || presence::busy(&err) => {}
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("cannot reach agentd at {}", self.socket.display())
                        });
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
                    if let Some(admit) = admit.take() {
                        admit()?;
                    }
                    if let Some(parent) = lock_path.parent() {
                        if parent == paths::socket_dir(&self.home) && parent != self.home {
                            dirs::ensure_private_dir(parent)?;
                        } else {
                            std::fs::create_dir_all(parent)?;
                        }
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
                bail!(
                    "agentd did not come up at {}: {}",
                    self.socket.display(),
                    observation.words()
                );
            };
            std::thread::sleep(rest.min(Duration::from_millis(50)));
        }
    }

    #[cfg(windows)]
    fn start(&self) -> Result<Stream> {
        if !may_spawn() {
            bail!(
                "agentd is not listening at {} (a start was attempted moments ago)",
                self.socket.display()
            );
        }
        let lock_path = paths::daemon_lock(&self.home, &self.socket);
        if let Some(parent) = lock_path.parent() {
            if cfg!(windows) && parent == self.home {
                // Protect the state home before creating its lock. A plain
                // directory from an elevated Windows process can belong to
                // Administrators, which the daemon correctly refuses.
                dirs::secure_state_dir(&self.home)
                    .with_context(|| format!("home {} is unusable", self.home.display()))?;
            } else if parent == paths::socket_dir(&self.home) && parent != self.home {
                dirs::ensure_private_dir(parent)?;
            } else {
                std::fs::create_dir_all(parent)?;
            }
        }
        check_socket(&self.socket)?;
        let vacant = lock::try_exclusive(&lock_path)
            .with_context(|| format!("cannot take {}", lock_path.display()))?
            .is_some();
        let child = if vacant {
            Some(spawn_agentd(&self.socket, &self.home)?)
        } else {
            None
        };
        wait_for_start(&self.socket, START_TIMEOUT, child)
    }
}

fn check_socket(socket: &Path) -> Result<()> {
    if !paths::fits_socket(socket) {
        bail!(
            "socket path {} is {} bytes; this OS allows {}",
            socket.display(),
            socket.as_os_str().len(),
            paths::SOCKET_PATH_MAX
        );
    }
    dirs::check_socket_parent(socket)
        .with_context(|| format!("socket directory for {} is unusable", socket.display()))
}

#[cfg(not(unix))]
struct StartingChild(Option<Child>);

#[cfg(not(unix))]
impl Drop for StartingChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
fn wait_for_start(socket: &Path, timeout: Duration, child: Option<Child>) -> Result<Stream> {
    let mut child = StartingChild(child);
    let deadline = Instant::now() + timeout;
    loop {
        check_socket(socket)?;
        if let Some(process) = child.0.as_mut()
            && let Some(status) = process.try_wait()?
        {
            bail!("agentd exited during startup ({status})");
        }
        match Stream::connect(socket) {
            Ok(stream) => {
                // The app stays open, so reap our detached daemon if it later
                // exits. Startup failures are instead killed and reaped by Drop.
                if let Some(mut process) = child.0.take() {
                    std::thread::spawn(move || {
                        let _ = process.wait();
                    });
                }
                return Ok(stream);
            }
            Err(err) if absent(&err) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("agentd did not come up at {}", socket.display()));
            }
        }
    }
}

fn absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// The daemon [`daemon_to_start`](agentdocker_host::installation::daemon_to_start)
/// names, detached with its output on the daemon log.
fn spawn_agentd(socket: &Path, home: &Path) -> Result<Child> {
    let daemon = agentdocker_host::installation::daemon_to_start(
        agentdocker_host::procinfo::executable_path()
            .ok()
            .as_deref(),
    );
    let exe = &daemon.program;
    agentdocker_host::dirs::secure_state_dir(home)?;
    let log = agentdocker_host::dirs::private_file(&paths::daemon_log(home), true, true)?;
    let mut command = daemon.command();
    agentdocker_host::command::detach(&mut command);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    #[test]
    fn failed_inventory_reply_preserves_its_typed_daemon_error() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert!(matches!(
                serde_json::from_str::<Request>(&request).unwrap(),
                Request::Runtimes
            ));
            serde_json::to_writer(
                reader.get_mut(),
                &Response::Error {
                    code: agentdocker_core::ErrorCode::Unavailable,
                    message: "desktop inventory unavailable".into(),
                    details: None,
                },
            )
            .unwrap();
            reader.get_mut().write_all(b"\n").unwrap();
        });
        let client = Client {
            socket,
            home: tmp.path().to_owned(),
            autostart: false,
        };
        let error = client.call(&Request::Runtimes).unwrap_err();
        server.join().unwrap();
        let remote = error.downcast_ref::<RemoteError>().unwrap();
        assert_eq!(remote.code, agentdocker_core::ErrorCode::Unavailable);
        assert_eq!(remote.message, "desktop inventory unavailable");
    }

    /// A daemon handing over answers `transferring` with nothing applied;
    /// the request is sent again until a daemon answers it, so the window
    /// never shows the handover as a failure.
    #[test]
    fn a_transferring_reply_is_sent_again_until_answered() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = 0;
            for answer in [
                Response::Error {
                    code: agentdocker_core::ErrorCode::Transferring,
                    message: "coordination is being transferred".into(),
                    details: None,
                },
                Response::Error {
                    code: agentdocker_core::ErrorCode::Transferring,
                    message: "coordination is being transferred".into(),
                    details: None,
                },
                Response::Pong {
                    starting: false,
                    version: "0.0.0-fake".into(),
                    uptime_secs: 1,
                    restricted: None,
                    pid: None,
                    executable: None,
                    experimental: None,
                    judge: None,
                    features: Vec::new(),
                    authority: None,
                },
            ] {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(matches!(
                    serde_json::from_str::<Request>(&request).unwrap(),
                    Request::Ping
                ));
                seen += 1;
                serde_json::to_writer(reader.get_mut(), &answer).unwrap();
                reader.get_mut().write_all(b"\n").unwrap();
            }
            seen
        });
        let client = Client {
            socket,
            home: tmp.path().to_owned(),
            autostart: false,
        };
        let started = Instant::now();
        let reply = client.call(&Request::Ping).unwrap();
        assert!(matches!(reply, Response::Pong { ref version, .. } if version == "0.0.0-fake"));
        assert_eq!(server.join().unwrap(), 3, "sent again until answered");
        assert!(started.elapsed() >= Duration::from_millis(450));
    }

    #[test]
    fn event_readiness_recovers_an_idle_connection_and_lag_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert!(matches!(
                serde_json::from_str::<Request>(&request).unwrap(),
                Request::Events { ready: true, .. }
            ));
            reader
                .get_mut()
                .write_all(b"{\"type\":\"events_ready\"}\n{\"type\":\"lagged\",\"skipped\":7}\n")
                .unwrap();
        });
        let client = Client {
            socket,
            home: tmp.path().into(),
            autostart: false,
        };
        let mut ready = false;
        let error = client
            .events(
                100,
                || ready = true,
                |_| panic!("no event needed for readiness"),
            )
            .unwrap_err();
        server.join().unwrap();
        assert!(ready);
        assert!(error.to_string().contains("missed 7 events"));
    }

    #[test]
    fn untrusted_existing_fallback_is_rejected_before_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h".repeat(120));
        let parent = paths::socket_dir(&home);
        dirs::ensure_private_dir(&parent).unwrap();
        let socket = parent.join(paths::HOST_SOCKET);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let client = Client {
            socket: socket.clone(),
            home,
            autostart: false,
        };
        let error = client.call(&Request::Ping).unwrap_err();
        // Restore and clean up our fixture before asserting the result.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let accepted = listener.accept();
        drop(listener);
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir(parent).unwrap();
        assert!(format!("{error:#}").contains("writable by others"));
        assert_eq!(accepted.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn disabled_autostart_and_overlong_socket_have_no_startup_side_effects() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("new-home");
        let client = Client {
            socket: tmp.path().join("sock"),
            home: home.clone(),
            autostart: false,
        };
        assert!(
            client
                .connect()
                .unwrap_err()
                .to_string()
                .contains("autostart is disabled")
        );
        let client = Client {
            socket: tmp.path().join("s".repeat(paths::SOCKET_PATH_MAX)),
            home: home.clone(),
            autostart: true,
        };
        assert!(client.connect().unwrap_err().to_string().contains("bytes"));
        assert!(!home.exists());
    }

    /// A pong, as a daemon answers `ping`.
    fn answering(socket: &Path) -> (UnixListener, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, Write};
        let listener = UnixListener::bind(socket).unwrap();
        let serving = listener.try_clone().unwrap();
        let thread = std::thread::spawn(move || {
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
        (listener, thread)
    }

    #[test]
    fn startup_failure_reaps_owned_child_and_success_keeps_it_alive() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let client = Client::isolated(socket.clone());
        // An expired wait admits nothing and starts nothing.
        let (mut admitted, mut spawned) = (0, 0);
        let error = client
            .start_with(
                Duration::ZERO,
                || {
                    admitted += 1;
                    Ok(())
                },
                || {
                    spawned += 1;
                    Ok(Command::new("/bin/sleep").arg("30").spawn()?)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("did not come up"), "{error}");
        assert_eq!((admitted, spawned), (0, 0));
        // A wait that runs out after its spawn reaps the child it owns.
        let mut pid = 0;
        let error = client
            .start_with(
                Duration::from_millis(100),
                || Ok(()),
                || {
                    let child = Command::new("/bin/sleep").arg("30").spawn()?;
                    pid = child.id() as i32;
                    Ok(child)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("did not come up"), "{error}");
        // SAFETY: the PID belongs to the child started above; signal 0 only probes.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "an owned child is reaped"
        );

        let error = client
            .start_with(
                Duration::from_secs(2),
                || Ok(()),
                || Ok(Command::new("/bin/sh").args(["-c", "exit 7"]).spawn()?),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("exited during startup"),
            "{error}"
        );

        // The daemon comes up after the spawn: our child is kept, and
        // reaped in the background when it exits later.
        let mut serving = None;
        let stream = client
            .start_with(
                Duration::from_secs(2),
                || Ok(()),
                || {
                    let child = Command::new("/bin/sleep").arg("30").spawn()?;
                    pid = child.id() as i32;
                    serving = Some(answering(&socket));
                    Ok(child)
                },
            )
            .unwrap();
        // SAFETY: only this test's still-running child is probed and terminated.
        let alive = unsafe { libc::kill(pid, 0) };
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        assert_eq!(alive, 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "the background waiter reaps a later exit"
        );
        drop(stream);
        drop(serving);
    }

    /// A start is admitted once for the whole window; our child exiting as
    /// a duplicate leaves the same admitted start to spawn again once the
    /// holder has gone, 250 ms on and inside its own deadline, while another
    /// start in the meantime is refused by the cooldown.
    #[test]
    fn a_duplicate_is_retried_within_its_admitted_start() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("sock");
        let client = Client::isolated(socket.clone());
        let mut spawns: Vec<Instant> = Vec::new();
        let mut serving = None;
        let mut second = None;
        let mut pid = 0;
        let stream = client
            .start_with(
                Duration::from_secs(3),
                || admit_start(&socket),
                || {
                    spawns.push(Instant::now());
                    if spawns.len() == 1 {
                        // Another thread's start while ours is admitted.
                        second = Some(admit_start(&socket));
                        // A duplicate: another daemon held the lock, and is
                        // gone again before it listened.
                        Ok(Command::new("/bin/sh").args(["-c", "exit 0"]).spawn()?)
                    } else {
                        serving = Some(answering(&socket));
                        let child = Command::new("/bin/sleep").arg("30").spawn()?;
                        pid = child.id() as i32;
                        Ok(child)
                    }
                },
            )
            .unwrap();
        assert_eq!(spawns.len(), 2, "one retry after the duplicate");
        assert!(
            spawns[1] - spawns[0] >= agentdocker_host::presence::RESPAWN_AFTER,
            "no early retry"
        );
        let refused = second.expect("the other start was tried").unwrap_err();
        assert!(refused.to_string().contains("moments ago"), "{refused}");
        // SAFETY: only this test's still-running child is terminated.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(stream);
        drop(serving);
    }
}
