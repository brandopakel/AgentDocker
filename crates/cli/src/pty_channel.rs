//! Owned-PTY terminal wrapper (`Surface B`) for `agentdocker agy`.
//!
//! Spawns `agy` on a pseudo-terminal owned by this wrapper process, relays
//! terminal I/O, window resizes (`SIGWINCH`), and job-control signals
//! (`SIGTSTP` / `SIGCONT`) without blocking on the daemon (`F6`), binds to the
//! registered session via `Request::BindInput` (`F2`), and injects
//! [`agentdocker_core::pty_channel::PTY_WAKE_BYTES`] only when all three gates
//! hold with zero `.await` gap between checking `stdin` readiness and writing
//! to the PTY master (`D2`).

/// Whether `host_pid` (the Antigravity CLI process) is a direct child of the
/// live `agentdocker agy` PTY wrapper named in `AGENTDOCKER_PTY_CHANNEL_WRAPPER`.
///
/// Checking direct parentage (`host.ppid == wrapper_pid`) plus liveness in
/// `table` ensures an inherited variable in a nested child or a reparented
/// process whose wrapper exited is treated as unwrapped.
pub(crate) fn wrapped_by_pty_channel(
    host_pid: u32,
    env_value: Option<&str>,
    table: &[agentdocker_host::procinfo::Process],
) -> bool {
    let Some(wrapper_pid) = env_value
        .map(str::trim)
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|&pid| pid > 0 && pid != host_pid)
    else {
        return false;
    };
    let Some(host) = table.iter().find(|proc| proc.pid == host_pid) else {
        return false;
    };
    host.ppid == wrapper_pid && table.iter().any(|proc| proc.pid == wrapper_pid)
}

#[cfg(not(unix))]
pub async fn run_owned(
    _client: crate::client::Client,
    _program: &std::path::Path,
    _arguments: &[String],
    _profile_dir: &std::path::Path,
    _standby_secs: u64,
    _launch_project: Option<String>,
    _launch_role: Option<agentdocker_core::LaunchRole>,
) -> anyhow::Result<i32> {
    anyhow::bail!("the Antigravity CLI owned-PTY wrapper runs only on macOS and Linux")
}

#[cfg(unix)]
pub use unix::run_owned;
#[cfg(unix)]
pub(crate) use unix::{open_pty, run_owned_with_pty};

#[cfg(unix)]
mod unix {
    use std::collections::BTreeMap;
    use std::fs::File;
    use std::io::{self, IsTerminal, Write};
    use std::os::fd::{AsFd, AsRawFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use agentdocker_core::pty_channel::{
        ComposerTracker, PTY_CTRL_U, PTY_WAKE_BYTES, PtyChannelReport, PtyChannelSurface,
        PtyLifecycle, PtyReportClock, PtyTurnEnd, ScreenMatch, WAKE_IN_FLIGHT_TIMEOUT,
        WakeDecision, decide_wake, derive_hook_gates, should_clear_timed_out_wake,
    };
    use agentdocker_core::{
        AgentRecord, HUMAN, MessageId, ProcessIdentity, ProviderGeneration, Request, Response,
    };
    use agentdocker_host::pty::{self, Pty};
    use anyhow::{Context, Result};
    use chrono::{DateTime, Utc};
    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;
    use tokio::signal::unix::{SignalKind, signal};
    use tokio::sync::{mpsc, watch};

    use crate::client::{Backend, Client};
    use crate::hooks::antigravity;

    const DAEMON_RPC_TIMEOUT: Duration = Duration::from_millis(600);
    /// Best-effort ceiling for warming `agentd` before spawning `agy`, so the
    /// daemon is already listening when `PrepareLaunch` and `SessionStart` run.
    const DAEMON_WARM_TIMEOUT: Duration = Duration::from_secs(3);
    /// How often the poller reads the record and the queue: two requests a
    /// read, and the queue's read is written down by the daemon (the reader
    /// was seen), under the lock every hook needs inside its one second. No
    /// faster than the Codex bridge reads its own.
    const POLL_INTERVAL: Duration = Duration::from_millis(500);
    const SNAPSHOT_MAX_AGE_MS: i64 = 350;
    /// How long a CLI told to end is given before it is killed.
    const ENDING_GRACE: chrono::Duration = chrono::Duration::seconds(5);
    /// How many times a wake's start or its timeout is put to the daemon
    /// before the wrapper goes on without an answer.
    const WAKE_REPORT_ATTEMPTS: usize = 3;

    /// Fresh, daemon-verified gate and queue reading (`F6`: never synthesized
    /// from stale cache when the daemon is unreachable).
    #[derive(Clone, Debug)]
    pub(super) struct VerifiedWakeCheck {
        pub fetched_at: DateTime<Utc>,
        pub lifecycle: PtyLifecycle,
        pub turn_end: PtyTurnEnd,
        pub paused: bool,
        pub wake_in_flight_on_record: bool,
        pub deliverable_messages: Vec<MessageId>,
    }

    /// Latest daemon status observed by the background poller, used to sync
    /// `wake_in_flight` completion and `unrecognised` pause state without
    /// blocking the terminal relay (`F6`).
    #[derive(Clone, Debug, Default)]
    struct PollerStatus {
        bound: bool,
        paused: bool,
        lifecycle_allows_wake: bool,
        wake_in_flight_on_record: bool,
        /// The last reading had mail waiting behind open gates: a wake would
        /// go. Only then does the relay ask for a reading ahead of the next
        /// poll.
        wake_ready: bool,
        /// How many of this wrapper's `WakeInjected` reports the daemon has
        /// answered `Ok`. A reading of `wake_in_flight_on_record` says nothing
        /// about a wake whose report the daemon has not taken yet.
        wake_reports_applied: u64,
    }

    struct TerminalReports {
        tx: mpsc::Sender<(DateTime<Utc>, PtyChannelReport)>,
        clock: PtyReportClock,
    }

    impl TerminalReports {
        fn send(&mut self, now: DateTime<Utc>, report: PtyChannelReport) {
            // Never block the relay. If the queue is full, the next batch or
            // tick can still send the state that is due.
            if let Ok(permit) = self.tx.try_reserve() {
                self.clock.sent(&report, now);
                permit.send((now, report));
            }
        }

        fn after_output(&mut self, now: DateTime<Utc>, last_typed_at: Option<DateTime<Utc>>) {
            if let Some(report) =
                self.clock
                    .unsettled(PtyChannelSurface::TerminalWrapper, last_typed_at, now)
            {
                self.send(now, report);
            }
        }
    }

    /// Whether a reading says a wake would go now: mail waits, the hooks'
    /// gates are open, the channel is not paused and the record holds no
    /// wake still out (one left by a wrapper that is gone stands there until
    /// it times out, and `decide_wake` refuses while it does).
    fn wake_ready(check: &VerifiedWakeCheck) -> bool {
        !check.deliverable_messages.is_empty()
            && check.lifecycle.allows_wake()
            && check.turn_end.allows_wake()
            && !check.paused
            && !check.wake_in_flight_on_record
    }

    /// Whether the relay asks the poller for a reading now, ahead of its next
    /// poll: only to check once more before a wake it has cause to expect.
    /// An idle session with nothing waiting, or with mail behind a closed
    /// gate, is read at the poller's own pace and no faster.
    pub(super) fn owes_wake_check(
        wake_ready: bool,
        wake_in_flight: bool,
        typing_quiet: bool,
        composer_idle: bool,
    ) -> bool {
        wake_ready && !wake_in_flight && typing_quiet && composer_idle
    }

    /// The wrapper's own note of the wake line it last wrote.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct LocalWake {
        pub injected_at: DateTime<Utc>,
        /// This wake's number among the wrapper's injections, from 1.
        pub seq: u64,
    }

    /// Whether the daemon's record says `wake` is over: it took the report of
    /// this wake and no longer shows a wake in flight (a turn acknowledged
    /// it, or it was settled). A record that does not show the wake *yet*,
    /// because the daemon is slow to take the report, says nothing: forgetting
    /// the wake then would drop its timeout and leave its line in the
    /// composer, read as a draft, with nothing to clear it.
    pub(super) fn wake_over_on_record(
        wake: LocalWake,
        reports_applied: u64,
        in_flight_on_record: bool,
    ) -> bool {
        reports_applied >= wake.seq && !in_flight_on_record
    }

    /// Reversible raw-mode guard supporting temporary restoration of cooked
    /// settings across `SIGTSTP` / `SIGCONT` (`S4`).
    pub(super) struct SuspendableRawMode {
        fd: RawFd,
        saved: libc::termios,
        raw: libc::termios,
        is_raw: bool,
    }

