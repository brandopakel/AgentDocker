//! `agentdocker daemon …`: run `agentd` as a user service.
//!
//! Clients start the daemon on demand, so a service is optional; it makes
//! the daemon come back after a reboot or a crash and keeps it out of any
//! terminal's process group. launchd on macOS, systemd user units on
//! Linux, and a per-user Task Scheduler supervisor on Windows. Definition
//! generation is pure; state preparation and execution perform the mutations.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use agentdocker_core::protocol::DaemonAuthority;
use agentdocker_core::{Request, Response, paths};
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};

use crate::client::Client;
use crate::format;

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod windows;

pub(crate) mod ownership;
#[cfg(unix)]
pub(crate) mod retirement;
pub(crate) mod systemd;

pub(crate) const LABEL: &str = "dev.agentdocker.agentd";
/// How long `daemon reload` waits for a mutation that is still executing
/// before giving the refusal to the user.
const RELOAD_WAIT: Duration = Duration::from_secs(30);
pub(crate) const UNIT: &str = "agentd.service";
// Task Scheduler and a cold Windows process start need the same allowance as
// an on-demand Windows launch. Service commands disable client autostart.
const SERVICE_READY_WAIT: Duration = Duration::from_secs(if cfg!(windows) { 10 } else { 5 });

#[derive(Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Install agentd as a user service and start it.
    Install {
        /// Print the files and commands without touching anything.
        #[arg(help = "Print files and commands without changes", long_help)]
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the service and remove its definition.
    Uninstall {
        #[arg(long)]
        dry_run: bool,
    },
    /// Start the service, or the daemon itself when no service is installed.
    #[command(about = "Start the service or daemon", long_about)]
    Start,
    /// Stop the daemon, leaving sessions running unless asked to end them.
    #[cfg(unix)]
    #[command(name = "stop", about = "Stop the daemon", long_about)]
    StopOptions {
        /// End all supervised sessions before stopping the daemon.
        #[arg(long)]
        stop_agents: bool,
    },
    // The other service backend also builds in the shared parser tests.
    #[cfg(any(not(unix), test))]
    #[cfg_attr(unix, command(skip))]
    #[cfg_attr(unix, allow(dead_code))]
    Stop,
    /// Restart the daemon and keep sessions running.
    Restart,
    /// Request experimental live replacement; requires the daemon reload gate.
    /// Without AGENTDOCKER_EXPERIMENTAL_RELOAD=1 on the daemon, it is refused.
    #[command(about = "Replace the running daemon (experimental)", long_about)]
    Reload,
    /// Reclaim disk freed by pruning: SQLite `VACUUM` on the state database.
    /// Refused while sessions are live, since nothing is answered meanwhile.
    #[command(about = "Reclaim disk space after pruning", long_about)]
    Vacuum {
        /// Accept pausing live sessions for the rewrite.
        #[arg(long)]
        force: bool,
    },
    /// Show whether the service is installed and the daemon answering.
    #[command(about = "Check the service and daemon", long_about)]
    Status {
        /// Print one JSON object instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Run the daemon in the foreground, as `agentd` does; the arguments
    /// after `run` are its own (`agentdocker daemon run --help` lists them).
    #[command(about = "Run the daemon in the foreground", long_about)]
    #[command(disable_help_flag = true)]
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<std::ffi::OsString>,
    },
    /// Internal Windows login-task supervisor.
    #[cfg(windows)]
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        home: PathBuf,
        #[arg(long)]
        agentd: PathBuf,
        #[arg(long)]
        endpoint: PathBuf,
    },
}

/// What a subcommand would do: files to write and commands to run, in
/// order: write files, run commands, remove files, run `after_remove`.
/// `tolerated` commands may fail without aborting (unloading a
/// service that is not loaded, say).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub files: Vec<(PathBuf, String)>,
    pub remove: Vec<PathBuf>,
    pub commands: Vec<Cmd>,
    pub after_remove: Vec<Cmd>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Cmd {
    pub argv: Vec<String>,
    pub tolerated: bool,
}

fn cmd(argv: &[&str]) -> Cmd {
    Cmd {
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        tolerated: false,
    }
}

fn tolerated(argv: &[&str]) -> Cmd {
    Cmd {
        tolerated: true,
        ..cmd(argv)
    }
}

/// The socket an installed service is told to use: the one asked for, or
/// — when the home is too long for a socket name and the daemon would
/// pick a short directory by its environment — the path resolved here, so
/// the service manager's environment cannot send the daemon elsewhere
/// than the clients look.
fn service_socket(home: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    explicit.map(Path::to_path_buf).or_else(|| {
        (paths::socket_dir(home) != home).then(|| agentdocker_host::dirs::socket_path(home))
    })
}

fn validate_service_socket(socket: &Path) -> Result<()> {
    if !paths::fits_socket(socket) {
        bail!(
            "socket path {} is {} bytes; this OS allows {}",
            socket.display(),
            socket.as_os_str().len(),
            paths::SOCKET_PATH_MAX
        );
    }
    Ok(())
}

/// Everything the service definition needs to know.
#[derive(Debug, Clone)]
pub struct Layout {
    pub agentd: PathBuf,
    pub home: PathBuf,
    /// Only when the socket is not the default under `home`.
    pub socket: Option<PathBuf>,
    pub uid: u32,
    pub user_home: PathBuf,
}

impl Layout {
    fn client(&self) -> Client {
        Client::new(Some(
            self.socket
                .clone()
                .unwrap_or_else(|| agentdocker_host::dirs::socket_path(&self.home)),
        ))
    }

    fn discover(socket: Option<&Path>) -> Result<Self> {
        if let Some(socket) = socket {
            validate_service_socket(socket)?;
        }
        let agentd = daemon_link(
            agentdocker_host::procinfo::executable_path()
                .ok()
                .as_deref(),
            which,
        );
        let home = agentdocker_host::dirs::home();
        // Discovery is also used by status/dry-run; neither creates state.
        // Service ownership is the caller's identity, not a directory's owner.
        let uid = current_uid();
        let user_home = agentdocker_host::project::try_canonical(
            &std::env::home_dir().context("no home directory")?,
        )?;
        let home = agentdocker_host::project::try_canonical(&home)?;
        let socket = service_socket(&home, socket);
        if let Some(socket) = &socket {
            validate_service_socket(socket)?;
        }
        Ok(Self {
            agentd,
            home,
            socket,
            uid,
            user_home,
        })
    }

    fn argv(&self) -> Vec<String> {
        let mut argv = vec![
            self.agentd.to_string_lossy().into_owned(),
            "--home".to_owned(),
            self.home.to_string_lossy().into_owned(),
        ];
        if let Some(socket) = &self.socket {
            argv.push("--socket".to_owned());
            argv.push(socket.to_string_lossy().into_owned());
        }
        argv
    }

    fn log(&self) -> PathBuf {
        paths::daemon_log(&self.home)
    }

    pub fn plist_path(&self) -> PathBuf {
        self.user_home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    pub fn unit_path(&self) -> PathBuf {
        self.user_home.join(".config/systemd/user").join(UNIT)
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("gui/{}/{LABEL}", self.uid)
    }
}

/// The `agentd` a service definition names: the one beside this CLI (the
/// link packages ship), else one on `PATH`, resolved into the release it
/// belongs to with its name kept, since that name is what makes the file
/// start as the daemon. Without either, the link's place beside this CLI,
/// which `daemon install` refuses to name until it exists
/// ([`require_daemon_link`]). A definition names `agentd`, never
/// `agentdocker daemon run`, so every definition an earlier release wrote
/// and every one written now is recognized the same way.
fn daemon_link(me: Option<&Path>, path: impl Fn(&str) -> Option<PathBuf>) -> PathBuf {
    use agentdocker_host::program::{Role, resolve};
    let name = Role::Daemon.file_name();
    let beside = me.map(|me| me.with_file_name(&name));
    beside
        .clone()
        .filter(|sibling| sibling.is_file())
        .or_else(|| path(&name))
        .map(|agentd| resolve(&agentd, Role::Daemon))
        .or(beside)
        .unwrap_or_else(|| PathBuf::from(name))
}

/// A service starts `agentd`, so it needs the file: packages ship it as a
/// link to `agentdocker`; a `cargo install` makes only `agentdocker`.
fn require_daemon_link(layout: &Layout) -> Result<()> {
    if !layout.agentd.is_file() {
        bail!(
            "no agentd beside this agentdocker or on PATH ({} is missing). It is agentdocker under another name, which packages install as a link; a `cargo install` makes only agentdocker. Add it beside agentdocker with `ln -s agentdocker {}` and run this again",
            layout.agentd.display(),
            layout.agentd.display(),
        );
    }
    Ok(())
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

// ----- file contents ----------------------------------------------------

/// A launchd agent: starts at login, restarts after a crash, but not
/// after a clean exit — which is what agentd does when a daemon started
/// on demand already holds the lock.
pub fn launchd_plist(layout: &Layout) -> String {
    let args: String = layout
        .argv()
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml(a)))
        .collect();
    let log = xml(&layout.log().to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>RUST_LOG</key>
        <string>info</string>
    </dict>
</dict>
</plist>
"#
    )
}

/// A systemd user unit with the same policy.
pub fn systemd_unit(layout: &Layout) -> String {
    let exec = systemd::command(&layout.argv());
    format!(
        "[Unit]\n\
         Description=AgentDocker daemon\n\
         Documentation=https://github.com/brandopakel/AgentDocker\n\
         \n\
         [Service]\n\
         ExecStart={}\n\
         KillMode=process\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         Environment=RUST_LOG=info\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec
    )
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ----- plans -------------------------------------------------------------

pub fn install_plan(layout: &Layout, macos: bool) -> Plan {
    if macos {
        let plist = layout.plist_path();
        Plan {
            files: vec![(plist.clone(), launchd_plist(layout))],
            remove: Vec::new(),
            commands: vec![
                tolerated(&["launchctl", "bootout", &layout.target()]),
                cmd(&[
                    "launchctl",
                    "bootstrap",
                    &layout.domain(),
                    &plist.to_string_lossy(),
                ]),
                // RunAtLoad may stay pending in an on-demand-only GUI domain.
                // An explicit install must request the same immediate start
                // as `daemon start`, rather than wait for an unstarted job.
                cmd(&["launchctl", "kickstart", &layout.target()]),
            ],
            ..Plan::default()
        }
    } else {
        Plan {
            files: vec![(layout.unit_path(), systemd_unit(layout))],
            remove: Vec::new(),
            commands: vec![
                cmd(&["systemctl", "--user", "daemon-reload"]),
                cmd(&["systemctl", "--user", "enable", "--now", UNIT]),
            ],
            ..Plan::default()
        }
    }
}

pub fn uninstall_plan(layout: &Layout, macos: bool) -> Plan {
    if macos {
        Plan {
            files: Vec::new(),
            remove: vec![layout.plist_path()],
            commands: vec![tolerated(&["launchctl", "bootout", &layout.target()])],
            ..Plan::default()
        }
    } else {
        systemd_uninstall_plan(UNIT, layout.unit_path())
    }
}

/// Uninstall an already-verified owned daemon user service during `desktop uninstall --purge`.
#[cfg(not(windows))]
pub(crate) fn uninstall_for_purge(user_home: &Path, uid: u32, macos: bool) -> Result<()> {
    let layout = Layout {
        agentd: PathBuf::from("agentd"),
        home: PathBuf::new(),
        socket: None,
        user_home: user_home.to_path_buf(),
        uid,
    };
    let def_path = if macos {
        layout.plist_path()
    } else {
        layout.unit_path()
    };
    ownership::verify_existing_file(&def_path, macos, false)?;
    execute(&uninstall_plan(&layout, macos), false)
}

/// systemd needs the definition while stopping/disabling a service. Keep it
/// available if that operation fails, then reload only after removing it.
pub(crate) fn systemd_uninstall_plan(unit: &str, path: PathBuf) -> Plan {
    let missing = !path.exists();
    Plan {
        commands: vec![
            Cmd {
                argv: ["systemctl", "--user", "stop", unit]
                    .map(str::to_owned)
                    .into(),
                tolerated: missing,
            },
            Cmd {
                argv: ["systemctl", "--user", "disable", unit]
                    .map(str::to_owned)
                    .into(),
                tolerated: missing,
            },
        ],
        remove: vec![path],
        after_remove: vec![cmd(&["systemctl", "--user", "daemon-reload"])],
        ..Plan::default()
    }
}

pub fn start_plan(layout: &Layout, macos: bool) -> Plan {
    let commands = if macos {
        vec![
            tolerated(&[
                "launchctl",
                "bootstrap",
                &layout.domain(),
                &layout.plist_path().to_string_lossy(),
            ]),
            cmd(&["launchctl", "kickstart", &layout.target()]),
        ]
    } else {
        vec![cmd(&["systemctl", "--user", "start", UNIT])]
    };
    Plan {
        commands,
        ..Plan::default()
    }
}

pub fn stop_plan(layout: &Layout, macos: bool) -> Plan {
    let commands = if macos {
        vec![cmd(&["launchctl", "bootout", &layout.target()])]
    } else {
        vec![cmd(&["systemctl", "--user", "stop", UNIT])]
    };
    Plan {
        commands,
        ..Plan::default()
    }
}

/// Is the service definition on disk? Never on a platform without a
/// service manager.
fn installed(layout: &Layout, macos: bool) -> bool {
    if !SERVICE_MANAGER {
        return false;
    }
    if macos {
        layout.plist_path().is_file()
    } else {
        layout.unit_path().is_file()
    }
}

#[cfg(unix)]
/// The service's definition file, as read now: a fact apart from what the
/// manager says, since a definition removed by hand proves nothing of what
/// the manager still runs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Definition {
    Present { path: PathBuf },
    Absent { path: PathBuf },
    Unknown { path: PathBuf, error: String },
}

#[cfg(unix)]
fn definition(path: &Path) -> Definition {
    let path = path.to_owned();
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => Definition::Present { path },
        Ok(_) => Definition::Unknown {
            error: "not a file".to_owned(),
            path,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Definition::Absent { path },
        Err(error) => Definition::Unknown {
            error: error.to_string(),
            path,
        },
    }
}

#[cfg(unix)]
/// What the service manager says of the service, read within a bound.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Manager {
    /// Loaded and running; its process, where the manager names one.
    Running { pid: Option<u32> },
    /// Loaded, and the manager says it runs no process for it.
    LoadedNotRunning,
    /// The manager has no such service loaded.
    NotLoaded,
    /// The manager could not be asked, did not answer in time, or said
    /// something that cannot be read.
    Unknown { reason: String },
}

#[cfg(unix)]
/// How long a service manager is given to answer `daemon status`.
const MANAGER_WITHIN: Duration = Duration::from_secs(2);

#[cfg(unix)]
/// Read the manager's answer within [`MANAGER_WITHIN`].
fn bounded(
    program: &str,
    args: &[&str],
) -> std::result::Result<(std::process::ExitStatus, String), String> {
    let out = manager_output_within(Command::new(program).args(args), MANAGER_WITHIN)
        .map_err(|err| format!("cannot query {program}: {err}"))?;
    Ok((
        out.status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

// Mutation and observation must both finish before the daemon's preparation
// expires. A stuck manager must not strand the restart lock. Files also
// avoid waiting for an inherited pipe in a manager's descendant.
#[cfg(unix)]
fn manager_output_within(command: &mut Command, within: Duration) -> Result<std::process::Output> {
    use std::io::{Read, Seek};
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let deadline = Instant::now() + within;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                other?;
                bail!("service manager did not answer within {within:?}");
            }
        }
    };
    let read = |file: &mut std::fs::File| -> Result<Vec<u8>> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(1024 * 1024).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    Ok(std::process::Output {
        status,
        stdout: read(&mut stdout)?,
        stderr: read(&mut stderr)?,
    })
}