    impl SuspendableRawMode {
        pub fn enter(fd: RawFd) -> io::Result<Self> {
            // SAFETY: `saved` is populated by `tcgetattr` before reading.
            unsafe {
                let mut saved: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut saved) < 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut raw = saved;
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(fd, libc::TCSANOW, &raw) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    fd,
                    saved,
                    raw,
                    is_raw: true,
                })
            }
        }

        pub fn suspend_to_cooked(&mut self) -> io::Result<()> {
            if !self.is_raw {
                return Ok(());
            }
            // SAFETY: `self.saved` came from `tcgetattr` on `self.fd`.
            let rc = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            self.is_raw = false;
            Ok(())
        }

        pub fn resume_to_raw(&mut self) -> io::Result<()> {
            if self.is_raw {
                return Ok(());
            }
            // SAFETY: `self.raw` was derived from `self.saved` on `self.fd`.
            let rc = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.raw) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            self.is_raw = true;
            Ok(())
        }
    }

    impl Drop for SuspendableRawMode {
        fn drop(&mut self) {
            if self.is_raw {
                // SAFETY: restoring original termios on `self.fd`.
                unsafe {
                    libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
                }
                self.is_raw = false;
            }
        }
    }

    /// Opens `fd` for non-blocking `AsyncFd` reads: prefers an independent
    /// terminal description via [`pty::nonblocking_input`], falling back when
    /// `/dev` enumeration is restricted (e.g. sandboxes or minimal containers)
    /// to a duplicated descriptor whose original status flags are restored on
    /// drop.
    pub(super) struct NonblockingInput {
        file: Option<File>,
        restore_flags_on: Option<(RawFd, libc::c_int)>,
    }

    impl NonblockingInput {
        pub fn open(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<Self> {
            if let Ok(reopened) = pty::nonblocking_input(fd) {
                return Ok(Self {
                    file: Some(reopened),
                    restore_flags_on: None,
                });
            }
            let dup = File::from(fd.try_clone_to_owned()?);
            let raw = dup.as_raw_fd();
            // SAFETY: `raw` is a valid open descriptor we just duplicated.
            let orig_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
            if orig_flags < 0 {
                return Err(io::Error::last_os_error());
            }
            set_nonblocking(raw)?;
            Ok(Self {
                file: Some(dup),
                restore_flags_on: Some((fd.as_raw_fd(), orig_flags)),
            })
        }

        pub fn take_file(&mut self) -> File {
            self.file
                .take()
                .expect("NonblockingInput::take_file called once")
        }
    }

    impl Drop for NonblockingInput {
        fn drop(&mut self) {
            drop(self.file.take());
            if let Some((fd, flags)) = self.restore_flags_on.take() {
                // SAFETY: restoring original file status flags on caller's fd.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFL, flags);
                }
            }
        }
    }

    fn write_all_resilient(file: &mut File, mut data: &[u8]) -> io::Result<()> {
        let fd = file.as_raw_fd();
        while !data.is_empty() {
            match file.write(data) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "stdout write 0")),
                Ok(n) => data = &data[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: valid stack `pollfd`, short bounded wait for terminal drain.
                    unsafe {
                        libc::poll(&mut pfd, 1, 50);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        file.flush()
    }
    fn set_nonblocking(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is a valid open descriptor owned by caller.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: preserving existing flags and adding `O_NONBLOCK`.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn poll_ready(fd: RawFd, events: libc::c_short) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: single stack `pollfd`, zero timeout (`0` ms, never blocks).
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        rc > 0 && (pfd.revents & events) != 0
    }

    /// One `write` of `bytes` to `fd` if it is ready, and how many bytes
    /// went: 0 when it was not ready. A short write has put part of the line
    /// on the terminal, so the caller owes the rest, ahead of anything else.
    fn write_once_nonblocking(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
        if !poll_ready(fd, libc::POLLOUT) {
            return Ok(0);
        }
        // SAFETY: `bytes` slice is valid for `bytes.len()`.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(written as usize)
    }

    /// The part of `bytes` a write of `written` bytes still owes.
    pub(super) fn owed_after(bytes: &[u8], written: usize) -> &[u8] {
        &bytes[written.min(bytes.len())..]
    }

    // A writer can keep a PTY readable forever. Return to the relay after
    // each batch without clearing readiness until we reach WouldBlock.
    const OUTPUT_BATCH: usize = 64 * 1024;

    fn read_available_nonblocking(fd: RawFd, out: &mut Vec<u8>) -> io::Result<bool> {
        read_nonblocking(fd, out, usize::MAX)
    }

    fn read_nonblocking(fd: RawFd, out: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
        let mut buf = [0u8; 8192];
        let mut eof = false;
        while out.len() < limit {
            let len = buf.len().min(limit - out.len());
            // SAFETY: len is at most the size of this writable stack buffer.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), len) };
            if n > 0 {
                out.extend_from_slice(&buf[..n as usize]);
            } else if n == 0 {
                eof = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                // On Linux, reading a PTY master after the slave closes yields EIO.
                if err.raw_os_error() == Some(libc::EIO) {
                    eof = true;
                    break;
                }
                return Err(err);
            }
        }
        Ok(eof)
    }

    /// What a child's process is doing, asked without waiting.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum ChildState {
        Running,
        /// It stopped itself or was stopped (Ctrl-Z in its own terminal).
        Stopped,
        /// It ended; reading this reaped it.
        Ended(std::process::ExitStatus),
    }

    /// Asks the kernel about `pid`, a child of this process, stops included:
    /// the CLI is in raw mode on its own terminal, so Ctrl-Z reaches it as a
    /// key and it stops itself, which no signal to this wrapper says.
    pub(super) fn child_state(pid: u32) -> ChildState {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return ChildState::Running;
        };
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is a valid out-pointer; `WNOHANG` never blocks.
        let got = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
        if got != pid {
            return ChildState::Running;
        }
        if libc::WIFSTOPPED(status) {
            ChildState::Stopped
        } else {
            ChildState::Ended(std::process::ExitStatus::from_raw(status))
        }
    }

    fn exit_code_of(status: std::process::ExitStatus) -> i32 {
        if let Some(code) = status.code() {
            code
        } else if let Some(sig) = status.signal() {
            128 + sig
        } else {
            1
        }
    }

    pub(crate) fn open_pty() -> Result<Pty> {
        Pty::open().context("cannot open terminal pair for Antigravity CLI")
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_owned(
        client: Client,
        program: &Path,
        arguments: &[String],
        profile_dir: &Path,
        standby_secs: u64,
        launch_project: Option<String>,
        launch_role: Option<agentdocker_core::LaunchRole>,
        launch_command: Option<Vec<String>>,
        allow_agentdocker_tools: bool,
    ) -> Result<i32> {
        run_owned_with_pty(
            client,
            program,
            arguments,
            profile_dir,
            standby_secs,
            launch_project,
            launch_role,
            None,
            launch_command,
            allow_agentdocker_tools,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_owned_with_pty(
        client: Client,
        program: &Path,
        arguments: &[String],
        profile_dir: &Path,
        standby_secs: u64,
        launch_project: Option<String>,
        launch_role: Option<agentdocker_core::LaunchRole>,
        launch_name: Option<agentdocker_core::agent::LaunchName>,
        launch_command: Option<Vec<String>>,
        allow_agentdocker_tools: bool,
        preopened_pty: Option<Pty>,
    ) -> Result<i32> {
        // Best-effort warm-up so `agentd` is already listening before `agy`
        // spawns and fires its first `SessionStart` (and before `PrepareLaunch`
        // runs under `DAEMON_RPC_TIMEOUT`). Failure or `AGENTDOCKER_NO_AUTOSTART`
        // never blocks launch.
        let _ = tokio::time::timeout(DAEMON_WARM_TIMEOUT, client.call(&Request::Ping)).await;

        let stdin = io::stdin();
        let stdout = io::stdout();
        if !stdin.is_terminal() || !stdout.is_terminal() {
            use std::os::unix::process::CommandExt as _;
            let error = Command::new(program).args(arguments).exec();
            anyhow::bail!("cannot start {}: {error}", program.display());
        }

        let stdin_fd = stdin.as_raw_fd();
        let stdout_fd = stdout.as_raw_fd();
        let (cols, rows) = pty::window_size(stdin_fd)
            .or_else(|| pty::window_size(stdout_fd))
            .unwrap_or((80, 24));

        let mut pty = match preopened_pty {
            Some(pty) => pty,
            None => open_pty()?,
        };
        let _ = pty.resize(cols, rows);
        let slave = pty.take_slave().context("missing PTY slave")?;

        let mut cmd = Command::new(program);
        cmd.args(arguments)
            .env_remove("AGENTDOCKER_AGENT_ID")
            .env_remove("AGENTDOCKER_AGENT_NAME")
            .env("AGENTDOCKER_SOCKET", client.socket_path())
            .env("AGENTDOCKER_HOME", agentdocker_host::dirs::home())
            .env(
                agentdocker_core::pty_channel::PTY_CHANNEL_WRAPPER_ENV,
                std::process::id().to_string(),
            )
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: `take_controlling_terminal` uses only async-signal-safe calls.
        unsafe {
            cmd.pre_exec(|| pty::take_controlling_terminal());
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("cannot start {}", program.display()))?;
        let child_pid = child.id();
        let child_born = agentdocker_host::procinfo::start_time(child_pid).unwrap_or_else(Utc::now);

        if standby_secs > 0
            || launch_role.is_some()
            || launch_name.is_some()
            || launch_command.is_some()
            || allow_agentdocker_tools
        {
            let launch_req = Request::PrepareLaunch {
                from: HUMAN.into(),
                project: launch_project,
                pid: child_pid,
                born: child_born,
                role: launch_role.clone(),
                name: launch_name,
                standby_secs: (standby_secs > 0).then_some(standby_secs),
                command: launch_command,
                allow_agentdocker_tools,
            };
            // The channel does not depend on the fallback, so a refusal does
            // not stop the session; it is said, since a paused channel then
            // has nothing behind it.
            match tokio::time::timeout(DAEMON_RPC_TIMEOUT, client.call(&launch_req)).await {
                Ok(Ok(_)) => {
                    if standby_secs > 0 {
                        eprintln!(
                            "AgentDocker: live terminal channel active (with {} standby fallback).",
                            crate::format::span_secs(standby_secs)
                        );
                    } else {
                        eprintln!("AgentDocker: live terminal channel active.");
                    }
                }
                Ok(Err(err)) => eprintln!(
                    "AgentDocker: live terminal channel active; pre-launch grant was not armed: {err:#}"
                ),
                Err(_) => eprintln!(
                    "AgentDocker: live terminal channel active; pre-launch grant was not armed: the daemon did not answer in time"
                ),
            }
        }

        let raw_guard =
            SuspendableRawMode::enter(stdin_fd).context("cannot put terminal into raw mode")?;
        let mut nb_in = NonblockingInput::open(stdin.as_fd())
            .context("cannot open non-blocking terminal input")?;
        let user_in_file = nb_in.take_file();
        let master_owned = pty.into_master();
        set_nonblocking(master_owned.as_raw_fd())?;

        let stdout_dup = File::from(stdout.as_fd().try_clone_to_owned()?);
        let code = run_supervised_relay(
            client,
            &mut child,
            child_pid,
            child_born,
            profile_dir.to_path_buf(),
            raw_guard,
            stdin_fd,
            user_in_file,
            stdout_dup,
            File::from(master_owned),
            (cols, rows),
        )
        .await;
        drop(nb_in);
        code
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_supervised_relay<B: Backend + Clone>(
        backend: B,
        child: &mut std::process::Child,
        child_pid: u32,
        child_born: DateTime<Utc>,
        profile_dir: PathBuf,
        mut raw_guard: SuspendableRawMode,
        size_fd: RawFd,
        user_in_file: File,
        mut user_out_file: File,
        master_file: File,
        initial_size: (u16, u16),
    ) -> Result<i32> {
        // SAFETY: Each registration owns its File. The relay only borrows the
        // files for I/O, so their descriptors stay open and unchanged.
        let user_in = unsafe { AsyncFd::register_with_interest(user_in_file, Interest::READABLE)? };
        // SAFETY: The same ownership and borrowing apply to the PTY master.
        let master = unsafe { AsyncFd::register(master_file)? };
        let user_in_raw = user_in.as_raw_fd();
        let master_raw = master.as_raw_fd();

        let (report_tx, report_rx) = mpsc::channel::<(DateTime<Utc>, PtyChannelReport)>(64);
        let (check_req_tx, check_req_rx) = mpsc::channel::<()>(1);
        let (verified_tx, mut verified_rx) = mpsc::channel::<VerifiedWakeCheck>(4);
        let (status_tx, status_rx) = watch::channel(PollerStatus::default());
        let (stop_poller_tx, stop_poller_rx) = watch::channel(false);

        let poller_backend = backend.clone();
        let poller_fut = daemon_poller(
            poller_backend,
            child_pid,
            child_born,
            profile_dir,
            report_rx,
            check_req_rx,
            verified_tx,
            status_tx,
            stop_poller_rx,
        );
        tokio::pin!(poller_fut);
        let mut poller_done = false;

        let mut sigwinch = signal(SignalKind::window_change())?;
        let mut sigtstp = signal(SignalKind::from_raw(libc::SIGTSTP))?;
        let mut sigcont = signal(SignalKind::from_raw(libc::SIGCONT))?;
        let mut sigchld = signal(SignalKind::child())?;
        // A signal that ends this wrapper must not leave the person's terminal
        // in raw mode, nor the CLI running under nobody: it is passed to the
        // CLI, and the wrapper leaves the ordinary way once the CLI has.
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sighup = signal(SignalKind::hangup())?;
        let mut sigquit = signal(SignalKind::quit())?;
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut ending: Option<(i32, DateTime<Utc>)> = None;
        // When the person last pressed Ctrl-Z, for telling that the CLI then
        // gave its terminal up to suspend.
        let mut suspend_key_at: Option<DateTime<Utc>> = None;

        let mut tracker = ComposerTracker::new(initial_size.0, initial_size.1);
        let mut last_typed_at: Option<DateTime<Utc>> = None;
        let mut reports = TerminalReports {
            tx: report_tx,
            clock: PtyReportClock::default(),
        };
        let mut wake_in_flight: Option<LocalWake> = None;
        let mut wakes_injected: u64 = 0;
        let mut ctrl_u_sent_at: Option<DateTime<Utc>> = None;
        // Since when the daemon's record has shown a wake in flight that this
        // wrapper no longer holds (its timeout report got no answer).
        let mut orphan_wake_since: Option<DateTime<Utc>> = None;

        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut in_buf = Vec::with_capacity(4096);
        let mut pending_to_master: std::collections::VecDeque<u8> =
            std::collections::VecDeque::with_capacity(8192);
        let mut out_buf = Vec::with_capacity(8192);
        let mut user_in_open = true;

        let exit_status = loop {
            // Asked on every pass, a tick at the latest: the runtime's handler
            // for SIGCHLD is told of a child that ended, not of one that
            // stopped, so a stop is found by asking.
            match child_state(child_pid) {
                ChildState::Ended(status) => break status,
                ChildState::Stopped => {
                    // The CLI stopped itself (Ctrl-Z reaches it as a key): give
                    // the person their shell back, as it would without a
                    // wrapper. `fg` continues this process, and the SIGCONT
                    // branch below continues the CLI.
                    let _ = raw_guard.suspend_to_cooked();
                    // SAFETY: stopping our own process after restoring termios.
                    unsafe {
                        libc::kill(std::process::id() as i32, libc::SIGSTOP);
                    }
                }
                ChildState::Running => {}
            }
            tokio::select! {
                biased;
                _ = sigchld.recv() => {}
                _ = sigwinch.recv() => {
                    if let Some((cols, rows)) = pty::window_size(size_fd) {
                        let _ = pty::set_window_size(master_raw, cols, rows);
                        tracker.resize(cols, rows);
                    }
                }
                _ = sigterm.recv() => {
                    signal_child_group(child_pid, libc::SIGTERM);
                    ending.get_or_insert((libc::SIGTERM, Utc::now()));
                }
                _ = sighup.recv() => {
                    signal_child_group(child_pid, libc::SIGHUP);
                    ending.get_or_insert((libc::SIGHUP, Utc::now()));
                }
                _ = sigquit.recv() => {
                    signal_child_group(child_pid, libc::SIGTERM);
                    ending.get_or_insert((libc::SIGQUIT, Utc::now()));
                }
                _ = sigint.recv() => {
                    // An interrupt is the CLI's to read (it cancels a turn):
                    // passed on, and the wrapper stays.
                    signal_child_group(child_pid, libc::SIGINT);
                }
                _ = sigtstp.recv() => {
                    let _ = raw_guard.suspend_to_cooked();
                    if let Ok(pgid) = i32::try_from(child_pid) {
                        // SAFETY: forwarding terminal stop to child's process group.
                        unsafe {
                            libc::kill(-pgid, libc::SIGTSTP);
                        }
                    }
                    // SAFETY: stopping our own process after restoring termios.
                    unsafe {
                        libc::kill(std::process::id() as i32, libc::SIGSTOP);
                    }
                }
                _ = sigcont.recv() => {
                    let _ = raw_guard.resume_to_raw();
                    if let Some((cols, rows)) = pty::window_size(size_fd) {
                        let _ = pty::set_window_size(master_raw, cols, rows);
                        tracker.resize(cols, rows);
                    }
                    if let Ok(pgid) = i32::try_from(child_pid) {
                        // SAFETY: resuming child's process group.
                        unsafe {
                            libc::kill(-pgid, libc::SIGCONT);
                        }
                    }
                }
                // The poller runs in this same task. Let it drain reports
                // and complete RPCs even if output is always ready.
                () = &mut poller_fut, if !poller_done => {
                    poller_done = true;
                }
                ready = master.readable() => {
                    let mut guard = ready?;
                    out_buf.clear();
                    match read_nonblocking(master_raw, &mut out_buf, OUTPUT_BATCH) {
                        Ok(eof) => {
                            if !out_buf.is_empty() {
                                let now = Utc::now();
                                tracker.feed(&out_buf, now);
                                if status_rx.borrow().bound {
                                    reports.after_output(now, last_typed_at);
                                }
                                write_all_resilient(&mut user_out_file, &out_buf)?;
                            }
                            if eof {
                                let status = tokio::task::block_in_place(|| child.wait())?;
                                break status;
                            }
                            if out_buf.len() < OUTPUT_BATCH {
                                guard.clear_ready();
                            }
                        }
                        Err(_) => {
                            guard.clear_ready();
                        }
                    }
                }
                ready = master.writable(), if !pending_to_master.is_empty() => {
                    let mut guard = ready?;
                    let (front, _) = pending_to_master.as_slices();
                    match guard.try_io(|inner| {
                        let fd = inner.as_raw_fd();
                        // SAFETY: `front` is a valid contiguous byte slice.
                        let n = unsafe { libc::write(fd, front.as_ptr().cast(), front.len()) };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    }) {
                        Ok(Ok(0)) => {
                            pending_to_master.clear();
                        }
                        Ok(Ok(n)) => {
                            pending_to_master.drain(..n);
                        }
                        Ok(Err(err)) if err.raw_os_error() == Some(libc::EIO) => {
                            pending_to_master.clear();
                        }
                        Ok(Err(err)) => return Err(err.into()),
                        Err(_would_block) => {}
                    }
                }
                ready = user_in.readable(), if user_in_open && pending_to_master.len() < 65_536 => {
                    let mut guard = ready?;
                    in_buf.clear();
                    match read_available_nonblocking(user_in_raw, &mut in_buf) {
                        Ok(eof) => {
                            if !in_buf.is_empty() {
                                last_typed_at = Some(Utc::now());
                                if has_suspend_key(&in_buf) {
                                    suspend_key_at = last_typed_at;
                                }
                                pending_to_master.extend(&in_buf);
                            }
                            if eof {
                                user_in_open = false;
                            } else {
                                guard.clear_ready();
                            }
                        }
                        Err(_) => {
                            guard.clear_ready();
                        }
                    }
                }
                Some(verified) = verified_rx.recv() => {
                    // `D2` + `F6`: zero `.await` between polling `user_in_raw` for
                    // arriving keystrokes, checking freshness & all 3 gates, and
                    // writing `PTY_WAKE_BYTES` atomically onto `master_raw`.
                    if !pending_to_master.is_empty() {
                        continue;
                    }
                    if user_in_open && poll_ready(user_in_raw, libc::POLLIN) {
                        in_buf.clear();
                        let _ = read_available_nonblocking(user_in_raw, &mut in_buf);
                        if !in_buf.is_empty() {
                            last_typed_at = Some(Utc::now());
                            if has_suspend_key(&in_buf) {
                                suspend_key_at = last_typed_at;
                            }
                            pending_to_master.extend(&in_buf);
                        }
                        continue;
                    }
                    // Bytes the CLI has drawn and this side has not read yet
                    // could be a screen the line must not land on: read them
                    // first, and let the next reading decide.
                    if poll_ready(master_raw, libc::POLLIN) {
                        continue;
                    }
                    let now = Utc::now();
                    if ending.is_some() {
                        continue;
                    }
                    if (now - verified.fetched_at).num_milliseconds() > SNAPSHOT_MAX_AGE_MS {
                        continue;
                    }
                    if !matches!(
                        decide_wake(
                            &verified.lifecycle,
                            verified.turn_end,
                            &tracker,
                            last_typed_at,
                            wake_in_flight.is_some() || verified.wake_in_flight_on_record,
                            verified.paused,
                            !verified.deliverable_messages.is_empty(),
                            now,
                        ),
                        WakeDecision::InjectWake
                    ) {
                        continue;
                    }
                    let written = write_once_nonblocking(master_raw, PTY_WAKE_BYTES)?;
                    if written > 0 {
                        // A short write has part of the line on the terminal:
                        // the rest goes first in the one queue to the PTY, ahead
                        // of any key pressed from here on, and the wake counts.
                        pending_to_master.extend(owed_after(PTY_WAKE_BYTES, written));
                        wakes_injected += 1;
                        wake_in_flight = Some(LocalWake {
                            injected_at: now,
                            seq: wakes_injected,
                        });
                        reports.send(
                            now,
                            PtyChannelReport::WakeInjected {
                                surface: PtyChannelSurface::TerminalWrapper,
                                messages: verified.deliverable_messages,
                            },
                        );
                    }
                }
                _ = tick.tick() => {
                    let now = Utc::now();
                    if let Some((_, since)) = ending
                        && now - since >= ENDING_GRACE
                    {
                        signal_child_group(child_pid, libc::SIGKILL);
                    }
                    // Ctrl-Z. The CLI answers the key by giving its terminal
                    // back and stopping itself, then waits to be continued.
                    // On the inner terminal that stop never takes: the CLI
                    // leads a session whose parent is outside it, and a stop
                    // from the keyboard is discarded for such a group. So the
                    // CLI would wait for good, with keys echoed and unread.
                    // The wrapper does the stopping: once the CLI has given
                    // the terminal up it stops itself, and `fg` continues it
                    // and, through the SIGCONT branch, the CLI.
                    if cli_suspended_itself(suspend_key_at, now, is_canonical(master_raw)) {
                        suspend_key_at = None;
                        // What the CLI drew on its way out (it puts the
                        // terminal's modes back) reaches the terminal first.
                        out_buf.clear();
                        if read_available_nonblocking(master_raw, &mut out_buf).is_ok()
                            && !out_buf.is_empty()
                        {
                            tracker.feed(&out_buf, now);
                            write_all_resilient(&mut user_out_file, &out_buf)?;
                        }
                        let _ = raw_guard.suspend_to_cooked();
                        // SAFETY: stopping our own process after restoring termios.
                        unsafe {
                            libc::kill(std::process::id() as i32, libc::SIGSTOP);
                        }
                    }
                    let poller = status_rx.borrow().clone();
                    if ctrl_u_sent_at.is_none()
                        && wake_in_flight.is_some_and(|wake| {
                            wake_over_on_record(
                                wake,
                                poller.wake_reports_applied,
                                poller.wake_in_flight_on_record,
                            )
                        })
                    {
                        wake_in_flight = None;
                    }

                    if let Some(sent_at) = ctrl_u_sent_at {
                        if now - sent_at >= chrono::Duration::milliseconds(200) {
                            let cleared = matches!(
                                tracker.settled_match(now),
                                Some(ScreenMatch::EmptyIdle { .. })
                            );
                            wake_in_flight = None;
                            ctrl_u_sent_at = None;
                            reports.send(
                                now,
                                PtyChannelReport::WakeTimedOut {
                                    surface: PtyChannelSurface::TerminalWrapper,
                                    cleared_to_idle: cleared,
                                },
                            );
                        }
                        continue;
                    }

                    if let Some(wake) = wake_in_flight
                        && now - wake.injected_at >= WAKE_IN_FLIGHT_TIMEOUT
                    {
                        if pending_to_master.is_empty()
                            && should_clear_timed_out_wake(
                                &tracker,
                                wake.injected_at,
                                last_typed_at,
                                now,
                            )
                            && write_once_nonblocking(master_raw, PTY_CTRL_U)? == PTY_CTRL_U.len()
                        {
                            ctrl_u_sent_at = Some(now);
                        } else if poller.wake_reports_applied < wake.seq {
                            // The daemon never took this wake's report, so it
                            // holds nothing to settle and no sender was told a
                            // wake was on its way: forget it here. A line of
                            // ours the person has since typed over reads as
                            // their draft from the next state report.
                            wake_in_flight = None;
                        } else {
                            let cleared = matches!(
                                tracker.settled_match(now),
                                Some(ScreenMatch::EmptyIdle { .. })
                            );
                            wake_in_flight = None;
                            reports.send(
                                now,
                                PtyChannelReport::WakeTimedOut {
                                    surface: PtyChannelSurface::TerminalWrapper,
                                    cleared_to_idle: cleared,
                                },
                            );
                        }
                        continue;
                    }

                    // A wake the record still holds and this wrapper does not: the
                    // record lets no other wake go while it stands, so it is
                    // settled as timed out once it has stood a wake's time.
                    if wake_in_flight.is_none() && poller.wake_in_flight_on_record {
                        let since = *orphan_wake_since.get_or_insert(now);
                        if now - since >= WAKE_IN_FLIGHT_TIMEOUT {
                            orphan_wake_since = None;
                            reports.send(
                                now,
                                PtyChannelReport::WakeTimedOut {
                                    surface: PtyChannelSurface::TerminalWrapper,
                                    cleared_to_idle: matches!(
                                        tracker.settled_match(now),
                                        Some(ScreenMatch::EmptyIdle { .. })
                                    ),
                                },
                            );
                        }
                    } else {
                        orphan_wake_since = None;
                    }

                    if poller.bound {
                        if let Some(report) = reports.clock.on_tick(
                            PtyChannelSurface::TerminalWrapper,
                            &tracker,
                            last_typed_at,
                            poller.lifecycle_allows_wake,
                            poller.paused,
                            now,
                        ) {
                            reports.send(now, report);
                        }

                        // Ask the poller for a fresh reading only when its last
                        // one said a wake would go and this side is quiet too.
                        if owes_wake_check(
                            poller.wake_ready,
                            wake_in_flight.is_some(),
                            matches!(
                                agentdocker_core::typing::decide(last_typed_at, now),
                                agentdocker_core::typing::Hold::Deliver
                            ),
                            matches!(
                                tracker.settled_match(now),
                                Some(ScreenMatch::EmptyIdle { .. })
                            ),
                        ) {
                            let _ = check_req_tx.try_send(());
                        }
                    }
                }
            }
        };

        // Drain any trailing bytes left in the PTY master buffer after child exit.
        out_buf.clear();
        if read_available_nonblocking(master_raw, &mut out_buf).is_ok() && !out_buf.is_empty() {
            let _ = write_all_resilient(&mut user_out_file, &out_buf);
        }
        drop(raw_guard);

        let _ = stop_poller_tx.send(true);
        if !poller_done {
            let _ = tokio::time::timeout(Duration::from_millis(350), &mut poller_fut).await;
        }

        Ok(match ending {
            // Ended by a signal, as a shell reports it.
            Some((signal, _)) => 128 + signal,
            None => exit_code_of(exit_status),
        })
    }

    /// How long after Ctrl-Z the CLI is given to hand its terminal back.
    const SUSPEND_KEY_WINDOW: chrono::Duration = chrono::Duration::seconds(2);

    /// Whether `keys` holds Ctrl-Z as a terminal sends it: the control byte,
    /// or its escape sequence under the kitty keyboard protocol or xterm's
    /// modifyOtherKeys, both of which the CLI switches on.
    pub(super) fn has_suspend_key(keys: &[u8]) -> bool {
        const FORMS: [&[u8]; 3] = [b"\x1a", b"\x1b[122;5u", b"\x1b[27;5;122~"];
        FORMS
            .iter()
            .any(|form| keys.windows(form.len()).any(|window| window == *form))
    }

    /// Whether the CLI has answered a Ctrl-Z by giving its terminal up: the
    /// key was pressed within [`SUSPEND_KEY_WINDOW`] and the inner terminal
    /// is back in canonical mode. Canonical mode alone is not it (the CLI
    /// also leaves raw mode to run an editor), nor is the key alone (the
    /// CLI may not suspend on it, as at its trust dialog).
    pub(super) fn cli_suspended_itself(
        suspend_key_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        inner_canonical: bool,
    ) -> bool {
        inner_canonical
            && suspend_key_at.is_some_and(|at| now >= at && now - at <= SUSPEND_KEY_WINDOW)
    }

    /// Whether the terminal behind `fd` (a PTY's master speaks for its
    /// slave) is in canonical mode.
    fn is_canonical(fd: RawFd) -> bool {
        // SAFETY: `termios` is plain data; `tcgetattr` fills it or fails.
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            libc::tcgetattr(fd, &mut termios) == 0 && termios.c_lflag & libc::ICANON != 0
        }
    }

    /// Sends `signal` to the CLI and everything it started: the CLI leads its
    /// own session on the inner terminal, so its group is its own.
    fn signal_child_group(child_pid: u32, signal: libc::c_int) {
        if let Ok(pgid) = libc::pid_t::try_from(child_pid) {
            // SAFETY: signalling our own child's process group.
            unsafe {
                libc::kill(-pgid, signal);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn daemon_poller<B: Backend>(
        backend: B,
        child_pid: u32,
        child_born: DateTime<Utc>,
        profile_dir: PathBuf,
        mut report_rx: mpsc::Receiver<(DateTime<Utc>, PtyChannelReport)>,
        mut check_req_rx: mpsc::Receiver<()>,
        verified_tx: mpsc::Sender<VerifiedWakeCheck>,
        status_tx: watch::Sender<PollerStatus>,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let me_pid = std::process::id();
        let me_born = agentdocker_host::procinfo::start_time(me_pid).unwrap_or_else(Utc::now);
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let profile = profile_dir.to_string_lossy().into_owned();

        let mut bound_agent: Option<String> = None;
        // Wake reports sent, and how many of them the daemon is known to hold:
        // answered `Ok`, or seen on its record afterwards (an answer lost to
        // the deadline can still have been applied).
        let mut wake_reports_sent: u64 = 0;
        let mut wake_reports_applied: u64 = 0;
        let mut poll_tick = tokio::time::interval(POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if *stop_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                Some((observed_at, report)) = report_rx.recv() => {
                    let injected = matches!(report, PtyChannelReport::WakeInjected { .. });
                    if injected {
                        wake_reports_sent += 1;
                    }
                    if let Some(agent_id) = bound_agent.as_ref() {
                        // A wake's start and its timeout change what the daemon
                        // tells senders and whether it lets another wake go, so
                        // they are asked again when no answer came; a state
                        // report is repeated by the next one anyway.
                        let attempts = if matches!(report, PtyChannelReport::State { .. }) {
                            1
                        } else {
                            WAKE_REPORT_ATTEMPTS
                        };
                        for _ in 0..attempts {
                            let req = Request::ReportPtyChannel {
                                agent: agent_id.clone(),
                                process_started_at: child_born,
                                observed_at,
                                report: report.clone(),
                                token: Some(token.clone()),
                            };
                            match tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(req)).await {
                                Ok(Ok(Response::Ok)) => {
                                    if injected {
                                        wake_reports_applied = wake_reports_sent;
                                        status_tx.send_modify(|status| {
                                            status.wake_reports_applied = wake_reports_applied;
                                            status.wake_in_flight_on_record = true;
                                        });
                                    }
                                    break;
                                }
                                // Refused: asking again changes nothing.
                                Ok(Ok(_)) => break,
                                // No answer, or the daemon is away.
                                Ok(Err(_)) | Err(_) => {}
                            }
                        }
                    }
                }
                Some(()) = check_req_rx.recv() => {
                    if let Some(agent_id) = bound_agent.as_ref()
                        && let Some(check) = fetch_verified_wake_check(&backend, agent_id, &token).await
                    {
                        if check.wake_in_flight_on_record {
                            wake_reports_applied = wake_reports_sent;
                        }
                        let ready = wake_ready(&check);
                        let _ = status_tx.send(PollerStatus {
                            bound: true,
                            paused: check.paused,
                            lifecycle_allows_wake: check.lifecycle.allows_wake(),
                            wake_in_flight_on_record: check.wake_in_flight_on_record,
                            wake_ready: ready,
                            wake_reports_applied,
                        });
                        if ready {
                            let _ = verified_tx.try_send(check);
                        }
                    }
                }
                _ = poll_tick.tick() => {
                    if bound_agent.is_none() {
                        if let Some(record) = find_child_record(&backend, child_pid, child_born).await
                            && let Some(session_id) = record.spec.labels.get("session_id").cloned()
                        {
                            let bind_req = Request::BindInput {
                                agent: record.id.to_string(),
                                provider: ProviderGeneration {
                                    process: ProcessIdentity {
                                        pid: child_pid,
                                        started_at: child_born,
                                    },
                                    session: session_id,
                                    profile: profile.clone(),
                                },
                                controller: ProcessIdentity {
                                    pid: me_pid,
                                    started_at: me_born,
                                },
                                token: token.clone(),
                                launch: None,
                            };
                            if let Ok(Ok(Response::InputBound { .. })) =
                                tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(bind_req)).await
                            {
                                bound_agent = Some(record.id.to_string());
                                let _ = status_tx.send(PollerStatus {
                                    bound: true,
                                    paused: false,
                                    lifecycle_allows_wake: true,
                                    wake_in_flight_on_record: false,
                                    wake_ready: false,
                                    wake_reports_applied,
                                });
                            }
                        }
                    } else if let Some(agent_id) = bound_agent.as_ref()
                        && let Some(check) = fetch_verified_wake_check(&backend, agent_id, &token).await
                    {
                        if check.wake_in_flight_on_record {
                            wake_reports_applied = wake_reports_sent;
                        }
                        // A poll that finds a wake due hands its reading to
                        // the relay as it is, fresh: no second read for it.
                        let ready = wake_ready(&check);
                        let _ = status_tx.send(PollerStatus {
                            bound: true,
                            paused: check.paused,
                            lifecycle_allows_wake: check.lifecycle.allows_wake(),
                            wake_in_flight_on_record: check.wake_in_flight_on_record,
                            wake_ready: ready,
                            wake_reports_applied,
                        });
                        if ready {
                            let _ = verified_tx.try_send(check);
                        }
                    }
                }
            }
        }

        // Flush any queued reports and unbind cleanly on exit (`F2`).
        while let Ok((observed_at, report)) = report_rx.try_recv() {
            if let Some(agent_id) = bound_agent.as_ref() {
                let req = Request::ReportPtyChannel {
                    agent: agent_id.clone(),
                    process_started_at: child_born,
                    observed_at,
                    report,
                    token: Some(token.clone()),
                };
                let _ = tokio::time::timeout(Duration::from_millis(150), backend.call(req)).await;
            }
        }
        if let Some(agent_id) = bound_agent {
            let unbind = Request::UnbindInput {
                agent: agent_id,
                token: Some(token),
                force: false,
            };
            let _ = tokio::time::timeout(Duration::from_millis(200), backend.call(unbind)).await;
        }
    }

    async fn find_child_record<B: Backend>(
        backend: &B,
        child_pid: u32,
        child_born: DateTime<Utc>,
    ) -> Option<AgentRecord> {
        let req = Request::List {
            all: false,
            project: None,
            labels: BTreeMap::new(),
        };
        let Ok(Ok(Response::Agents { agents, .. })) =
            tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(req)).await
        else {
            return None;
        };
        antigravity::record_of(&agents, child_pid, child_born).cloned()
    }

    async fn fetch_verified_wake_check<B: Backend>(
        backend: &B,
        agent_id: &str,
        token: &str,
    ) -> Option<VerifiedWakeCheck> {
        // The queue first: reading it is written down by the daemon, which
        // can be slow on a busy machine, and mail that waits goes on waiting.
        let inbox_req = Request::ProviderInbox {
            agent: agent_id.to_owned(),
            acknowledge: Vec::new(),
            token: Some(token.to_owned()),
        };
        let Ok(Ok(Response::InputBatch { messages, .. })) =
            tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(inbox_req)).await
        else {
            return None;
        };
        // Then the record, whose word on the gates is what must be fresh:
        // the reading is stamped as this read begins, so the relay's limit
        // counts the whole of it and nothing that came before.
        let fetched_at = Utc::now();
        let inspect = Request::Inspect {
            agent: agent_id.to_owned(),
        };
        let Ok(Ok(Response::Agent { agent })) =
            tokio::time::timeout(DAEMON_RPC_TIMEOUT, backend.call(inspect)).await
        else {
            return None;
        };
        let now = Utc::now();
        let blocked = agent
            .provider_availability
            .as_ref()
            .is_some_and(|avail| avail.issue.is_some());
        let (lifecycle, turn_end) = derive_hook_gates(&agent, blocked, now);
        let pty = agent
            .pty_channel
            .as_ref()
            .filter(|pty| pty.for_generation(agent.process_started_at));
        let paused = pty.is_some_and(|pty| pty.paused.is_some());
        let wake_in_flight_on_record = pty.is_some_and(|pty| pty.wake_in_flight.is_some());
        let deliverable_messages = if blocked {
            Vec::new()
        } else {
            messages
                .into_iter()
                .filter(|m| m.kind != "stale")
                .map(|m| m.id)
                .collect()
        };
        Some(VerifiedWakeCheck {
            fetched_at,
            lifecycle,
            turn_end,
            paused,
            wake_in_flight_on_record,
            deliverable_messages,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Read;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct FailingBackend {
            calls: Arc<Mutex<usize>>,
        }

        impl Backend for FailingBackend {
            async fn call(&self, _request: Request) -> Result<Response> {
                *self.calls.lock().unwrap() += 1;
                anyhow::bail!("daemon unreachable")
            }
        }

        #[test]
        fn continuously_readable_output_is_batched_and_a_full_queue_does_not_lose_the_deadline() {
            use agentdocker_core::PtyScreenObservation;
            use std::os::unix::net::UnixStream;
            let (mut writer, reader) = UnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            writer.write_all(&[b'x'; 3001]).unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            let mut reports = TerminalReports {
                tx,
                clock: PtyReportClock::default(),
            };
            let start = Utc::now();
            let mut batch = Vec::new();
            // No timer ticks. A single-byte limit stands in for OUTPUT_BATCH.
            for i in 0..=3000 {
                batch.clear();
                assert!(!read_nonblocking(reader.as_raw_fd(), &mut batch, 1).unwrap());
                assert_eq!(batch, b"x");
                let now = start + chrono::Duration::milliseconds(i * 100);
                reports.after_output(now, None);
                if i % 300 == 0 {
                    assert!(matches!(rx.try_recv(), Ok((at, PtyChannelReport::State {
                        surface: PtyChannelSurface::TerminalWrapper,
                        screen: PtyScreenObservation::Unsettled, idle_since: None, ..
                    })) if at == now));
                } else {
                    assert!(rx.try_recv().is_err());
                }
            }

            let due = start + chrono::Duration::seconds(330);
            let permit = reports.tx.clone().try_reserve_owned().unwrap();
            reports.after_output(due, None);
            drop(permit);
            reports.after_output(due, Some(due));
            assert!(matches!(rx.try_recv(), Ok((at, PtyChannelReport::State {
                typing_until: Some(until), ..
            })) if at == due && until == due + agentdocker_core::typing::QUIET));
        }

        fn termios_of(fd: RawFd) -> libc::termios {
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(fd, &mut t), 0);
                t
            }
        }

        fn spawn_pty_child(script: &str) -> (Pty, std::process::Child, u32, DateTime<Utc>) {
            let mut inner = Pty::open().unwrap();
            let _ = inner.resize(100, 28);
            let slave = inner.take_slave().unwrap();
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script])
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            unsafe {
                cmd.pre_exec(|| pty::take_controlling_terminal());
            }
            let child = cmd.spawn().unwrap();
            let pid = child.id();
            let born = agentdocker_host::procinfo::start_time(pid).unwrap_or_else(Utc::now);
            (inner, child, pid, born)
        }

        /// What a daemon answers an idle wrapped session with: its record, a
        /// binding, and a queue that holds `waiting` messages.
        #[derive(Clone)]
        struct CountingDaemon {
            record: agentdocker_core::AgentRecord,
            waiting: Vec<agentdocker_core::Envelope>,
            queue_reads: Arc<Mutex<usize>>,
            unsettled: Arc<Mutex<usize>>,
            requests: Arc<Mutex<usize>>,
        }

        impl CountingDaemon {
            fn idle(child_pid: u32, born: DateTime<Utc>) -> Self {
                let mut record = agentdocker_core::AgentRecord::new(
                    agentdocker_core::AgentSpec {
                        name: "agy-1".into(),
                        runtime: antigravity::RUNTIME.into(),
                        labels: BTreeMap::from([("session_id".to_owned(), "s-1".to_owned())]),
                        ..Default::default()
                    },
                    false,
                    born,
                );
                record.status = agentdocker_core::AgentStatus::Running;
                record.pid = Some(child_pid);
                record.process_started_at = Some(born);
                record.reported_activity = Some(agentdocker_core::wait::ActivityObservation {
                    activity: agentdocker_core::ReportedActivity::Idle,
                    observed_at: born,
                    reason: None,
                    detail: None,
                    source: None,
                    evidence: None,
                    tool: None,
                    turn_end: Some(agentdocker_core::TurnEndKind::Completed),
                });
                Self {
                    record,
                    waiting: Vec::new(),
                    queue_reads: Arc::default(),
                    unsettled: Arc::default(),
                    requests: Arc::default(),
                }
            }
        }

        impl Backend for CountingDaemon {
            async fn call(&self, request: Request) -> Result<Response> {
                *self.requests.lock().unwrap() += 1;
                Ok(match request {
                    Request::List { .. } => Response::Agents {
                        agents: vec![self.record.clone()],
                        aliases: BTreeMap::new(),
                    },
                    Request::BindInput {
                        provider,
                        controller,
                        ..
                    } => Response::InputBound {
                        agent: self.record.id.clone(),
                        binding: agentdocker_core::InputBinding {
                            provider,
                            controller,
                            controller_since: Utc::now(),
                            token_sha256: String::new(),
                            bound_at: Utc::now(),
                            controller_generations: 1,
                            uncertain: Vec::new(),
                            launch: None,
                            restart: Default::default(),
                        },
                        resumed: false,
                    },
                    Request::Inspect { .. } => Response::Agent {
                        agent: self.record.clone(),
                    },
                    Request::ReportPtyChannel {
                        report:
                            PtyChannelReport::State {
                                screen: agentdocker_core::PtyScreenObservation::Unsettled,
                                ..
                            },
                        ..
                    } => {
                        *self.unsettled.lock().unwrap() += 1;
                        Response::Ok
                    }
                    Request::ProviderInbox { .. } => {
                        *self.queue_reads.lock().unwrap() += 1;
                        Response::InputBatch {
                            agent: self.record.id.clone(),
                            messages: self.waiting.clone(),
                            uncertain: Vec::new(),
                            answers_routed: true,
                        }
                    }
                    _ => Response::Ok,
                })
            }
        }

        /// Runs the poller against `daemon` beside a relay that ticks every
        /// tenth of a second for `ticks` ticks with its composer idle and
        /// nobody typing, as an idle session's does. Returns how many
        /// readings the poller handed over for a wake.
        async fn idle_ticks(daemon: &CountingDaemon, ticks: usize) -> usize {
            let child_pid = daemon.record.pid.unwrap();
            let born = daemon.record.process_started_at.unwrap();
            let (_report_tx, report_rx) = mpsc::channel(64);
            let (check_req_tx, check_req_rx) = mpsc::channel::<()>(1);
            let (verified_tx, mut verified_rx) = mpsc::channel::<VerifiedWakeCheck>(4);
            let (status_tx, status_rx) = watch::channel(PollerStatus::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            let poller = daemon_poller(
                daemon.clone(),
                child_pid,
                born,
                PathBuf::from("profile"),
                report_rx,
                check_req_rx,
                verified_tx,
                status_tx,
                stop_rx,
            );
            let relay = async {
                let mut handed = 0;
                for _ in 0..ticks {
                    let ready = status_rx.borrow().wake_ready;
                    if owes_wake_check(ready, false, true, true) {
                        let _ = check_req_tx.try_send(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    while verified_rx.try_recv().is_ok() {
                        handed += 1;
                    }
                }
                assert!(status_rx.borrow().bound, "the poller bound the session");
                stop_tx.send(true).unwrap();
                handed
            };
            let ((), handed) = tokio::join!(poller, relay);
            handed
        }

        /// A reading is as old as its read of the record, however long the
        /// read of the queue before it took: a daemon slow to write that read
        /// down must not make every reading too old to act on.
        #[tokio::test]
        async fn a_slow_read_of_the_queue_does_not_age_the_reading() {
            #[derive(Clone)]
            struct SlowQueue(CountingDaemon);
            impl Backend for SlowQueue {
                async fn call(&self, request: Request) -> Result<Response> {
                    if matches!(request, Request::ProviderInbox { .. }) {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    self.0.call(request).await
                }
            }
            let daemon = SlowQueue(CountingDaemon::idle(4242, Utc::now()));
            let asked = Utc::now();
            let check = fetch_verified_wake_check(&daemon, "agy-1", "token")
                .await
                .expect("both reads answered");
            let age = (Utc::now() - check.fetched_at).num_milliseconds();
            assert!(
                (check.fetched_at - asked).num_milliseconds() >= 400,
                "stamped after the read of the queue"
            );
            assert!(
                age <= SNAPSHOT_MAX_AGE_MS,
                "the reading is {age} ms old as it is handed over"
            );
        }

        /// An idle session with nothing waiting costs the daemon two reads of
        /// its queue a second and no more: each read is written down there,
        /// under the lock every hook needs inside its one second.
        #[tokio::test(start_paused = true)]
        async fn an_idle_session_with_nothing_waiting_reads_its_queue_twice_a_second() {
            let daemon = CountingDaemon::idle(4242, Utc::now());
            let handed = idle_ticks(&daemon, 100).await;
            let reads = *daemon.queue_reads.lock().unwrap();
            assert!(
                (15..=21).contains(&reads),
                "ten idle seconds read the queue {reads} times"
            );
            let requests = *daemon.requests.lock().unwrap();
            assert!(requests <= 2 * reads + 4, "{requests} requests in all");
            assert_eq!(handed, 0, "nothing waits, so no reading is handed over");
        }

        /// With mail waiting behind open gates the relay does ask ahead of
        /// the poll, so the wake is not held back to the poller's pace.
        #[tokio::test(start_paused = true)]
        async fn mail_behind_open_gates_is_read_ahead_of_the_poll() {
            let mut daemon = CountingDaemon::idle(4242, Utc::now());
            daemon.waiting = vec![agentdocker_core::Envelope::new(
                "peer-1",
                agentdocker_core::Destination::Agent(daemon.record.id.clone()),
                "chat",
                serde_json::json!({"text": "hello"}),
                None,
                Utc::now(),
            )];
            let handed = idle_ticks(&daemon, 20).await;
            assert!(handed >= 4, "two seconds handed over {handed} readings");
            assert!(owes_wake_check(true, false, true, true));
            assert!(!owes_wake_check(false, false, true, true), "nothing due");
            assert!(!owes_wake_check(true, true, true, true), "a wake is out");
            assert!(
                !owes_wake_check(true, false, false, true),
                "the person types"
            );
            assert!(
                !owes_wake_check(true, false, true, false),
                "not the idle composer"
            );
            // A wake left on the record by a wrapper that is gone is refused
            // until it times out: no reading is asked for ahead of the poll
            // while it stands.
            let reading = |wake_in_flight_on_record| VerifiedWakeCheck {
                fetched_at: Utc::now(),
                lifecycle: PtyLifecycle::Idle,
                turn_end: PtyTurnEnd::Allow,
                paused: false,
                wake_in_flight_on_record,
                deliverable_messages: vec![daemon.waiting[0].id.clone()],
            };
            assert!(wake_ready(&reading(false)));
            assert!(!wake_ready(&reading(true)));
        }

        /// A wake is forgotten only on the daemon's word about that wake. A
        /// record that does not show it yet, because the daemon has not taken
        /// its report, is no word: the timeout and its clean-up must still run.
        #[test]
        fn a_wake_is_over_only_once_the_daemon_took_its_report_and_shows_it_gone() {
            let wake = LocalWake {
                injected_at: Utc::now(),
                seq: 2,
            };
            // The daemon is slow: the earlier wake's report is all it has, and
            // its record shows nothing in flight.
            assert!(!wake_over_on_record(wake, 1, false));
            // It took this wake's report and still holds it.
            assert!(!wake_over_on_record(wake, 2, true));
            // A turn acknowledged it, or it was settled.
            assert!(wake_over_on_record(wake, 2, false));
        }

        /// A child that stops itself reads as stopped, not as running and not
        /// as ended, and as ended once it has been continued and has exited.
        #[test]
        fn a_child_that_stops_itself_reads_as_stopped_then_as_ended() {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "kill -STOP $$; exit 7"])
                .spawn()
                .unwrap();
            let pid = child.id();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match child_state(pid) {
                    ChildState::Stopped => break,
                    ChildState::Running => {
                        assert!(std::time::Instant::now() < deadline, "never stopped");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    ChildState::Ended(status) => panic!("ended before stopping: {status:?}"),
                }
            }
            // SAFETY: continuing our own child.
            unsafe {
                libc::kill(pid as i32, libc::SIGCONT);
            }
            let status = loop {
                match child_state(pid) {
                    ChildState::Ended(status) => break status,
                    _ => {
                        assert!(std::time::Instant::now() < deadline, "never ended");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            };
            assert_eq!(exit_code_of(status), 7);
            // Reaped by the reading above: std has nothing left to wait for.
            let _ = child.try_wait();
        }

        /// Ctrl-Z is known in each form a terminal sends it, and the CLI is
        /// taken to have suspended only when it then gave the terminal up.
        #[test]
        fn ctrl_z_is_a_suspend_only_once_the_cli_gave_its_terminal_up() {
            assert!(has_suspend_key(b"\x1a"));
            assert!(has_suspend_key(b"ab\x1b[122;5u"));
            assert!(has_suspend_key(b"\x1b[27;5;122~x"));
            assert!(!has_suspend_key(b"z"));
            assert!(!has_suspend_key(b"\x1b[122;2u"), "Shift-Z is not it");
            assert!(!has_suspend_key(b""));

            let pressed = Utc::now();
            let soon = pressed + chrono::Duration::milliseconds(200);
            assert!(cli_suspended_itself(Some(pressed), soon, true));
            assert!(
                !cli_suspended_itself(Some(pressed), soon, false),
                "the key alone: the CLI kept its terminal"
            );
            assert!(
                !cli_suspended_itself(None, soon, true),
                "canonical mode alone: the CLI runs an editor"
            );
            assert!(
                !cli_suspended_itself(
                    Some(pressed),
                    pressed + SUSPEND_KEY_WINDOW + chrono::Duration::milliseconds(1),
                    true
                ),
                "a key long past says nothing of the terminal now"
            );
        }

        /// A short write leaves the rest of the line owed, in order; a whole
        /// write and a write past the end owe nothing.
        #[test]
        fn a_short_write_owes_the_rest_of_the_line() {
            assert_eq!(owed_after(PTY_WAKE_BYTES, 0), PTY_WAKE_BYTES);
            assert_eq!(owed_after(PTY_WAKE_BYTES, 7), &PTY_WAKE_BYTES[7..]);
            assert!(owed_after(PTY_WAKE_BYTES, PTY_WAKE_BYTES.len()).is_empty());
            assert!(owed_after(PTY_WAKE_BYTES, PTY_WAKE_BYTES.len() + 3).is_empty());
            assert_eq!(owed_after(PTY_WAKE_BYTES, 7).last(), Some(&b'\r'));
        }

        #[test]
        fn s4_suspend_and_resume_restores_cooked_then_raw_termios() {
            let mut outer = Pty::open().unwrap();
            let slave = outer.take_slave().unwrap();
            let before = termios_of(slave.as_raw_fd());
            let mut guard = SuspendableRawMode::enter(slave.as_raw_fd()).unwrap();
            let in_raw = termios_of(slave.as_raw_fd());
            assert_eq!(in_raw.c_lflag & (libc::ICANON | libc::ECHO), 0);

            guard.suspend_to_cooked().unwrap();
            let suspended = termios_of(slave.as_raw_fd());
            assert_eq!(
                suspended.c_lflag & !libc::PENDIN,
                before.c_lflag & !libc::PENDIN
            );

            guard.resume_to_raw().unwrap();
            let resumed = termios_of(slave.as_raw_fd());
            assert_eq!(resumed.c_lflag & (libc::ICANON | libc::ECHO), 0);

            drop(guard);
            let after = termios_of(slave.as_raw_fd());
            assert_eq!(
                after.c_lflag & !libc::PENDIN,
                before.c_lflag & !libc::PENDIN
            );
        }

        // The last complete picture is a real empty composer. An unfinished
        // escape after it must keep the gate shut even with mail and a
        // successful heartbeat. The child checks its entire first input line.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unsettled_heartbeat_never_types_a_wake_into_the_pty() {
            let mut outer = Pty::open().unwrap();
            let slave = outer.take_slave().unwrap();
            let guard = SuspendableRawMode::enter(slave.as_raw_fd()).unwrap();
            let mut input = NonblockingInput::open(slave.as_fd()).unwrap();
            let mut user = File::from(outer.into_master());
            let (inner, mut child, pid, born) = spawn_pty_child(
                r#"stty -opost && cat ../core/tests/fixtures/agy_1_5_21/idle_100x28.bin &&
                printf '\033[' && IFS= read -r line && test "$line" = finish"#,
            );
            let master = inner.into_master();
            set_nonblocking(master.as_raw_fd()).unwrap();
            let mut daemon = CountingDaemon::idle(pid, born);
            daemon.waiting.push(agentdocker_core::Envelope::new(
                "peer",
                agentdocker_core::Destination::Agent(daemon.record.id.clone()),
                "chat",
                serde_json::json!({"text":"hello"}),
                None,
                born,
            ));
            let relay = run_supervised_relay(
                daemon.clone(),
                &mut child,
                pid,
                born,
                PathBuf::from("profile"),
                guard,
                slave.as_raw_fd(),
                input.take_file(),
                File::options().write(true).open("/dev/null").unwrap(),
                File::from(master),
                (100, 28),
            );
            let finish = async {
                while *daemon.queue_reads.lock().unwrap() < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                user.write_all(b"finish\n").unwrap();
            };
            let (exit, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(relay, finish)
            })
            .await
            .unwrap();
            assert_eq!(exit.unwrap(), 0, "the person supplied the only input");
            assert_eq!(*daemon.unsettled.lock().unwrap(), 1);
        }

        /// A wrapper told to end passes the word to the CLI, waits for it to
        /// leave, and gives the terminal back as it found it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_terminated_wrapper_ends_the_cli_and_restores_the_terminal() {
            let mut outer = Pty::open().unwrap();
            let _ = outer.resize(100, 28);
            let outer_slave = outer.take_slave().unwrap();
            let before = termios_of(outer_slave.as_raw_fd());

            let (inner, mut child, pid, born) =
                spawn_pty_child("trap 'exit 3' TERM; printf 'RDY'; while :; do sleep 0.05; done");
            let raw_guard = SuspendableRawMode::enter(outer_slave.as_raw_fd()).unwrap();
            let mut nb_in = NonblockingInput::open(outer_slave.as_fd()).unwrap();
            let user_in = nb_in.take_file();
            let user_out = File::from(outer_slave.try_clone().unwrap());
            let master = inner.into_master();
            set_nonblocking(master.as_raw_fd()).unwrap();

            let mut host_master = File::from(outer.into_master());
            let killer = std::thread::spawn(move || {
                // `RDY` arrives through the relay, whose signal handlers are
                // in place before its first byte moves.
                let mut rdy = [0u8; 3];
                host_master.read_exact(&mut rdy).unwrap();
                // SAFETY: signalling this test's own process, which handles it.
                unsafe {
                    libc::kill(std::process::id() as i32, libc::SIGTERM);
                }
                host_master
            });

            let started = std::time::Instant::now();
            let code = run_supervised_relay(
                FailingBackend::default(),
                &mut child,
                pid,
                born,
                PathBuf::from("/tmp/profile"),
                raw_guard,
                outer_slave.as_raw_fd(),
                user_in,
                user_out,
                File::from(master),
                (100, 28),
            )
            .await
            .unwrap();
            let _keep_master_open = killer.join().unwrap();
            assert_eq!(code, 128 + libc::SIGTERM);
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "the CLI ended on the signal, not on the kill after the grace"
            );
            let after = termios_of(outer_slave.as_raw_fd());
            assert_eq!(
                after.c_lflag & !libc::PENDIN,
                before.c_lflag & !libc::PENDIN
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn s4_raw_mode_and_exit_code_propagate_and_restore_termios() {
            let mut outer = Pty::open().unwrap();
            let _ = outer.resize(100, 28);
            let outer_slave = outer.take_slave().unwrap();
            let before = termios_of(outer_slave.as_raw_fd());

            let (inner, mut child, pid, born) =
                spawn_pty_child("IFS= read -r line; printf 'GOT:%s\\n' \"$line\"; exit 42");
            let raw_guard = SuspendableRawMode::enter(outer_slave.as_raw_fd()).unwrap();
            let mut nb_in = NonblockingInput::open(outer_slave.as_fd()).unwrap();
            let user_in = nb_in.take_file();
            let user_out = File::from(outer_slave.try_clone().unwrap());
            let master = inner.into_master();
            set_nonblocking(master.as_raw_fd()).unwrap();

            let mut host_master = File::from(outer.into_master());
            let writer = std::thread::spawn(move || {
                host_master.write_all(b"hello-s4\n").unwrap();
                host_master.flush().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    match host_master.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if String::from_utf8_lossy(&buf).contains("GOT:hello-s4") {
                                break;
                            }
                        }
                        Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                        Err(e) => panic!("read outer master: {e}"),
                    }
                }
                (buf, host_master)
            });

            let code = run_supervised_relay(
                FailingBackend::default(),
                &mut child,
                pid,
                born,
                PathBuf::from("/tmp/profile"),
                raw_guard,
                outer_slave.as_raw_fd(),
                user_in,
                user_out,
                File::from(master),
                (100, 28),
            )
            .await
            .unwrap();
            assert_eq!(code, 42);
            let (output, _keep_master_open) = writer.join().unwrap();
            assert!(
                String::from_utf8_lossy(&output).contains("GOT:hello-s4"),
                "got {:?}",
                String::from_utf8_lossy(&output)
            );
            let after = termios_of(outer_slave.as_raw_fd());
            assert_eq!(
                after.c_lflag & !libc::PENDIN,
                before.c_lflag & !libc::PENDIN
            );
        }

        #[test]
        fn s4_sigwinch_forwards_window_size_to_child_pty_and_tracker() {
            let mut outer = Pty::open().unwrap();
            let outer_slave = outer.take_slave().unwrap();
            let mut inner = Pty::open().unwrap();
            let inner_slave = inner.take_slave().unwrap();
            let mut tracker = ComposerTracker::new(80, 24);

            outer.resize(112, 34).unwrap();
            let (cols, rows) = pty::window_size(outer_slave.as_raw_fd()).unwrap();
            assert_eq!((cols, rows), (112, 34));
            inner.resize(cols, rows).unwrap();
            tracker.resize(cols, rows);
            assert_eq!(pty::window_size(inner_slave.as_raw_fd()), Some((112, 34)));
            assert_eq!(tracker.size(), (112, 34));
            assert!(tracker.mid_frame(), "resize must await post-resize repaint");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn s4_large_paste_relays_cleanly_without_interleaving_or_truncation() {
            let mut outer = Pty::open().unwrap();
            let outer_slave = outer.take_slave().unwrap();
            let (inner, mut child, pid, born) =
                spawn_pty_child("stty raw -echo; printf 'RDY'; head -c 16384; exit 0");
            let raw_guard = SuspendableRawMode::enter(outer_slave.as_raw_fd()).unwrap();
            let mut nb_in = NonblockingInput::open(outer_slave.as_fd()).unwrap();
            let user_in = nb_in.take_file();
            let user_out = File::from(outer_slave.try_clone().unwrap());
            let master = inner.into_master();
            set_nonblocking(master.as_raw_fd()).unwrap();

            let payload: Vec<u8> = (0..16_384).map(|i| b'a' + (i % 26) as u8).collect();
            let expected = payload.clone();
            let mut host_master = File::from(outer.into_master());
            let io_thread = std::thread::spawn(move || {
                let mut rdy = [0u8; 3];
                host_master.read_exact(&mut rdy).unwrap();
                assert_eq!(&rdy, b"RDY");

                let mut read_clone = host_master.try_clone().unwrap();
                let reader = std::thread::spawn(move || {
                    let mut got = Vec::with_capacity(16_384);
                    let mut tmp = [0u8; 4096];
                    while got.len() < 16_384 {
                        match read_clone.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => got.extend_from_slice(&tmp[..n]),
                            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                            Err(e) => panic!("read: {e}"),
                        }
                    }
                    got
                });
                host_master.write_all(&payload).unwrap();
                host_master.flush().unwrap();
                reader.join().unwrap()
            });

            let code = run_supervised_relay(
                FailingBackend::default(),
                &mut child,
                pid,
                born,
                PathBuf::from("/tmp/profile"),
                raw_guard,
                outer_slave.as_raw_fd(),
                user_in,
                user_out,
                File::from(master),
                (100, 28),
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let echoed = io_thread.join().unwrap();
            assert_eq!(echoed, expected);
        }

        #[test]
        fn d2_200_rounds_concurrent_keystroke_preempts_wake_injection() {
            let idle_bytes = include_bytes!("../../core/tests/fixtures/agy_1_5_21/idle_100x28.bin");
            for round in 0..200 {
                let mut user_pty = Pty::open().unwrap();
                let user_slave = user_pty.take_slave().unwrap();
                let _user_raw = SuspendableRawMode::enter(user_slave.as_raw_fd()).unwrap();
                set_nonblocking(user_slave.as_raw_fd()).unwrap();

                let mut child_pty = Pty::open().unwrap();
                let child_slave = File::from(child_pty.take_slave().unwrap());
                let _child_raw = SuspendableRawMode::enter(child_slave.as_raw_fd()).unwrap();
                set_nonblocking(child_slave.as_raw_fd()).unwrap();
                set_nonblocking(child_pty.master().as_raw_fd()).unwrap();

                let start = Utc::now() - chrono::Duration::seconds(2);
                let mut tracker = ComposerTracker::new(100, 28);
                tracker.feed(idle_bytes, start);

                // User presses a single keystroke right before the wake check fires.
                let mut user_master = File::from(user_pty.into_master());
                user_master.write_all(b"k").unwrap();
                user_master.flush().unwrap();

                let mut last_typed_at = None;
                if poll_ready(user_slave.as_raw_fd(), libc::POLLIN) {
                    let mut buf = Vec::new();
                    let _ = read_available_nonblocking(user_slave.as_raw_fd(), &mut buf);
                    assert_eq!(buf, b"k", "round {round}");
                    last_typed_at = Some(Utc::now());
                    assert_eq!(
                        write_once_nonblocking(child_pty.master().as_raw_fd(), &buf).unwrap(),
                        buf.len()
                    );
                }

                let decision = decide_wake(
                    &PtyLifecycle::Idle,
                    PtyTurnEnd::Allow,
                    &tracker,
                    last_typed_at,
                    false,
                    false,
                    true,
                    Utc::now(),
                );
                assert!(
                    matches!(decision, WakeDecision::HoldForTyping { .. }),
                    "round {round}: user keystroke must preempt wake injection, got {decision:?}"
                );

                let mut received_by_child = Vec::new();
                let _ = read_available_nonblocking(child_slave.as_raw_fd(), &mut received_by_child);
                assert_eq!(
                    received_by_child, b"k",
                    "round {round}: child must see only the user's keystroke, never wake bytes"
                );
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn f6_daemon_unreachable_keeps_pty_relay_fast_and_never_injects_wake() {
            let mut outer = Pty::open().unwrap();
            let _ = outer.resize(100, 28);
            let outer_slave = outer.take_slave().unwrap();
            let (inner, mut child, pid, born) =
                spawn_pty_child("IFS= read -r line; printf 'ECHO:%s\\n' \"$line\"; exit 0");
            let raw_guard = SuspendableRawMode::enter(outer_slave.as_raw_fd()).unwrap();
            let mut nb_in = NonblockingInput::open(outer_slave.as_fd()).unwrap();
            let user_in = nb_in.take_file();
            let user_out = File::from(outer_slave.try_clone().unwrap());
            let master = inner.into_master();
            set_nonblocking(master.as_raw_fd()).unwrap();

            let mut host_master = File::from(outer.into_master());
            let start = std::time::Instant::now();
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                host_master.write_all(b"ping-f6\n").unwrap();
                host_master.flush().unwrap();
                let mut got = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    match host_master.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            got.extend_from_slice(&tmp[..n]);
                            if String::from_utf8_lossy(&got).contains("ECHO:ping-f6") {
                                break;
                            }
                        }
                        Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                        Err(e) => panic!("read: {e}"),
                    }
                }
                got
            });

            let failing = FailingBackend::default();
            let code = run_supervised_relay(
                failing.clone(),
                &mut child,
                pid,
                born,
                PathBuf::from("/tmp/profile"),
                raw_guard,
                outer_slave.as_raw_fd(),
                user_in,
                user_out,
                File::from(master),
                (100, 28),
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let text = String::from_utf8_lossy(&writer.join().unwrap()).into_owned();
            assert!(text.contains("ECHO:ping-f6"), "{text}");
            assert!(
                !text.contains("[AgentDocker wake]"),
                "must never inject wake when daemon is unreachable: {text}"
            );
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "relay must never stall on unreachable daemon"
            );
            assert!(*failing.calls.lock().unwrap() >= 1);
        }
    }
}