#[cfg(unix)]
/// `launchctl print`'s answer for a loaded service: its `state` and `pid`.
pub(crate) fn parse_launchd(text: &str) -> Manager {
    let field = |name: &str| {
        text.lines().map(str::trim).find_map(|line| {
            line.strip_prefix(name)?
                .trim_start()
                .strip_prefix('=')
                .map(str::trim)
        })
    };
    match field("state") {
        Some("running") => Manager::Running {
            pid: field("pid")
                .and_then(|pid| pid.parse().ok())
                .filter(|pid| *pid > 0),
        },
        Some(_) => Manager::LoadedNotRunning,
        None => Manager::Unknown {
            reason: "launchctl print gave no state".to_owned(),
        },
    }
}

#[cfg(unix)]
/// `systemctl --user show -p LoadState -p ActiveState -p MainPID`'s answer.
pub(crate) fn parse_systemd(text: &str) -> Manager {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
    };
    let (Some(load), Some(active)) = (field("LoadState"), field("ActiveState")) else {
        return Manager::Unknown {
            reason: "systemctl show gave no load or active state".to_owned(),
        };
    };
    if load == "not-found" {
        return Manager::NotLoaded;
    }
    match active {
        "active" | "reloading" | "activating" | "deactivating" => Manager::Running {
            pid: field("MainPID")
                .and_then(|pid| pid.parse().ok())
                .filter(|pid| *pid > 0),
        },
        "inactive" | "failed" => Manager::LoadedNotRunning,
        other => Manager::Unknown {
            reason: format!("systemctl reports the unit {other}"),
        },
    }
}

#[cfg(unix)]
fn manager(layout: &Layout, macos: bool) -> Manager {
    if macos {
        let target = layout.target();
        match bounded("launchctl", &["print", &target]) {
            Err(reason) => Manager::Unknown { reason },
            // launchctl's own word for a service it has not loaded.
            Ok((status, _)) if status.code() == Some(113) => Manager::NotLoaded,
            Ok((status, _)) if !status.success() => Manager::Unknown {
                reason: format!("launchctl print exited {status}"),
            },
            Ok((_, text)) => parse_launchd(&text),
        }
    } else {
        match bounded(
            "systemctl",
            &[
                "--user",
                "show",
                UNIT,
                "-p",
                "LoadState",
                "-p",
                "ActiveState",
                "-p",
                "MainPID",
            ],
        ) {
            Err(reason) => Manager::Unknown { reason },
            Ok((status, _)) if !status.success() => Manager::Unknown {
                reason: format!("systemctl show exited {status}"),
            },
            Ok((_, text)) => parse_systemd(&text),
        }
    }
}

#[cfg(unix)]
/// Whether the serving daemon is the service's, only where both are known:
/// the same pid, or another one, or the manager saying it runs nothing
/// while a daemon serves. Two reads moments apart: a restart between them
/// can mislead.
pub(crate) fn the_service(
    daemon_pid: Option<u32>,
    definition: &Definition,
    manager: &Manager,
) -> Option<bool> {
    let daemon_pid = daemon_pid?;
    match manager {
        Manager::Running { pid: Some(pid) } => Some(*pid == daemon_pid),
        Manager::LoadedNotRunning => Some(false),
        // No service at all: nothing to compare with.
        Manager::NotLoaded if matches!(definition, Definition::Absent { .. }) => None,
        Manager::NotLoaded => Some(false),
        Manager::Running { pid: None } | Manager::Unknown { .. } => None,
    }
}