#[cfg(test)]
mod wrapper_env_tests {
    use super::wrapped_by_pty_channel;
    use agentdocker_host::procinfo::Process;

    fn proc(pid: u32, ppid: u32, cmd: &str) -> Process {
        Process {
            pid,
            ppid,
            argv: vec![cmd.into()],
        }
    }

    #[test]
    fn wrapped_by_pty_channel_requires_direct_live_parent() {
        let table = vec![
            proc(1, 0, "launchd"),
            proc(100, 1, "agentdocker"),
            proc(200, 100, "agy"),
            proc(300, 200, "sh"),
            proc(400, 300, "agy"),
            proc(500, 1, "agy"),
        ];
        // Direct child of live wrapper PID 100.
        assert!(wrapped_by_pty_channel(200, Some("100"), &table));
        // Nested child inheriting AGENTDOCKER_PTY_CHANNEL_WRAPPER=100 is NOT wrapped.
        assert!(!wrapped_by_pty_channel(400, Some("100"), &table));
        // Reparented agy (wrapper 999 exited and is absent from process table) is NOT wrapped.
        assert!(!wrapped_by_pty_channel(500, Some("999"), &table));
        // Wrapper 100 exists, but reparented agy's ppid is 1, not 100.
        assert!(!wrapped_by_pty_channel(500, Some("100"), &table));
        // Missing, empty, zero, malformed, or self-referencing env values fail closed.
        for bad in [None, Some(""), Some("0"), Some("abc"), Some("200")] {
            assert!(!wrapped_by_pty_channel(200, bad, &table), "{bad:?}");
        }
        // Unknown host PID fails closed.
        assert!(!wrapped_by_pty_channel(777, Some("100"), &table));
    }
}