#[cfg(not(unix))]
/// Does the service manager consider it loaded / active?
fn loaded(layout: &Layout, macos: bool) -> bool {
    if !SERVICE_MANAGER {
        return false;
    }
    let status = if macos {
        Command::new("launchctl")
            .args(["print", &layout.target()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    } else {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", UNIT])
            .status()
    };
    status.is_ok_and(|s| s.success())
}

// ----- execution ---------------------------------------------------------

pub(crate) fn execute(plan: &Plan, dry_run: bool) -> Result<()> {
    for (path, contents) in &plan.files {
        if dry_run {
            println!("# would write {}\n{contents}", path.display());
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        ownership::write_atomic(path, contents)?;
        println!("wrote {}", path.display());
    }
    execute_commands(&plan.commands, dry_run)?;
    for path in &plan.remove {
        if dry_run {
            println!("# would remove {}", path.display());
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => println!("removed {}", path.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot remove {}", path.display()));
            }
        }
    }
    execute_commands(&plan.after_remove, dry_run)
}

fn execute_commands(commands: &[Cmd], dry_run: bool) -> Result<()> {
    execute_commands_with(
        commands,
        dry_run,
        &mut |argv| {
            #[cfg(unix)]
            if matches!(argv[0].as_str(), "launchctl" | "systemctl") {
                return manager_output_within(
                    Command::new(&argv[0]).args(&argv[1..]),
                    Duration::from_secs(8),
                )
                .with_context(|| format!("cannot run {}", argv.join(" ")));
            }
            Command::new(&argv[0])
                .args(&argv[1..])
                .output()
                .with_context(|| format!("cannot run {}", argv.join(" ")))
        },
        Duration::from_secs(5),
    )
}

fn execute_commands_with(
    commands: &[Cmd],
    dry_run: bool,
    run: &mut impl FnMut(&[String]) -> Result<std::process::Output>,
    unload_wait: Duration,
) -> Result<()> {
    for Cmd { argv, tolerated } in commands {
        let line = argv.join(" ");
        if dry_run {
            println!("# would run: {line}");
            continue;
        }
        let output = run(argv)?;
        if !output.status.success() && !tolerated {
            let _ = std::io::stderr().write_all(&output.stderr);
            bail!("`{line}` failed with {}", output.status);
        }
        if argv.len() == 3 && argv[0] == "launchctl" && argv[1] == "bootout" {
            wait_for_bootout(&argv[2], run, unload_wait)?;
        }
    }
    Ok(())
}

/// `bootout` returns before launchd finishes removing a running job. A
/// premature bootstrap can fail while kickstart still succeeds against the
/// retiring job. Confirm removal before starting its replacement or deleting
/// the definition. An unknown manager failure is not evidence of removal.
fn wait_for_bootout(
    target: &str,
    run: &mut impl FnMut(&[String]) -> Result<std::process::Output>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let query = ["launchctl", "print", target].map(str::to_owned);
    loop {
        let output = run(&query)?;
        // launchctl uses 113 for a service absent from the selected domain.
        if output.status.code() == Some(113) {
            return Ok(());
        }
        if !output.status.success() {
            bail!(
                "cannot confirm launchd service {target} was removed: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "launchd service {target} was not removed within {} s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ask a daemon on this socket to exit, then wait until it is gone. Used
/// before handing the socket to the service, so the service's daemon does
/// not find the lock taken.
#[cfg(any(not(unix), test))]
async fn retire(client: &Client) -> Result<()> {
    retire_checked(client, None).await
}

async fn retire_checked(client: &Client, expected: Option<u32>) -> Result<()> {
    let Ok(Response::Pong { pid, .. }) = client.call(&Request::Ping).await else {
        return Ok(());
    };
    if expected.is_some() && pid != expected {
        bail!("a different daemon now owns the socket. Check agentdocker daemon status");
    }
    client.call(&Request::Shutdown).await?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.call(&Request::Ping).await.is_ok() {
        if Instant::now() > deadline {
            bail!("the running agentd did not exit");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("stopped the running agentd");
    Ok(())
}

async fn wait_for_daemon(client: &Client) -> Result<()> {
    let deadline = Instant::now() + SERVICE_READY_WAIT;
    loop {
        if let Ok(Response::Pong {
            version,
            uptime_secs,
            ..
        }) = client.call(&Request::Ping).await
        {
            println!("agentd {version} up {}", format::span_secs(uptime_secs));
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!(
                "agentd did not answer within {} s; see the log",
                SERVICE_READY_WAIT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Unix manager plans live here; Windows lifecycle commands are handled by
/// the Task Scheduler backend before the shared daemon-only operations.
const SERVICE_MANAGER: bool = cfg!(any(target_os = "macos", target_os = "linux"));

pub async fn run(socket: Option<PathBuf>, args: DaemonArgs) -> Result<()> {
    // `agentdocker daemon run …` becomes the daemon before the CLI parses
    // anything (see `main`); it reaches here only after the CLI's own
    // options, which are not the daemon's.
    if let DaemonCommand::Run { .. } = &args.command {
        bail!(
            "`daemon run` takes the daemon's own options, after `run` and nothing before it: agentdocker daemon run --socket <SOCKET> --home <HOME>"
        );
    }
    #[cfg(windows)]
    if let DaemonCommand::Supervise {
        home,
        agentd,
        endpoint,
    } = &args.command
    {
        return windows::supervise(home, agentd, endpoint);
    }
    let macos = cfg!(target_os = "macos");
    if !SERVICE_MANAGER
        && !cfg!(windows)
        && matches!(
            &args.command,
            DaemonCommand::Install { .. } | DaemonCommand::Uninstall { .. }
        )
    {
        bail!(
            "the daemon service is not available on this platform: run `agentd` yourself, or `agentdocker daemon start` starts one for this home and `daemon stop` asks it to exit"
        );
    }
    // Service commands always use the canonical layout socket.
    let layout = Layout::discover(socket.as_deref())?;
    if matches!(&args.command, DaemonCommand::Install { .. }) {
        require_daemon_link(&layout)?;
    }
    // Protect the separately selected daemon as well as the CLI before any
    // definition is written or an existing service is retired/replaced.
    let _registration = if matches!(&args.command, DaemonCommand::Install { dry_run: false }) {
        let data = vec![layout.home.clone(), layout.user_home.clone(), layout.log()];
        // Native Windows endpoints are pipe names, not filesystem resources.
        #[cfg(unix)]
        let data = {
            let mut data = data;
            data.extend(layout.socket.iter().cloned());
            data
        };
        agentdocker_host::installation::guard_service_references(
            &[
                layout.agentd.clone(),
                agentdocker_host::procinfo::executable_path()?,
            ],
            &data,
        )?
    } else {
        Vec::new()
    };
    let client = layout.client().with_start_timeout(None);
    if matches!(
        &args.command,
        DaemonCommand::Install { dry_run: false } | DaemonCommand::Start | DaemonCommand::Restart
    ) {
        agentdocker_host::dirs::secure_state_dir(&layout.home)?;
        // launchd opens its log before executing agentd. Precreate/protect it
        // before service installation or restart can give it any output.
        agentdocker_host::dirs::private_file(&layout.log(), true, true)?;
    }
    #[cfg(windows)]
    if windows::handle(&layout, &client, &args.command).await? {
        return Ok(());
    }
    match args.command {
        #[cfg(windows)]
        DaemonCommand::Supervise { .. } => {
            unreachable!("supervisor handled before layout discovery")
        }
        DaemonCommand::Run { .. } => unreachable!("refused before layout discovery"),
        DaemonCommand::Install { dry_run } => {
            let def_path = if macos {
                layout.plist_path()
            } else {
                layout.unit_path()
            };
            ownership::verify_existing_file(&def_path, macos, false)?;
            if dry_run {
                execute(&install_plan(&layout, macos), true)?;
            } else {
                #[cfg(unix)]
                retirement::change(&layout, macos, retirement::Operation::Install).await?;
            }
        }
        DaemonCommand::Uninstall { dry_run } => {
            let def_path = if macos {
                layout.plist_path()
            } else {
                layout.unit_path()
            };
            ownership::verify_existing_file(&def_path, macos, false)?;
            if dry_run {
                execute(&uninstall_plan(&layout, macos), true)?;
            } else {
                #[cfg(unix)]
                retirement::change(&layout, macos, retirement::Operation::Remove).await?;
            }
        }
        DaemonCommand::Start => {
            if installed(&layout, macos) {
                #[cfg(unix)]
                let _starting = client.hold_restart(&layout.home)?;
                execute(&start_plan(&layout, macos), false)?;
                wait_for_daemon(&client).await?;
            } else {
                // No service: a client with autostart starts one on demand.
                layout
                    .client()
                    .with_start_timeout(Some(Duration::from_secs(5)))
                    .call(&Request::Ping)
                    .await?;
            }
        }
        #[cfg(any(not(unix), test))]
        DaemonCommand::Stop => unreachable!("handled by the native service"),
        #[cfg(unix)]
        DaemonCommand::StopOptions { stop_agents } => {
            retirement::change(&layout, macos, retirement::Operation::Stop { stop_agents }).await?;
        }
        DaemonCommand::Restart => {
            #[cfg(unix)]
            retirement::change(&layout, macos, retirement::Operation::Restart).await?;
        }
        DaemonCommand::Vacuum { force } => {
            let response = client
                .with_start_timeout(None)
                .call(&Request::Vacuum { force })
                .await
                .context("vacuum failed")?;
            if let Response::Vacuumed {
                before_bytes,
                after_bytes,
            } = response
            {
                println!(
                    "vacuumed: {before_bytes} -> {after_bytes} bytes ({} reclaimed)",
                    before_bytes.saturating_sub(after_bytes)
                );
            }
        }
        DaemonCommand::Reload => {
            // A refused reload does not start a daemon or imply a completed
            // upgrade. `backpressure` means a mutation admitted before the
            // offer is still executing; the daemon offers again once it is
            // done, so wait for it rather than hand the user a retry.
            // Each attempt runs for as long as the daemon takes: a handover
            // in progress is not abandoned from this side, and the daemon
            // bounds it itself. What is bounded is how long this keeps
            // asking again after `backpressure`.
            let quiet = client.with_start_timeout(None);
            let deadline = Instant::now() + RELOAD_WAIT;
            let mut told = false;
            let response = loop {
                let response = quiet.call_raw(&Request::Reload).await?;
                let busy = matches!(
                    &response,
                    Response::Error {
                        code: agentdocker_core::ErrorCode::Backpressure,
                        ..
                    }
                );
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !busy || remaining.is_zero() {
                    break response;
                }
                if !told {
                    eprintln!("waiting for a request still executing before the handover");
                    told = true;
                }
                tokio::time::sleep(Duration::from_millis(500).min(remaining)).await;
            };
            // A refusal keeps its class: unavailable or busy ends as such,
            // with the daemon's details, not as something unexpected.
            crate::client::into_result(response).context("reload failed")?;
            println!("reloaded: a new agentd is serving; agents kept running");
        }
        #[cfg(unix)]
        DaemonCommand::Status { json } => status(&layout, macos, socket, json).await?,
        #[cfg(windows)]
        DaemonCommand::Status { json } => {
            if json {
                bail!("daemon status --json is not available on Windows");
            }
            let definition = if macos {
                layout.plist_path()
            } else {
                layout.unit_path()
            };
            let manager = if macos { "launchd" } else { "systemd" };
            if !SERVICE_MANAGER {
                #[cfg(not(windows))]
                println!(
                    "service   none on Windows yet (run `agentd` yourself, or `agentdocker daemon start` starts one)"
                );
            } else if installed(&layout, macos) {
                let state = if loaded(&layout, macos) {
                    "loaded"
                } else {
                    "not loaded"
                };
                println!("service   {manager}, {state} ({})", definition.display());
            } else {
                println!(
                    "service   not installed (`agentdocker daemon install` adds a {manager} user service)"
                );
            }
            let socket =
                socket.unwrap_or_else(|| agentdocker_host::dirs::socket_path(&layout.home));
            match client.call_raw(&Request::Ping).await {
                Ok(Response::Pong {
                    version,
                    uptime_secs,
                    restricted,
                    pid,
                    executable,
                    experimental,
                    judge,
                    authority,
                    ..
                }) => {
                    println!(
                        "daemon    agentd {version} up {} at {}{}",
                        format::span_secs(uptime_secs),
                        socket.display(),
                        pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
                    );
                    if let Some(executable) = executable {
                        println!("serving   {}", executable.display());
                    }
                    if let Some(authority) = authority {
                        println!("authority {}", authority_text(authority));
                    }
                    if let Some(switches) = experimental {
                        println!(
                            "switches  experimental: {} ([experimental] in {})",
                            switches.summary(),
                            layout
                                .home
                                .join(agentdocker_core::config::FILE_NAME)
                                .display()
                        );
                    }
                    if let Some(judge) = judge {
                        println!("judge     {} ([judge] in agentd.toml)", judge.summary());
                    }
                    match restricted {
                        Some(path) => println!("container {}", path.display()),
                        None => println!(
                            "container endpoint off (see the daemon log); grants are refused"
                        ),
                    }
                }
                Ok(Response::Error {
                    code: agentdocker_core::ErrorCode::StorageUnavailable,
                    message,
                    details,
                }) => {
                    for line in storage_failed_lines(&socket, &message, details.as_ref()) {
                        println!("{line}");
                    }
                }
                _ => {
                    println!(
                        "daemon    not running (clients start it on demand at {})",
                        socket.display()
                    );
                    println!(
                        "container {}",
                        paths::container_socket(&layout.home).display()
                    );
                }
            }
            println!("log       {}", layout.log().display());
        }
    }
    Ok(())
}

/// What a daemon's authority means for whoever reads `daemon status` or
/// `ping`.
pub(crate) fn authority_text(authority: DaemonAuthority) -> &'static str {
    match authority {
        DaemonAuthority::Serving => "serving",
        DaemonAuthority::Offering => {
            "offering: handing coordination to its successor; writes answer `transferring` until the offer is settled"
        }
        DaemonAuthority::Candidate => {
            "candidate: started while another daemon's handover offer was open; writes answer `transferring` until that offer is settled (see the daemon log)"
        }
        DaemonAuthority::Transferred => {
            "transferred: coordination was handed off; this process stays fenced"
        }
        DaemonAuthority::StorageFailed => {
            "storage failed: nothing is served until the daemon restarts"
        }
        DaemonAuthority::Unknown => "a word this client does not know (a newer daemon)",
    }
}

/// What `daemon status` says of a daemon that refused `ping` because its
/// storage failed: it answers, so it is not "not running". Its version and
/// pid come from the refusal's details, and a daemon older than those says
/// neither.
fn storage_failed_lines(
    socket: &Path,
    message: &str,
    details: Option<&serde_json::Value>,
) -> [String; 2] {
    let version = details.and_then(|d| d["version"].as_str());
    let pid = details.and_then(|d| d["pid"].as_u64());
    [
        format!(
            "daemon    {}answering at {}{}",
            version.map(|v| format!("agentd {v} ")).unwrap_or_default(),
            socket.display(),
            pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
        ),
        format!("authority storage failed: {message}"),
    ]
}

/// The effective user id a launchd or systemd unit is filed under. Windows
/// services use the caller's SID instead of a numeric Unix uid.
pub(crate) fn current_uid_for_service() -> u32 {
    current_uid()
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    #[cfg(windows)]
    {
        0
    }
}

/// `daemon status --json`: the service's two facts, the daemon as observed,
/// and whether it is the service's, only where both identities are known.
#[cfg(unix)]
fn status_value(
    observation: &agentdocker_host::presence::Observation,
    socket: &Path,
    service: Option<(&Definition, &Manager)>,
    manager_name: &str,
    log: &Path,
) -> serde_json::Value {
    use agentdocker_host::presence::{Answer, Endpoint, Owner};
    let owner = match &observation.owner {
        Owner::Live { pid, started_at } => {
            serde_json::json!({ "state": "live", "pid": pid, "started_at": started_at })
        }
        Owner::Gone { pid } => serde_json::json!({ "state": "gone", "pid": pid }),
        Owner::None => serde_json::json!({ "state": "none" }),
        Owner::Unknown { why } => serde_json::json!({ "state": "unknown", "why": why }),
    };
    let mut daemon = serde_json::json!({
        "reading": observation.reading().word(),
        "words": observation.words(),
        "socket": socket,
        "owner": owner,
    });
    let mut daemon_pid = None;
    match &observation.endpoint {
        Endpoint::Answered(Answer::Pong(pong)) => {
            if let Response::Pong {
                version,
                uptime_secs,
                pid,
                executable,
                authority,
                ..
            } = pong.as_ref()
            {
                daemon_pid = *pid;
                daemon["version"] = serde_json::json!(version);
                daemon["uptime_secs"] = serde_json::json!(uptime_secs);
                daemon["pid"] = serde_json::json!(pid);
                daemon["executable"] = serde_json::json!(executable);
                daemon["authority"] = serde_json::json!(authority);
            }
        }
        Endpoint::Answered(Answer::Refused {
            code,
            message,
            details,
        }) => {
            daemon["refusal"] =
                serde_json::json!({ "code": code, "message": message, "details": details });
        }
        _ => {}
    }
    let the_service =
        service.and_then(|(definition, manager)| the_service(daemon_pid, definition, manager));
    serde_json::json!({
        "service": service.map(|(definition, manager)| serde_json::json!({
            "manager": manager_name,
            "definition": definition,
            "state": manager,
        })),
        "daemon": daemon,
        "the_service": the_service,
        "log": log,
    })
}

/// `daemon status`: the service's definition and its manager's word, each a
/// fact of its own; the daemon as observed (`presence`), within a bound and
/// creating nothing; and whether the serving daemon is the service's, said
/// only where both identities are known.
#[cfg(unix)]
async fn status(layout: &Layout, macos: bool, socket: Option<PathBuf>, json: bool) -> Result<()> {
    use agentdocker_host::presence::{self, Answer, Endpoint, Reading};
    let socket = socket.unwrap_or_else(|| agentdocker_host::dirs::socket_path(&layout.home));
    let lock = paths::daemon_lock(&layout.home, &socket);
    let observation =
        presence::observe(&socket, &lock, Instant::now() + Duration::from_secs(3)).await;
    let manager_name = if macos { "launchd" } else { "systemd" };
    let service = SERVICE_MANAGER.then(|| {
        let path = if macos {
            layout.plist_path()
        } else {
            layout.unit_path()
        };
        (definition(&path), manager(layout, macos))
    });
    let pong = match &observation.endpoint {
        Endpoint::Answered(Answer::Pong(response)) => match response.as_ref() {
            Response::Pong { .. } => Some(response.as_ref()),
            _ => None,
        },
        _ => None,
    };
    let daemon_pid = match pong {
        Some(Response::Pong { pid, .. }) => *pid,
        _ => None,
    };
    let the_service = service
        .as_ref()
        .and_then(|(definition, manager)| the_service(daemon_pid, definition, manager));
    if json {
        let mut value = status_value(
            &observation,
            &socket,
            service
                .as_ref()
                .map(|(definition, manager)| (definition, manager)),
            manager_name,
            &layout.log(),
        );
        if !macos && installed(layout, macos) {
            value["kill_mode"] = serde_json::json!(retirement::kill_mode().ok());
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if !macos && installed(layout, macos) {
        println!(
            "KillMode  {}",
            retirement::kill_mode().unwrap_or_else(|_| "unknown".into())
        );
    }
    match &service {
        None => println!("service   none here"),
        Some((Definition::Absent { .. }, Manager::NotLoaded)) => println!(
            "service   not installed (`agentdocker daemon install` adds a {manager_name} user service)"
        ),
        Some((definition, manager)) => {
            let state = match manager {
                Manager::Running { pid: Some(pid) } => format!("loaded, running (pid {pid})"),
                Manager::Running { pid: None } => "loaded, running".to_owned(),
                Manager::LoadedNotRunning => "loaded, not running".to_owned(),
                Manager::NotLoaded => "not loaded".to_owned(),
                Manager::Unknown { reason } => format!("state unknown ({reason})"),
            };
            match definition {
                Definition::Present { path } => {
                    println!("service   {manager_name}, {state} ({})", path.display())
                }
                Definition::Absent { path } => println!(
                    "service   {manager_name}, {state}, with no definition at {}",
                    path.display()
                ),
                Definition::Unknown { path, error } => println!(
                    "service   {manager_name}, {state}; its definition {} cannot be read: {error}",
                    path.display()
                ),
            }
        }
    }
    match (&observation.endpoint, pong) {
        (
            _,
            Some(Response::Pong {
                starting: true,
                version,
                pid,
                ..
            }),
        ) => {
            println!(
                "daemon    agentd {version} starting at {}{} (reconnecting sessions)",
                socket.display(),
                pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
            );
        }
        (
            _,
            Some(Response::Pong {
                version,
                uptime_secs,
                restricted,
                pid,
                executable,
                experimental,
                judge,
                authority,
                ..
            }),
        ) => {
            println!(
                "daemon    agentd {version} up {} at {}{}",
                format::span_secs(*uptime_secs),
                socket.display(),
                pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
            );
            if let Some(executable) = executable {
                println!("serving   {}", executable.display());
            }
            if let Some(authority) = authority {
                println!("authority {}", authority_text(*authority));
            }
            if let Some(switches) = experimental {
                println!(
                    "switches  experimental: {} ([experimental] in {})",
                    switches.summary(),
                    layout
                        .home
                        .join(agentdocker_core::config::FILE_NAME)
                        .display()
                );
            }
            if let Some(judge) = judge {
                println!("judge     {} ([judge] in agentd.toml)", judge.summary());
            }
            match restricted {
                Some(path) => println!("container {}", path.display()),
                None => println!("container endpoint off (see the daemon log); grants are refused"),
            }
        }
        (
            Endpoint::Answered(Answer::Refused {
                code,
                message,
                details,
            }),
            _,
        ) if code == "storage_unavailable" => {
            for line in storage_failed_lines(&socket, message, details.as_ref()) {
                println!("{line}");
            }
        }
        _ => {
            if observation.reading() == Reading::Vacant {
                println!(
                    "daemon    not running (clients start it on demand at {})",
                    socket.display()
                );
            } else {
                println!("daemon    {} at {}", observation.words(), socket.display());
            }
            println!(
                "container {}",
                paths::container_socket(&layout.home).display()
            );
        }
    }
    if the_service == Some(false) {
        let service = match service.as_ref().map(|(_, manager)| manager) {
            Some(Manager::Running { pid: Some(pid) }) => format!("pid {pid}"),
            Some(Manager::NotLoaded) => "it is not loaded".to_owned(),
            _ => "it runs no process".to_owned(),
        };
        println!(
            "note      the serving daemon (pid {}) is not the {manager_name} service's ({service}); the two were read moments apart",
            daemon_pid.unwrap_or_default()
        );
    }
    println!("log       {}", layout.log().display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// launchctl's and systemd's words read as the manager's own facts; a
    /// word that cannot be read is unknown, never "not loaded".
    #[cfg(unix)]
    #[test]
    fn a_managers_answer_is_read_as_its_own_fact() {
        let launchd = "gui/501/dev.agentdocker.agentd = {\n\tactive count = 1\n\tstate = running\n\tpid = 4242\n}\n";
        assert_eq!(parse_launchd(launchd), Manager::Running { pid: Some(4242) });
        assert_eq!(
            parse_launchd("\tstate = not running\n"),
            Manager::LoadedNotRunning
        );
        assert!(matches!(parse_launchd("garbage"), Manager::Unknown { .. }));
        assert_eq!(
            parse_launchd("\tstate = running\n\tpid = nonsense\n"),
            Manager::Running { pid: None }
        );
        assert_eq!(
            parse_systemd("LoadState=loaded\nActiveState=active\nMainPID=4242\n"),
            Manager::Running { pid: Some(4242) }
        );
        assert_eq!(
            parse_systemd("LoadState=loaded\nActiveState=active\nMainPID=0\n"),
            Manager::Running { pid: None }
        );
        assert_eq!(
            parse_systemd("LoadState=loaded\nActiveState=failed\nMainPID=0\n"),
            Manager::LoadedNotRunning
        );
        assert_eq!(
            parse_systemd("LoadState=not-found\nActiveState=inactive\nMainPID=0\n"),
            Manager::NotLoaded
        );
        assert!(matches!(
            parse_systemd("MainPID=1\n"),
            Manager::Unknown { .. }
        ));
    }

    /// Whether the serving daemon is the service's is said only where both
    /// identities are known; a missing pid is unknown, never different.
    #[cfg(unix)]
    #[test]
    fn the_service_is_named_only_where_both_identities_are_known() {
        let present = Definition::Present { path: "/d".into() };
        let absent = Definition::Absent { path: "/d".into() };
        let running = |pid| Manager::Running { pid };
        let unknown = Manager::Unknown { reason: "x".into() };
        let cases = [
            (Some(7), &present, running(Some(7)), Some(true)),
            (Some(7), &present, running(Some(8)), Some(false)),
            (None, &present, running(Some(7)), None),
            (Some(7), &present, running(None), None),
            (Some(7), &present, unknown.clone(), None),
            (Some(7), &present, Manager::LoadedNotRunning, Some(false)),
            (Some(7), &present, Manager::NotLoaded, Some(false)),
            (Some(7), &absent, Manager::NotLoaded, None),
            (None, &absent, unknown, None),
        ];
        for (daemon, definition, manager, expected) in cases {
            assert_eq!(
                the_service(daemon, definition, &manager),
                expected,
                "{daemon:?} {definition:?} {manager:?}"
            );
        }
    }

    /// `daemon status --json` from an observation: the reading and its
    /// words, a refusal kept whole, and the identity only where known.
    #[cfg(unix)]
    #[test]
    fn status_json_says_what_was_observed() {
        use agentdocker_host::presence::{Answer, Endpoint, Observation, Owner};
        let socket = Path::new("/s/agentd.sock");
        let log = Path::new("/s/agentd.log");
        let vacant = Observation {
            endpoint: Endpoint::Absent,
            owner: Owner::None,
        };
        let value = status_value(&vacant, socket, None, "launchd", log);
        assert_eq!(value["daemon"]["reading"], "vacant");
        assert_eq!(value["daemon"]["owner"]["state"], "none");
        assert_eq!(value["service"], serde_json::Value::Null);
        assert_eq!(value["the_service"], serde_json::Value::Null);
        let refused = Observation {
            endpoint: Endpoint::Answered(Answer::Refused {
                code: "storage_unavailable".into(),
                message: "disk full".into(),
                details: Some(serde_json::json!({ "pid": 7 })),
            }),
            owner: Owner::Unknown {
                why: "no owner record".into(),
            },
        };
        let value = status_value(&refused, socket, None, "launchd", log);
        assert_eq!(value["daemon"]["reading"], "refusing");
        assert_eq!(value["daemon"]["refusal"]["code"], "storage_unavailable");
        assert_eq!(value["daemon"]["refusal"]["details"]["pid"], 7);
        let serving = Observation {
            endpoint: Endpoint::Answered(Answer::Pong(Box::new(Response::Pong {
                starting: false,
                version: "1".into(),
                uptime_secs: 3,
                restricted: None,
                pid: Some(7),
                executable: None,
                experimental: None,
                judge: None,
                features: Vec::new(),
                authority: None,
            }))),
            owner: Owner::None,
        };
        let definition = Definition::Present { path: "/d".into() };
        let other = Manager::Running { pid: Some(8) };
        let value = status_value(
            &serving,
            socket,
            Some((&definition, &other)),
            "launchd",
            log,
        );
        assert_eq!(value["daemon"]["pid"], 7);
        assert_eq!(value["service"]["state"]["state"], "running");
        assert_eq!(value["the_service"], false);
    }

    #[test]
    fn each_authority_is_said_in_words_and_a_storage_failure_is_not_not_running() {
        for (authority, said) in [
            (DaemonAuthority::Serving, "serving"),
            (DaemonAuthority::Offering, "offering: "),
            (DaemonAuthority::Candidate, "candidate: "),
            (
                DaemonAuthority::Transferred,
                "transferred: coordination was handed off; this process stays fenced",
            ),
            (DaemonAuthority::StorageFailed, "storage failed: "),
            (DaemonAuthority::Unknown, "a word this client does not know"),
        ] {
            assert!(authority_text(authority).starts_with(said), "{authority:?}");
        }
        assert!(authority_text(DaemonAuthority::Offering).contains("`transferring`"));
        assert!(authority_text(DaemonAuthority::Candidate).contains("`transferring`"));

        let socket = Path::new("/run/agentd.sock");
        let message =
            "storage failed (agent write: disk full); coordination disabled until daemon restart";
        let details = serde_json::json!({"authority":"storage_failed","pid":42,"version":"9.9.9"});
        assert_eq!(
            storage_failed_lines(socket, message, Some(&details)),
            [
                "daemon    agentd 9.9.9 answering at /run/agentd.sock (pid 42)".to_owned(),
                format!("authority storage failed: {message}"),
            ]
        );
        // An older daemon's refusal has no details: nothing is invented.
        assert_eq!(
            storage_failed_lines(socket, message, None)[0],
            "daemon    answering at /run/agentd.sock"
        );
    }

    #[cfg(unix)]
    fn manager_output(code: i32) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    #[test]
    #[cfg(unix)]
    fn launchd_replacement_waits_until_the_old_job_is_absent() {
        let plan = install_plan(&layout(), true);
        let mut trace = Vec::new();
        let mut queries = 0;
        execute_commands_with(
            &plan.commands,
            false,
            &mut |argv| {
                trace.push(argv[1].clone());
                if argv[1] == "print" {
                    queries += 1;
                    return Ok(manager_output(if queries == 1 { 0 } else { 113 }));
                }
                if argv[1] == "bootstrap" {
                    assert_eq!(queries, 2, "replacement must not meet the retiring job");
                }
                Ok(manager_output(0))
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            trace,
            ["bootout", "print", "print", "bootstrap", "kickstart"]
        );
    }

    #[test]
    #[cfg(unix)]
    fn launchd_unknown_removal_errors_and_timeouts_stop_the_plan() {
        for query_code in [0, 5] {
            let plan = install_plan(&layout(), true);
            let mut trace = Vec::new();
            let error = execute_commands_with(
                &plan.commands,
                false,
                &mut |argv| {
                    trace.push(argv[1].clone());
                    Ok(manager_output(if argv[1] == "print" {
                        query_code
                    } else {
                        0
                    }))
                },
                Duration::ZERO,
            )
            .unwrap_err();
            assert_eq!(trace, ["bootout", "print"]);
            assert!(
                error.to_string().contains(if query_code == 0 {
                    "was not removed"
                } else {
                    "cannot confirm"
                }),
                "{error}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn launchd_absent_uninstall_is_idempotent_but_still_verifies_absence() {
        let plan = uninstall_plan(&layout(), true);
        let mut trace = Vec::new();
        execute_commands_with(
            &plan.commands,
            false,
            &mut |argv| {
                trace.push(argv[1].clone());
                Ok(manager_output(if argv[1] == "print" { 113 } else { 3 }))
            },
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(trace, ["bootout", "print"]);
        execute_commands_with(
            &plan.commands,
            true,
            &mut |_| panic!("dry run must not query or mutate launchd"),
            Duration::ZERO,
        )
        .unwrap();
    }

    #[test]
    fn overlong_service_socket_is_rejected_before_layout_side_effects() {
        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(paths::SOCKET_PATH_MAX)));
        let error = Layout::discover(Some(&long)).unwrap_err().to_string();
        assert!(
            error.contains("bytes") && error.contains("allows"),
            "{error}"
        );
        validate_service_socket(Path::new("/tmp/agentd.sock")).unwrap();
    }

    #[tokio::test]
    async fn symlinked_long_home_clients_use_the_service_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let actual = tmp.path().join("a".repeat(100));
        std::fs::create_dir(&actual).unwrap();
        let alias = tmp.path().join("b".repeat(100));
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let home = alias.canonicalize().unwrap();
        let mut layout = layout();
        layout.home = home.clone();
        layout.socket = service_socket(&home, None);
        let socket = layout.socket.clone().unwrap();
        assert_ne!(socket, paths::socket_path(&alias));
        let parent = socket.parent().unwrap();
        agentdocker_host::dirs::ensure_private_dir(parent).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let (peer, _) = listener.accept().await.unwrap();
            let mut peer = BufReader::new(peer);
            let mut request = String::new();
            peer.read_line(&mut request).await.unwrap();
            peer.get_mut()
                .write_all(b"{\"type\":\"ok\"}\n")
                .await
                .unwrap();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            layout
                .client()
                .with_start_timeout(None)
                .call(&Request::Ping),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(result, Response::Ok));
        server.await.unwrap();
        std::fs::remove_file(&socket).unwrap();
        std::fs::remove_dir(parent).unwrap();
    }

    fn layout() -> Layout {
        Layout {
            agentd: PathBuf::from("/opt/agentdocker/bin/agentd"),
            home: PathBuf::from("/Users/me/.agentdocker"),
            socket: None,
            uid: 501,
            user_home: PathBuf::from("/Users/me"),
        }
    }

    /// A service names `agentd` (the link beside this CLI, else one on
    /// PATH) resolved into its release with its name kept, since the name
    /// is what starts the file as the daemon; and is refused, saying why,
    /// when there is none.
    #[cfg(unix)]
    #[test]
    fn a_service_names_the_daemon_link_resolved_with_its_name_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let release = root.join("release");
        std::fs::create_dir(&release).unwrap();
        let cli = release.join("agentdocker");
        std::fs::write(&cli, "one program").unwrap();
        let nowhere = |_: &str| None;
        // None yet: the link's place beside the CLI, which install refuses.
        let missing = daemon_link(Some(&cli), nowhere);
        assert_eq!(missing, release.join("agentd"));
        let mut layout = layout();
        layout.agentd = missing;
        let refusal = require_daemon_link(&layout).unwrap_err().to_string();
        assert!(refusal.contains("cargo install"), "{refusal}");
        // A hard link beside it is named as it is.
        std::fs::hard_link(&cli, release.join("agentd")).unwrap();
        assert_eq!(daemon_link(Some(&cli), nowhere), release.join("agentd"));
        // Reached through a launcher link, it resolves into the release.
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(&cli, bin.join("agentdocker")).unwrap();
        std::os::unix::fs::symlink(release.join("agentd"), bin.join("agentd")).unwrap();
        assert_eq!(
            daemon_link(Some(&bin.join("agentdocker")), nowhere),
            release.join("agentd")
        );
        // A symbolic `agentd -> agentdocker` keeps the daemon's name rather
        // than resolving to the CLI's.
        std::fs::remove_file(release.join("agentd")).unwrap();
        std::os::unix::fs::symlink("agentdocker", release.join("agentd")).unwrap();
        assert_eq!(daemon_link(Some(&cli), nowhere), release.join("agentd"));
        // Nothing beside the CLI: one on PATH, likewise resolved.
        let lone = root.join("lone");
        std::fs::create_dir(&lone).unwrap();
        let on_path = bin.join("agentd");
        assert_eq!(
            daemon_link(Some(&lone.join("agentdocker")), |_: &str| Some(
                on_path.clone()
            )),
            release.join("agentd")
        );
    }

    #[test]
    fn a_long_home_pins_the_resolved_socket_into_the_service() {
        let short = PathBuf::from("/Users/me/.agentdocker");
        assert_eq!(service_socket(&short, None), None);
        assert_eq!(
            service_socket(&short, Some(Path::new("/tmp/x.sock"))),
            Some(PathBuf::from("/tmp/x.sock"))
        );
        let long = PathBuf::from(format!("/Users/me/{}", "d".repeat(paths::SOCKET_PATH_MAX)));
        let pinned = service_socket(&long, None).expect("resolved for the service");
        assert!(paths::fits_socket(&pinned));
        assert!(pinned.ends_with("agentd.sock"));
        let mut layout = layout();
        layout.home = long;
        layout.socket = Some(pinned.clone());
        assert!(layout.argv().contains(&"--socket".to_owned()));
        assert!(launchd_plist(&layout).contains(&pinned.to_string_lossy().into_owned()));
    }

    #[test]
    fn plist_runs_agentd_with_the_home_and_restarts_only_on_failure() {
        let text = launchd_plist(&layout());
        assert!(text.contains("<string>dev.agentdocker.agentd</string>"));
        assert!(text.contains("<string>/opt/agentdocker/bin/agentd</string>\n        <string>--home</string>\n        <string>/Users/me/.agentdocker</string>"));
        assert!(text.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(text.contains("<string>/Users/me/.agentdocker/agentd.log</string>"));
        assert!(!text.contains("--socket"));

        let mut with_socket = layout();
        with_socket.socket = Some(PathBuf::from("/tmp/a&b.sock"));
        let text = launchd_plist(&with_socket);
        assert!(
            text.contains("<string>--socket</string>\n        <string>/tmp/a&amp;b.sock</string>")
        );
    }

    #[test]
    fn systemd_service_paths_remain_literal_and_cannot_add_directives() {
        let mut odd = layout();
        odd.agentd = PathBuf::from("/path %h ${HOME}/agentd");
        odd.home = PathBuf::from("/state %h ${HOME}\nRestart=no");
        let unit = systemd_unit(&odd);
        assert!(unit.contains("ExecStart=\":/path %%h ${HOME}/agentd\" --home \"/state %%h ${HOME}\\nRestart=no\"\n"), "{unit}");
        assert!(!unit.lines().any(|line| line == "Restart=no"));
    }

    #[test]
    fn unit_quotes_only_what_needs_it() {
        let text = systemd_unit(&layout());
        assert!(
            text.contains("ExecStart=:/opt/agentdocker/bin/agentd --home /Users/me/.agentdocker\n")
        );
        assert!(text.contains("KillMode=process\n"));
        assert!(text.contains("Restart=on-failure"));
        assert!(text.contains("WantedBy=default.target"));
        let mut odd = layout();
        odd.home = PathBuf::from("/home/me/my agents");
        assert!(systemd_unit(&odd).contains("--home \"/home/me/my agents\""));
    }

    #[test]
    fn plans_target_the_user_domain() {
        let plan = install_plan(&layout(), true);
        assert_eq!(
            plan.files[0].0,
            PathBuf::from("/Users/me/Library/LaunchAgents/dev.agentdocker.agentd.plist")
        );
        assert_eq!(
            plan.commands[0],
            tolerated(&["launchctl", "bootout", "gui/501/dev.agentdocker.agentd"])
        );
        assert_eq!(
            plan.commands[1].argv,
            [
                "launchctl",
                "bootstrap",
                "gui/501",
                "/Users/me/Library/LaunchAgents/dev.agentdocker.agentd.plist"
            ]
        );
        assert!(!plan.commands[1].tolerated);
        assert_eq!(
            plan.commands[2],
            cmd(&["launchctl", "kickstart", "gui/501/dev.agentdocker.agentd"])
        );
        assert_eq!(plan.commands.len(), 3);

        let plan = install_plan(&layout(), false);
        assert_eq!(
            plan.files[0].0,
            PathBuf::from("/Users/me/.config/systemd/user/agentd.service")
        );
        assert_eq!(
            plan.commands[1].argv,
            ["systemctl", "--user", "enable", "--now", "agentd.service"]
        );

        let plan = uninstall_plan(&layout(), true);
        assert_eq!(plan.remove, vec![layout().plist_path()]);
        assert!(plan.commands.iter().all(|c| c.tolerated));
        assert_eq!(
            stop_plan(&layout(), false).commands[0].argv,
            ["systemctl", "--user", "stop", "agentd.service"]
        );
    }

    #[test]
    fn dry_run_touches_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut lay = layout();
        lay.user_home = dir.path().to_path_buf();
        execute(&install_plan(&lay, true), true).unwrap();
        assert!(!lay.plist_path().exists());
    }

    #[cfg(unix)]
    fn fixture_command(script: &str, paths: &[&Path]) -> Cmd {
        let mut argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
            "fixture".into(),
        ];
        argv.extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
        Cmd {
            argv,
            tolerated: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_stops_before_removing_the_definition_and_reloads_afterwards() {
        for unit in [UNIT, crate::connector::service::UNIT] {
            let dir = tempfile::tempdir().unwrap();
            let definition = dir.path().join(unit);
            let running = dir.path().join("running");
            let reload = dir.path().join("reloaded");
            std::fs::write(&definition, "owned definition").unwrap();
            std::fs::write(&running, "running").unwrap();
            let mut plan = systemd_uninstall_plan(unit, definition.clone());
            assert!(plan.commands.iter().all(|c| !c.tolerated));
            assert_eq!(plan.commands[0].argv, ["systemctl", "--user", "stop", unit]);
            assert_eq!(
                plan.commands[1].argv,
                ["systemctl", "--user", "disable", unit]
            );
            plan.commands = vec![fixture_command(
                "test -f \"$1\" && rm \"$2\"",
                &[&definition, &running],
            )];
            plan.after_remove = vec![fixture_command(
                "test ! -e \"$1\" && test ! -e \"$2\" && touch \"$3\"",
                &[&definition, &running, &reload],
            )];
            execute(&plan, true).unwrap();
            assert!(definition.exists() && running.exists() && !reload.exists());
            execute(&plan, false).unwrap();
            assert!(!definition.exists() && !running.exists() && reload.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_service_stop_preserves_definition_and_skips_reload() {
        let dir = tempfile::tempdir().unwrap();
        let definition = dir.path().join(UNIT);
        let reload = dir.path().join("reloaded");
        std::fs::write(&definition, "owned definition").unwrap();
        let mut plan = systemd_uninstall_plan(UNIT, definition.clone());
        plan.commands[0].argv = fixture_command("exit 1", &[]).argv;
        plan.after_remove = vec![fixture_command("touch \"$1\"", &[&reload])];
        assert!(execute(&plan, false).is_err());
        assert_eq!(
            std::fs::read_to_string(definition).unwrap(),
            "owned definition"
        );
        assert!(!reload.exists());
    }
}
