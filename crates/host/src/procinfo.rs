//! Process identity beyond the pid, and the process table.
//!
//! A pid is recycled once its process exits, so "pid still exists" is not
//! proof that the agent which reported it is still running — least of all
//! after a reboot. The start time of the process is the cheap identity the
//! OS gives us; the daemon records it at registration and compares it
//! during liveness checks.
//!
//! The process table is read with one `ps` invocation, which is portable
//! across macOS and Linux and gives the full argument list, so a Claude Code
//! run as `node …/@anthropic-ai/claude-code/cli.js` is recognised as well as
//! a native `claude`. Only the working directory needs platform code.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

use chrono::{DateTime, Utc};

/// The executable loaded by this process, independent of a mutable launch link.
/// macOS `current_exe` can return the original symlink spelling. Resolving that
/// spelling after activation could select another release, so ask the kernel.
/// Spelled by the name this process was invoked as ([`crate::program`]): the
/// CLI's `agentdocker`, or the daemon's `agentd` beside it when the two are one
/// file, whichever name the kernel happens to report.
pub fn executable_path() -> std::io::Result<PathBuf> {
    Ok(crate::program::spelled_as(
        &kernel_executable_path_of(std::process::id())?,
        crate::program::invoked(),
    ))
}

/// Kernel executable identity of another live process. Combine with its birth
/// time before and after lookup to reject PID reuse. When the file is the one
/// both `agentdocker` and `agentd` name, it is spelled by the name the process
/// was invoked as (its `argv[0]`): macOS reports a hard-linked file under
/// whichever of its names was looked up last, for every process running it.
pub fn executable_path_of(pid: u32) -> std::io::Result<PathBuf> {
    let executable = kernel_executable_path_of(pid)?;
    if crate::program::file_role(&executable).is_none() {
        return Ok(executable);
    }
    let invoked = if pid == std::process::id() {
        Some(crate::program::invoked())
    } else {
        arguments(pid)
            .and_then(|argv| argv.into_iter().next())
            .map(|argv0| crate::program::Role::invoked_as(std::ffi::OsStr::new(&argv0)))
    };
    Ok(match invoked {
        Some(role) => crate::program::spelled_as(&executable, role),
        None => executable,
    })
}

/// The executable file the kernel names for `pid`, as it names it.
fn kernel_executable_path_of(pid: u32) -> std::io::Result<PathBuf> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(std::io::Error::other("invalid process ID"));
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CStr;
        use std::os::unix::ffi::OsStrExt;

        // PROC_PIDPATHINFO_MAXSIZE in the macOS SDK is 4 * MAXPATHLEN.
        let mut buffer = [0_u8; 4096];
        // SAFETY: getpid takes no arguments; proc_pidpath receives the writable
        // buffer and its exact capacity, and cannot write past it.
        let written = unsafe {
            libc::proc_pidpath(pid as i32, buffer.as_mut_ptr().cast(), buffer.len() as u32)
        };
        if written <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let path = CStr::from_bytes_until_nul(&buffer)
            .map_err(|_| std::io::Error::other("kernel executable path is not terminated"))?;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes()));
        if !path.is_absolute() {
            return Err(std::io::Error::other(
                "kernel executable path is not absolute",
            ));
        }
        Ok(path)
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe"))
    }
    #[cfg(windows)]
    {
        imp::executable_path_of(pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        if pid == std::process::id() {
            std::env::current_exe()
        } else {
            Err(std::io::Error::other(
                "external executable lookup is unsupported on this platform",
            ))
        }
    }
}

/// When the process with this pid started, if the platform can tell us.
pub fn start_time(pid: u32) -> Option<DateTime<Utc>> {
    imp::start_time(pid)
}

/// When the process with this pid started, whoever's it is: [`start_time`],
/// and on macOS, where that cannot describe another user's process (root's
/// `login` above every terminal), the kernel's process table entry, which
/// can. A process that has exited and waits to be reaped has no birth here.
/// For walking a process's parents, where a parent that cannot be read
/// would otherwise end what can be known.
pub fn start_time_of_any(pid: u32) -> Option<DateTime<Utc>> {
    #[cfg(target_os = "macos")]
    {
        start_time(pid).or_else(|| imp::kernel_start_time(pid))
    }
    #[cfg(not(target_os = "macos"))]
    {
        start_time(pid)
    }
}

/// The parent's pid and this process's own birth, as the kernel keeps them
/// for `pid`: one record read, where the platform has one (macOS, Linux),
/// so a walk up a process's parents costs a read a step rather than a whole
/// process table. On Windows the parent comes from the process table's row
/// for this pid alone, which only this user's readable processes have.
/// `None` when it cannot be read: it has ended, or is not readable.
pub fn parent_and_birth(pid: u32) -> Option<(u32, DateTime<Utc>)> {
    #[cfg(windows)]
    {
        let ppid = inspect(pid)?.ppid;
        Some((ppid, start_time(pid)?))
    }
    #[cfg(not(windows))]
    {
        imp::parent_and_birth(pid)
    }
}

/// The parent's pid and the process's short command name, read directly from
/// the kernel without spawning a subprocess (`PROC_PIDTBSDINFO` on macOS,
/// `/proc/<pid>/stat` on Linux, and the process row on Windows). `None` when
/// `pid` has exited or cannot be read.
pub fn parent_and_name(pid: u32) -> Option<(u32, String)> {
    #[cfg(windows)]
    {
        let process = inspect(pid)?;
        Some((process.ppid, process.argv.first()?.clone()))
    }
    #[cfg(not(windows))]
    {
        imp::parent_and_name(pid)
    }
}

/// Whether a process can still run. A reused PID is a different question:
/// compare its [`start_time`] with the one recorded for the run.
#[cfg(unix)]
pub fn alive(pid: u32) -> bool {
    live_pid(pid) == Some(true)
}

/// Signal zero still succeeds between exit and wait. A process in that
/// state has released its locks and cannot answer a client. Require
/// positive evidence of exit: an unreadable process might still be live.
#[cfg(unix)]
pub(crate) fn live_pid(pid: u32) -> Option<bool> {
    let raw = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    // SAFETY: signal zero performs the permission check without delivery.
    if unsafe { libc::kill(raw, 0) } != 0 {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => return Some(false),
            Some(libc::EPERM) => {}
            _ => return None,
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let exited = imp::zombie(pid);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let exited = false;
    Some(!exited)
}

#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    pid > 0 && imp::alive(pid)
}

#[cfg(not(any(unix, windows)))]
pub fn alive(_pid: u32) -> bool {
    false
}

/// End the process `pid` names, only if it is the one born at `started_at`.
/// On Unix that is `SIGTERM` (or `SIGKILL` when `force`) after the birth
/// is compared; on Windows the birth is read from the handle that is then
/// terminated, so the check and the act cannot straddle a pid recycling.
/// `NotFound` means the process is gone or the pid is another's now;
/// anything else is a refusal.
pub fn end(pid: u32, started_at: DateTime<Utc>, force: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let raw = i32::try_from(pid)
            .ok()
            .filter(|raw| *raw > 0)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid pid"))?;
        match start_time(pid) {
            Some(born) if born == started_at => {}
            Some(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the pid now belongs to a different process",
                ));
            }
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the process has already exited",
                ));
            }
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: kill only reads its scalar arguments.
        if unsafe { libc::kill(raw, signal) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, error));
        }
        Err(error)
    }
    #[cfg(windows)]
    {
        imp::end(pid, started_at, force)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, started_at, force);
        Err(std::io::Error::other("not supported on this platform"))
    }
}

/// This invocation's parent from the process table, unwrapping only a verified
/// installed bootstrap. Ordinary processes retain their actual Windows parent.
#[cfg(windows)]
pub fn parent_id() -> u32 {
    let actual = inspect(std::process::id()).map(|p| p.ppid).unwrap_or(0);
    crate::installation::windows::original_parent(actual).unwrap_or(actual)
}

/// The current working directory of another process of ours.
pub fn cwd(pid: u32) -> Option<PathBuf> {
    imp::cwd(pid)
}

/// Another process's own arguments, each whole. `ps` prints them joined by
/// spaces, so one argument with a space in it — a prompt — reads there as
/// several: a command line offered as proof of anything is read from here.
/// `None` when they cannot be read.
pub fn arguments(pid: u32) -> Option<Vec<String>> {
    #[cfg(windows)]
    {
        // The process table keeps each argument whole on Windows.
        inspect(pid).map(|process| process.argv)
    }
    #[cfg(not(windows))]
    {
        imp::arguments(pid)
    }
}

/// One row of the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub argv: Vec<String>,
}

/// What became of a process a walk up a process's parents cannot see in
/// [`processes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unseen {
    /// It has ended: the chain stops here.
    Ended,
    /// It belongs to another user (a system service on Windows): nothing
    /// above it is this user's doing.
    OtherUser,
    /// It is this user's and still runs, but could not be read.
    Unreadable,
}

/// Why `pid` is missing from [`processes`]. On Unix every user's processes
/// are listed, so a missing one has ended, or is a race with its start.
/// On Windows the table holds only this user's readable processes: a
/// parent is another user's only on a proven different owner; a token that
/// cannot be read proves nothing, and is not passed.
pub fn unseen(pid: u32) -> Unseen {
    #[cfg(windows)]
    {
        imp::unseen(pid)
    }
    #[cfg(not(windows))]
    {
        if alive(pid) {
            Unseen::Unreadable
        } else {
            Unseen::Ended
        }
    }
}

/// Every process `ps` will show us. Failure is distinct from an empty
/// successful scan, so background discovery never invents exits on an outage.
#[cfg(unix)]
pub fn processes() -> std::io::Result<Vec<Process>> {
    let output = crate::command::run(
        Path::new("/"),
        &["ps".into(), "-axo".into(), "pid=,ppid=,args=".into()],
        std::time::Duration::from_secs(3),
    )?;
    if !output.success {
        return Err(std::io::Error::other("ps process scan failed"));
    }
    Ok(parse_ps(&output.stdout))
}

/// One process, if it exists.
#[cfg(unix)]
pub fn inspect(pid: u32) -> Option<Process> {
    let output = Command::new("ps")
        .args(["-o", "pid=,ppid=,args=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    parse_ps(&String::from_utf8_lossy(&output.stdout))
        .into_iter()
        .find(|p| p.pid == pid)
}

#[cfg(unix)]
fn parse_ps(text: &str) -> Vec<Process> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let argv: Vec<String> = fields.map(str::to_owned).collect();
            // `(name)` is what ps prints for a zombie; there is nothing to adopt.
            if argv.first().is_none_or(|first| first.starts_with('(')) {
                return None;
            }
            Some(Process { pid, ppid, argv })
        })
        .collect()
}

/// The agent runtime a command line belongs to, by the executable's name
/// or — for interpreters — the package it runs. `None` for anything that is
/// not a known agent.
fn executable(argv: &[String]) -> Option<std::borrow::Cow<'_, str>> {
    let exe = basename(argv.first()?);
    #[cfg(windows)]
    {
        let normalized = exe.to_ascii_lowercase();
        Some(
            normalized
                .strip_suffix(".exe")
                .unwrap_or(&normalized)
                .to_owned()
                .into(),
        )
    }
    #[cfg(not(windows))]
    Some(exe.into())
}

fn interpreter(exe: &str) -> bool {
    matches!(exe, "node" | "bun" | "deno" | "python" | "python3")
}

pub fn runtime_of(argv: &[String]) -> Option<&'static str> {
    match executable(argv)?.as_ref() {
        "claude" => claude_runtime(&argv[1..]),
        "codex" => codex_runtime(&argv[1..]),
        "gemini" => Some("gemini-cli"),
        "antigravity" | "agy" => antigravity_runtime(argv),
        "cursor-agent" => Some("cursor"),
        "aider" => Some("aider"),
        "goose" => Some("goose"),
        "copilot" => Some("copilot"),
        "amp" => Some("amp"),
        "opencode" => Some("opencode"),
        "docker-agent" | "cagent" => docker_agent_runtime(&argv[1..]),
        exe if interpreter(exe) => {
            let script = argv.get(1)?;
            #[cfg(windows)]
            let script = script.replace('\\', "/");
            [
                ("@anthropic-ai/claude-code", "claude-code"),
                ("@openai/codex", "codex"),
                ("@google/gemini-cli", "gemini-cli"),
                ("/aider/", "aider"),
            ]
            .into_iter()
            .find(|(marker, _)| script.contains(marker))
            .and_then(|(_, runtime)| match runtime {
                "claude-code" => claude_runtime(&argv[2..]),
                "codex" => codex_runtime(&argv[2..]),
                _ => Some(runtime),
            })
        }
        _ => None,
    }
}

/// A process of a known runtime that is not a session: the daemon it
/// keeps, a background task, an API sidecar, the bridge a browser
/// extension launches. [`runtime_of`] says no to these; this says what
/// they are, so an attempt to adopt one is refused with the reason
/// instead of registered as a `custom` agent nobody will hear from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Helper {
    pub runtime: &'static str,
    /// What the process is, for the person: "Claude Code's bridge for
    /// the browser extension".
    pub role: &'static str,
}

/// The helper a command line is, when it belongs to a known runtime but
/// is not a session of it.
pub fn helper_of(argv: &[String]) -> Option<Helper> {
    let (runtime, arguments) = match executable(argv)?.as_ref() {
        "claude" => ("claude-code", &argv[1..]),
        "codex" => ("codex", &argv[1..]),
        // The desktop app's processes are not the CLI's helpers either.
        "antigravity" | "agy" if antigravity_app(argv) => return None,
        "antigravity" | "agy" => ("antigravity", &argv[1..]),
        "docker-agent" | "cagent" => {
            return docker_agent_helper(&argv[1..]).map(|role| Helper {
                runtime: "docker-agent",
                role,
            });
        }
        exe if interpreter(exe) => {
            let script = argv.get(1)?;
            #[cfg(windows)]
            let script = script.replace('\\', "/");
            if script.contains("@anthropic-ai/claude-code") {
                ("claude-code", &argv[2..])
            } else if script.contains("@openai/codex") {
                ("codex", &argv[2..])
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let role = match runtime {
        "claude-code" => claude_helper(arguments),
        "antigravity" => antigravity_helper(arguments),
        _ => codex_helper(arguments),
    }?;
    Some(Helper { runtime, role })
}

/// Known service entry points use the same executable as actual sessions.
/// Only inspect the first mode argument; a prompt can mention these strings.
/// `codex app-server` is the API sidecar a receiver or a reviewer speaks
/// to, not a session anybody could connect or message.
fn codex_helper(arguments: &[String]) -> Option<&'static str> {
    (arguments.first().map(String::as_str) == Some("app-server"))
        .then_some("Codex's app-server sidecar")
}

fn codex_runtime(arguments: &[String]) -> Option<&'static str> {
    codex_helper(arguments).is_none().then_some("codex")
}

/// The Antigravity CLI (`agy`, which runs as `antigravity`) is one
/// executable for its sessions, its servers and its housekeeping. Only
/// the first argument is read, as for Codex: a prompt can say any of
/// these words. Its Agent Client Protocol server hosts sessions for the
/// client that drives it, its remote-control daemon and its microphone
/// server serve other sessions, and the rest list or change something
/// and exit: none is a session anybody could message.
fn antigravity_helper(arguments: &[String]) -> Option<&'static str> {
    match arguments.first()?.as_str() {
        "acp" => Some("the Antigravity CLI's Agent Client Protocol server"),
        "remote-control" => Some("the Antigravity CLI's remote-control daemon"),
        "mic-serve" => Some("the Antigravity CLI's microphone server"),
        "mcp" | "plugin" | "plugins" | "models" | "agent" | "agents" | "conversations"
        | "changelog" | "update" | "install" | "help" => {
            Some("one of the Antigravity CLI's own management commands")
        }
        _ => None,
    }
}

fn antigravity_runtime(argv: &[String]) -> Option<&'static str> {
    (!antigravity_app(argv) && antigravity_helper(&argv[1..]).is_none()).then_some("antigravity")
}

/// Whether a process named like the Antigravity CLI is in fact the
/// desktop app or the editor of the same name. On macOS their executable
/// is spelled with a capital and never gets here; on Linux and Windows it
/// is `antigravity` like the CLI's, in every one of the app's processes:
/// the main one, its renderers, and the host of its integrated terminal,
/// whose children are the shells a person types in. Taking those for CLI
/// sessions would list the app as agents and refuse the person's own
/// commands as coming from inside one.
///
/// Told apart by what the app's processes have and the CLI lacks: every
/// child of an Electron program carries `--type=`; its main process is
/// started from the program's own folder, which holds its `resources`
/// beside the executable (and on macOS sits inside an application
/// bundle), or through a symbolic link to that executable; the CLI is one
/// file with nothing beside it.
fn antigravity_app(argv: &[String]) -> bool {
    if argv
        .iter()
        .skip(1)
        .any(|argument| argument.starts_with("--type="))
    {
        return true;
    }
    let Some(executable) = argv.first() else {
        return false;
    };
    // A launcher's link (a package's `/usr/local/bin/antigravity`) has
    // nothing of the app beside it: what it points at does. A bare name
    // or a relative path says nothing more than itself.
    let path = Path::new(executable);
    let resolved = if path.is_absolute() {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    if [path, resolved.as_path()].iter().any(|path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .contains(".app/Contents/")
    }) {
        return true;
    }
    resolved
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .is_some_and(|folder| folder.join("resources").is_dir())
}

/// Docker Agent's global flags that take a value as the next word, as its
/// root command declares them, and the Docker CLI's own global options
/// that take one (`cli/flags/options.go`), which the CLI passes on in
/// front of a plugin's arguments (`PluginRunCommand` forwards its whole
/// argv): `docker --context desktop-linux agent run x.yaml` runs the
/// plugin binary as `docker-agent --context desktop-linux agent run
/// x.yaml`. A `--flag=value` form is one word and needs no skipping.
const DOCKER_AGENT_VALUE_FLAGS: &[&str] = &[
    "--log-file",
    "--cache-dir",
    "--config-dir",
    "--data-dir",
    "--config",
    "--context",
    "-c",
    "--host",
    "-H",
    "--log-level",
    "-l",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

/// Flags under which Docker Agent prints and exits rather than running:
/// cobra's help flag, and the version flag. Its flag parser (pflag) takes
/// them anywhere among the arguments, after the agent file too, up to a
/// `--`.
const DOCKER_AGENT_EXIT_FLAGS: &[&str] = &["--help", "-h", "--version"];

/// Docker Agent's subcommand: the first word that is neither a flag nor a
/// global flag's value, past the `agent` the Docker CLI puts in front of a
/// plugin's arguments (`docker agent run x.yaml` runs the plugin binary as
/// `docker-agent agent run x.yaml`). `None` with `exits` false is the
/// default invocation, which Docker Agent's root command dispatches to
/// `run` (a bare `docker-agent`, or `docker agent`, runs the project's
/// agent file); with `exits` true a help or version flag, as an argument
/// of its own before any `--`, ends it at once. A prompt that says
/// `--help` inside one argument is the prompt's.
struct DockerAgentMode<'a> {
    mode: Option<&'a str>,
    exits: bool,
}

fn docker_agent_mode(arguments: &[String]) -> DockerAgentMode<'_> {
    let mut words = Vec::new();
    let mut exits = false;
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(word) = arguments.next() {
        if word == "--" {
            // Every word past it is the run's own: a file, a message.
            break;
        }
        if DOCKER_AGENT_VALUE_FLAGS.contains(&word) {
            arguments.next();
        } else if DOCKER_AGENT_EXIT_FLAGS.contains(&word) {
            exits = true;
        } else if !word.starts_with('-') && words.len() < 2 {
            // The mode, with the `agent` the plugin form has in front.
            words.push(word);
        }
    }
    let mode = match words.first() {
        Some(&"agent") => words.get(1).copied(),
        other => other.copied(),
    };
    DockerAgentMode { mode, exits }
}

/// A Docker Agent session is a `run` (the agent loop, in its terminal UI
/// or headless), which the default invocation also is, or a `new` (the
/// agent that writes an agent's YAML). Everything else serves agents to
/// other clients, supervises runs of its own, or ends at once (`version`,
/// `help`, `share`, `doctor`, the plugin metadata handshake, a help flag).
fn docker_agent_runtime(arguments: &[String]) -> Option<&'static str> {
    let found = docker_agent_mode(arguments);
    (!found.exits && matches!(found.mode, None | Some("run" | "new"))).then_some("docker-agent")
}

/// `serve` hosts agents for other clients (its API, MCP, A2A or ACP
/// servers); `board` keeps a card's runs alive, each a `run` of its own
/// that discovery finds by itself. Neither is a session anybody could
/// message.
fn docker_agent_helper(arguments: &[String]) -> Option<&'static str> {
    let found = docker_agent_mode(arguments);
    if found.exits {
        return None;
    }
    match found.mode? {
        "serve" => {
            Some("Docker Agent serving agents to other clients (its API, MCP, A2A or ACP server)")
        }
        "board" => {
            Some("Docker Agent's board, which starts each card as its own `docker agent run`")
        }
        _ => None,
    }
}

/// Codex's detached app-server (`codex app-server … --managed-daemon`, 0.160
/// and later): the process a Codex terminal session runs its MCP servers
/// under. It is never the session. An MCP server whose parent it is serves
/// whichever conversations call it, so it must neither register this process
/// as an agent nor be taken for the session above it.
pub fn detached_codex_app_server(argv: &[String]) -> bool {
    is_codex_binary(argv)
        && argv.iter().any(|v| v == "app-server")
        && argv.iter().any(|v| v == "--managed-daemon")
}

/// Whether the process is Codex's own binary in any role, sidecar
/// included: what the supervised bridge attributes its app-server by.
pub fn is_codex_binary(argv: &[String]) -> bool {
    match executable(argv).as_deref() {
        Some("codex") => true,
        Some(exe) if interpreter(exe) => argv
            .get(1)
            .is_some_and(|script| script.contains("@openai/codex")),
        _ => false,
    }
}

/// `--chrome-native-host` is what the browser launches through native
/// messaging so the extension can reach Claude Code: the bridge for a
/// terminal session that drives the browser, not a session and not the
/// agent working in the browser's side panel, which has no process here.
///
/// Claude Code also runs a session in two processes: a `bg-spare` that
/// holds the model — it registers itself through its own hooks and MCP
/// server once a terminal takes it, so discovery has nothing to add and
/// `adopt` nothing to make of it — and the `attach` (later retitled
/// `agents`) terminal in front of it, which is that session's screen,
/// not a second session; adopting it would make one session two agents.
fn claude_helper(arguments: &[String]) -> Option<&'static str> {
    let mode = arguments.first()?;
    if mode.starts_with("bg-") {
        Some(
            "a Claude Code background session process, which registers itself through its own adapters",
        )
    } else {
        match mode.as_str() {
            "daemon" => Some("Claude Code's background daemon"),
            "--chrome-native-host" => Some("Claude Code's bridge for the browser extension"),
            "attach" | "agents" => {
                Some("the terminal attached to a background Claude Code session, not the session")
            }
            _ => None,
        }
    }
}

fn claude_runtime(arguments: &[String]) -> Option<&'static str> {
    claude_helper(arguments).is_none().then_some("claude-code")
}

/// Whether an interpreter's script is Claude Code's, on Windows too, where
/// the path is written with backslashes.
fn claude_script(script: &str) -> bool {
    #[cfg(windows)]
    let script = script.replace('\\', "/");
    script.contains("@anthropic-ai/claude-code")
}

/// The runtime whose session a process *is*, for telling who is calling:
/// [`runtime_of`], and also Claude Code's `bg-spare`, the process that
/// holds a background session's model and runs its tools. Discovery leaves
/// it alone because it registers itself; a command run from one of its
/// tools belongs to that registered session all the same.
pub fn session_runtime_of(argv: &[String]) -> Option<&'static str> {
    runtime_of(argv).or_else(|| {
        let spare = match executable(argv)?.as_ref() {
            "claude" => argv.get(1),
            exe if interpreter(exe) && argv.get(1).is_some_and(|script| claude_script(script)) => {
                argv.get(2)
            }
            _ => None,
        }?;
        (spare == "bg-spare").then_some("claude-code")
    })
}

/// What a resumable runtime's command line asks for by way of an earlier
/// session (declared per runtime in [`agentdocker_core::runtime::ResumeSyntax`]).
/// A request is a claim about what the process *asked* for; which session
/// actually runs is only known once its hooks or plugin say so — this is never
/// an identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeRequest {
    /// The session id the command line named, when it named one.
    pub session: Option<String>,
}

/// The resume request on a known runtime session's command line, or `None` for
/// a fresh session, a helper process, or a runtime with no resume syntax.
pub fn resume_request(argv: &[String]) -> Option<ResumeRequest> {
    let runtime = runtime_of(argv)?;
    let syntax = agentdocker_core::runtime::spec(runtime)?.resume?;
    let script = executable(argv).as_deref().is_some_and(interpreter);
    let args = argv.get(if script { 2 } else { 1 }..)?;
    parse_resume_request(args, syntax)
}

fn parse_resume_request(
    args: &[String],
    syntax: agentdocker_core::runtime::ResumeSyntax,
) -> Option<ResumeRequest> {
    use agentdocker_core::runtime::ResumeSyntax;
    match syntax {
        ResumeSyntax::Flags {
            session_flags,
            continue_flags,
            fork_flags,
            value_flags,
        } => parse_resume_flags(args, session_flags, continue_flags, fork_flags, value_flags),
        ResumeSyntax::Subcommand {
            name,
            last_flags,
            value_flags,
            bool_flags,
            strict,
        } => parse_resume_subcommand(args, name, last_flags, value_flags, bool_flags, strict),
    }
}

fn parse_resume_flags(
    args: &[String],
    session_flags: &[&str],
    continue_flags: &[&str],
    fork_flags: &[&str],
    value_flags: &[&str],
) -> Option<ResumeRequest> {
    let mut words = args.iter().map(String::as_str).peekable();
    let mut found: Option<ResumeRequest> = None;
    let mut forked = false;
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if fork_flags.contains(&word) {
            forked = true;
            continue;
        }
        if continue_flags.contains(&word) {
            found.get_or_insert(ResumeRequest { session: None });
            continue;
        }
        if session_flags.contains(&word) {
            let session = words
                .peek()
                .filter(|next| !next.starts_with('-') && !next.is_empty())
                .map(|next| (*next).to_owned());
            if session.is_some() {
                words.next();
            }
            found.get_or_insert(ResumeRequest { session });
            continue;
        }
        if let Some((flag, value)) = word.split_once('=') {
            if continue_flags.contains(&flag) {
                found.get_or_insert(ResumeRequest { session: None });
            } else if session_flags.contains(&flag) {
                found.get_or_insert(ResumeRequest {
                    session: (!value.is_empty()).then(|| value.to_owned()),
                });
            }
            continue;
        }
        if value_flags.contains(&word) {
            words.next();
        }
    }
    if forked { None } else { found }
}

fn parse_resume_subcommand(
    args: &[String],
    name: &str,
    last_flags: &[&str],
    value_flags: &[&str],
    bool_flags: &[&str],
    strict: bool,
) -> Option<ResumeRequest> {
    let mut words = args.iter().map(String::as_str);
    let mut resumed = false;
    while let Some(word) = words.next() {
        if word == "--" {
            return resumed.then_some(ResumeRequest { session: None });
        }
        if word.starts_with('-') && word.len() > 1 {
            let (flag, inline) = match word.split_once('=') {
                Some((flag, _)) => (flag, true),
                None => (word, false),
            };
            if resumed && last_flags.contains(&flag) && !inline {
                return Some(ResumeRequest { session: None });
            }
            if value_flags.contains(&flag) {
                if !inline && words.next().is_none() {
                    return resumed.then_some(ResumeRequest { session: None });
                }
                continue;
            }
            if bool_flags.contains(&flag) && !inline {
                continue;
            }
            if strict {
                return None;
            }
            continue;
        }
        if !resumed {
            if word != name {
                return None;
            }
            resumed = true;
            continue;
        }
        // The first word after the subcommand that is not an option is its session.
        return Some(ResumeRequest {
            session: (!word.is_empty()).then(|| word.to_owned()),
        });
    }
    resumed.then_some(ResumeRequest { session: None })
}

/// Whether a Codex command line resumed exactly `thread`:
/// `codex [options] resume [options] <thread> [prompt] [options]`. Codex 0.162
/// and later run a terminal session's hooks and MCP servers in one shared
/// app-server, not under the terminal, so this is how a hook that names its
/// thread finds the terminal it belongs to. Like [`resume_request`], a claim
/// about what the process asked for, which the hook carrying that thread
/// confirms; read it from [`arguments`], whose words are whole. Only the
/// options declared on Codex's [`agentdocker_core::runtime::ResumeSyntax`] are
/// accepted: any other shape (`--last`, an `--image` list, an option it does
/// not have) is not taken for a named resume.
pub fn codex_resumes(argv: &[String], thread: &str) -> bool {
    if thread.is_empty() || !is_codex_binary(argv) {
        return false;
    }
    let Some(syntax) = agentdocker_core::runtime::spec("codex").and_then(|spec| spec.resume) else {
        return false;
    };
    let script = executable(argv).as_deref().is_some_and(interpreter);
    let Some(args) = argv.get(if script { 2 } else { 1 }..) else {
        return false;
    };
    parse_resume_request(args, syntax)
        .and_then(|request| request.session)
        .as_deref()
        == Some(thread)
}

/// Codex's interpreter launcher starts a native child and then waits for it. Only
/// that child is a session. Do not apply a generic parent/child rule: agents
/// can launch other agents, and those must remain independently discoverable.
pub fn codex_launchers(table: &[Process]) -> std::collections::BTreeSet<u32> {
    let parents: std::collections::BTreeSet<_> = table
        .iter()
        .filter(|p| {
            executable(&p.argv).as_deref() == Some("codex") && runtime_of(&p.argv) == Some("codex")
        })
        .map(|p| p.ppid)
        .collect();
    table
        .iter()
        .filter(|p| {
            parents.contains(&p.pid)
                && executable(&p.argv).as_deref().is_some_and(interpreter)
                && runtime_of(&p.argv) == Some("codex")
        })
        .map(|p| p.pid)
        .collect()
}

#[cfg(windows)]
pub fn processes() -> std::io::Result<Vec<Process>> {
    imp::processes()
}

#[cfg(windows)]
pub fn inspect(pid: u32) -> Option<Process> {
    imp::inspect(pid)
}

#[cfg(windows)]
#[path = "procinfo/windows.rs"]
mod imp;

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use chrono::{DateTime, Utc};

    /// `KERN_PROCARGS2`: the argument count, the executable's path and its
    /// padding, then each argument ending in a NUL.
    pub fn arguments(pid: u32) -> Option<Vec<String>> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        // SAFETY: a null buffer asks only for the size it would take.
        let asked = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if asked != 0 || size < 4 {
            return None;
        }
        let mut buffer = vec![0u8; size];
        // SAFETY: the buffer holds `size` bytes, as the kernel is told.
        let read = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast::<libc::c_void>(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            return None;
        }
        buffer.truncate(size);
        let count = usize::try_from(i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?)).ok()?;
        let rest = &buffer[4..];
        let mut at = rest.iter().position(|b| *b == 0)?;
        while rest.get(at) == Some(&0) {
            at += 1;
        }
        let arguments: Vec<String> = rest
            .get(at..)?
            .split(|b| *b == 0)
            .take(count)
            .map(|argument| String::from_utf8_lossy(argument).into_owned())
            .collect();
        (arguments.len() == count).then_some(arguments)
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let pid = i32::try_from(pid).ok()?;
        // SAFETY: proc_vnodepathinfo is plain old data, so all-zero is valid.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = i32::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
        // SAFETY: the buffer is a correctly sized proc_vnodepathinfo and
        // `size` is its length, so the kernel writes within bounds.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: the kernel NUL-terminates vip_path within its buffer.
        // libc declares the 1024-byte path as a nested array; view it flat.
        let path =
            unsafe { CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast::<libc::c_char>()) };
        if path.to_bytes().is_empty() {
            return None;
        }
        Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    pub fn start_time(pid: u32) -> Option<DateTime<Utc>> {
        birth(&bsdinfo(pid)?)
    }

    pub fn parent_and_birth(pid: u32) -> Option<(u32, DateTime<Utc>)> {
        let info = bsdinfo(pid)?;
        Some((info.pbi_ppid, birth(&info)?))
    }

    pub fn parent_and_name(pid: u32) -> Option<(u32, String)> {
        let info = bsdinfo(pid)?;
        let name = c_name(&info.pbi_name)
            .filter(|name| !name.is_empty())
            .or_else(|| c_name(&info.pbi_comm))
            .filter(|name| !name.is_empty())?;
        Some((info.pbi_ppid, name))
    }

    fn c_name(raw: &[libc::c_char]) -> Option<String> {
        // SAFETY: `raw` is a valid slice of `c_char` (same size and alignment as `u8`).
        let bytes = unsafe { std::slice::from_raw_parts(raw.as_ptr().cast::<u8>(), raw.len()) };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
        let pid = i32::try_from(pid).ok()?;
        // SAFETY: proc_bsdinfo is plain old data, so all-zero is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: the buffer is a correctly sized proc_bsdinfo and `size`
        // is its length, so the kernel writes within bounds.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        (written == size).then_some(info)
    }

    fn birth(info: &libc::proc_bsdinfo) -> Option<DateTime<Utc>> {
        if info.pbi_status == u32::from(ZOMBIE) {
            return None;
        }
        let secs = i64::try_from(info.pbi_start_tvsec).ok()?;
        let nanos = u32::try_from(info.pbi_start_tvusec)
            .ok()?
            .checked_mul(1000)?;
        DateTime::from_timestamp(secs, nanos)
    }

    /// `struct kinfo_proc` on 64-bit macOS, as `KERN_PROC_PID` fills it.
    const KINFO_PROC: usize = 648;
    /// `kp_proc.p_un.__p_starttime`: a `timeval`, first in the record.
    const START_SECONDS: usize = 0;
    const START_MICROS: usize = 8;
    /// `kp_proc.p_stat`, and the state of a process that has exited and
    /// waits to be reaped.
    const STATE: usize = 36;
    const ZOMBIE: u8 = 5;

    pub fn zombie(pid: u32) -> bool {
        // proc_pidinfo can stop returning a record as soon as a child exits.
        match bsdinfo(pid) {
            Some(info) => info.pbi_status == u32::from(ZOMBIE),
            None => kernel_record(pid).is_some_and(|record| record[STATE] == ZOMBIE),
        }
    }

    fn kernel_record(pid: u32) -> Option<[u8; KINFO_PROC]> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut record = [0u8; KINFO_PROC];
        let mut size: libc::size_t = KINFO_PROC;
        // SAFETY: the buffer is KINFO_PROC bytes and `size` says so; the
        // kernel writes at most that and reports how much it wrote.
        let asked = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                4,
                record.as_mut_ptr().cast::<libc::c_void>(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (asked == 0 && size == KINFO_PROC).then_some(record)
    }

    /// The start time the kernel's process table keeps for `pid`, which,
    /// unlike `proc_pidinfo`, it gives for another user's process too.
    pub fn kernel_start_time(pid: u32) -> Option<DateTime<Utc>> {
        let record = kernel_record(pid)?;
        if record[STATE] == ZOMBIE {
            return None;
        }
        let secs = i64::from_ne_bytes(record[START_SECONDS..START_SECONDS + 8].try_into().ok()?);
        let micros = i32::from_ne_bytes(record[START_MICROS..START_MICROS + 4].try_into().ok()?);
        if secs <= 0 {
            return None;
        }
        DateTime::from_timestamp(secs, u32::try_from(micros).ok()?.checked_mul(1000)?)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;

    use chrono::{DateTime, Duration, Utc};

    pub fn arguments(pid: u32) -> Option<Vec<String>> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let raw = raw.strip_suffix(&[0]).unwrap_or(&raw);
        (!raw.is_empty()).then(|| {
            raw.split(|b| *b == 0)
                .map(|argument| String::from_utf8_lossy(argument).into_owned())
                .collect()
        })
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub fn zombie(pid: u32) -> bool {
        // Field 3 follows the last ')' in stat. The command may itself
        // contain parentheses, spaces or bytes that are not UTF-8.
        std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.iter()
                .rposition(|&b| b == b')')
                .is_some_and(|end| stat[end + 1..].starts_with(b" Z "))
        })
    }

    pub fn start_time(pid: u32) -> Option<DateTime<Utc>> {
        parent_and_birth(pid).map(|(_, birth)| birth)
    }

    pub fn parent_and_birth(pid: u32) -> Option<(u32, DateTime<Utc>)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Everything after the parenthesised command name: `ppid` is field
        // 4 overall, the second after the closing parenthesis, and
        // `starttime` field 22, the 20th.
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        if fields.first() == Some(&"Z") {
            return None;
        }
        let ppid: u32 = fields.get(1)?.parse().ok()?;
        let ticks: i64 = fields.get(19)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        let since_boot = Duration::milliseconds(ticks.checked_mul(1000)? / hz);
        Some((ppid, boot_time()? + since_boot))
    }

    pub fn parent_and_name(pid: u32) -> Option<(u32, String)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (head, tail) = stat.rsplit_once(')')?;
        let (_, comm) = head.split_once('(')?;
        if comm.is_empty() {
            return None;
        }
        let ppid: u32 = tail.split_whitespace().nth(1)?.parse().ok()?;
        Some((ppid, comm.to_owned()))
    }

    fn boot_time() -> Option<DateTime<Utc>> {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let secs: i64 = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        DateTime::from_timestamp(secs, 0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use std::path::PathBuf;

    use chrono::{DateTime, Utc};

    pub fn arguments(_pid: u32) -> Option<Vec<String>> {
        None
    }

    pub fn cwd(_pid: u32) -> Option<PathBuf> {
        None
    }

    pub fn start_time(_pid: u32) -> Option<DateTime<Utc>> {
        None
    }

    pub fn parent_and_birth(_pid: u32) -> Option<(u32, DateTime<Utc>)> {
        None
    }

    pub fn parent_and_name(_pid: u32) -> Option<(u32, String)> {
        None
    }
}

#[cfg(all(test, windows))]
mod windows_identity_tests {
    use super::*;

    #[test]
    fn codex_launchers_share_windows_executable_normalization() {
        for host in ["NODE", "Bun", "DENO", "Python", "PYTHON3"] {
            let wrapper = Process {
                pid: 10,
                ppid: 1,
                argv: vec![
                    format!(r"C:\tools\{host}.EXE"),
                    r"C:\pkg\@openai\codex\bin\codex.js".into(),
                ],
            };
            let native = Process {
                pid: 11,
                ppid: 10,
                argv: vec![r"C:\vendor\CODEX.Exe".into()],
            };
            assert_eq!(runtime_of(&wrapper.argv), Some("codex"));
            assert_eq!(codex_launchers(&[wrapper, native]), [10].into());
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    /// A resume request is read from each runtime's declared `ResumeSyntax`:
    /// the named id, a picker or continue with no id, valued flags skipped so
    /// their values are never mistaken for resume flags, and nothing for a
    /// fresh session, a helper, or a runtime without resume syntax.
    #[test]
    fn a_resume_request_is_read_from_each_resumable_runtime() {
        let argv = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let named = Some("0042a5aa-1111-2222-3333-444444444444".to_owned());
        let id = named.as_deref().unwrap();
        for case in [
            vec!["claude", "--resume", id],
            vec!["claude", "--resume", id, "--", "--fork-session"],
            vec!["claude", "-r", id, "--verbose"],
            vec!["claude", &format!("--resume={id}")],
            vec!["claude", &format!("-r={id}")],
            vec![
                "node",
                "/x/@anthropic-ai/claude-code/cli.js",
                "--resume",
                id,
            ],
            vec!["agy", "--conversation", id],
            vec!["agy", &format!("--conversation={id}")],
            vec!["agy", "--resume", id],
            vec!["agy", &format!("--resume={id}")],
            vec!["agy", "-r", id],
            vec!["agy", &format!("-r={id}")],
            vec!["opencode", "--session", id],
            vec!["opencode", &format!("--session={id}")],
            vec!["opencode", "-s", id],
            vec!["opencode", &format!("-s={id}")],
            vec!["codex", "resume", id],
            vec!["codex", "-m", "gpt-x", "resume", "--yolo", id, "fix"],
            vec!["node", "/x/@openai/codex/bin/codex.js", "resume", id],
        ] {
            let owned: Vec<String> = case.into_iter().map(str::to_owned).collect();
            assert_eq!(
                resume_request(&owned),
                Some(ResumeRequest {
                    session: named.clone()
                }),
                "{owned:?}"
            );
        }
        for unnamed in [
            vec!["claude", "--resume"],
            vec!["claude", "--resume="],
            vec!["claude", "--resume", "--verbose"],
            vec!["claude", "-c"],
            vec!["claude", "--continue"],
            vec!["claude", "--from-pr", "123"],
            vec!["claude", "--from-pr=123"],
            vec!["claude", "--from-pr"],
            vec!["claude", "--continue", "--", "--resume"],
            vec!["agy", "--conversation"],
            vec!["agy", "--conversation="],
            vec!["agy", "--resume"],
            vec!["agy", "--continue"],
            vec!["agy", "-c"],
            vec!["opencode", "--continue"],
            vec!["opencode", "-c"],
            vec!["opencode", "--session"],
            vec!["codex", "resume"],
            vec!["codex", "resume", "--last"],
            vec!["codex", "resume", "--last", "fix"],
            vec!["codex", "resume", "--yolo"],
        ] {
            assert_eq!(
                resume_request(&argv(&unnamed)),
                Some(ResumeRequest { session: None }),
                "{unnamed:?}"
            );
        }
        for prompt in ["--resume", "--resume=session", "-r", "--continue", "-c"] {
            assert_eq!(
                resume_request(&argv(&["claude", "--", prompt, "session"])),
                None,
                "text after the option separator is a prompt"
            );
        }
        assert_eq!(
            resume_request(&argv(&["agy", "--", "--conversation=abc"])),
            None
        );
        for fresh_or_other in [
            vec!["claude"],
            vec!["claude", "--verbose"],
            vec!["claude", "--resume", id, "--fork-session"],
            vec!["claude", "--fork-session", "--resume", id],
            vec!["claude", "--resume=abc", "--fork-session"],
            vec!["claude", "--continue", "--fork-session"],
            vec!["claude", "--model", "--resume"],
            vec!["claude", "--model=--resume"],
            vec!["claude", "daemon", "--resume", "x"],
            vec!["agy"],
            vec!["agy", "--model", "m"],
            vec!["agy", "-p", "--resume"],
            vec!["agy", "--model", "--conversation"],
            vec!["agy", "--model=--conversation"],
            vec!["agy", "acp", "--conversation=x"],
            vec!["opencode"],
            vec!["opencode", "--model", "--session"],
            vec!["codex"],
            vec!["codex", "--profile", "resume", "abc"],
            vec!["codex", "exec", "resume", "abc"],
            vec!["codex", "--", "resume", "abc"],
            vec!["codex", "app-server", "--stdio"],
            vec!["gemini", "--resume", "abc"],
            vec!["cursor-agent", "--resume", "abc"],
            vec!["docker-agent", "run", "--resume", "abc"],
        ] {
            assert_eq!(
                resume_request(&argv(&fresh_or_other)),
                None,
                "{fresh_or_other:?}"
            );
        }
    }

    #[test]
    fn claude_browser_hosts_are_not_sessions_or_duplicate_discovery_candidates() {
        let argv = |command: &str| {
            command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        for command in [
            "claude --chrome-native-host",
            "node /x/@anthropic-ai/claude-code/cli.js --chrome-native-host",
            "node /x/@anthropic-ai/claude-code/cli.js daemon run",
            "node /x/@anthropic-ai/claude-code/cli.js bg-spare",
            "claude bg-spare --bg-spare /tmp/cc-daemon-501/x/spare/y.claim.sock",
            "claude attach 052344f7",
            "/Users/p/.local/bin/claude agents",
        ] {
            assert_eq!(runtime_of(&argv(command)), None, "{command}");
            let helper = helper_of(&argv(command)).unwrap_or_else(|| panic!("{command}"));
            assert_eq!(helper.runtime, "claude-code", "{command}");
        }
        assert_eq!(
            helper_of(&argv("claude --chrome-native-host")).map(|h| h.role),
            Some("Claude Code's bridge for the browser extension")
        );
        assert!(
            helper_of(&argv("claude attach 052344f7"))
                .map(|h| h.role)
                .is_some_and(|role| role.contains("terminal attached"))
        );
        for command in [
            "claude --chrome",
            "claude -- --chrome-native-host",
            "claude --resume session",
            "node /x/@anthropic-ai/claude-code/cli.js --chrome",
            "node /x/@anthropic-ai/claude-code/cli.js -- --chrome-native-host",
            "claude -p attach the file",
            "claude -- agents",
        ] {
            assert_eq!(runtime_of(&argv(command)), Some("claude-code"), "{command}");
            assert_eq!(helper_of(&argv(command)), None, "{command}");
        }
    }

    /// A helper is a known runtime's process; a program of its own is not
    /// one, however it is called.
    #[test]
    fn helpers_belong_to_known_runtimes_only() {
        let argv = |command: &str| {
            command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let codex = helper_of(&argv("codex app-server --stdio")).unwrap();
        assert_eq!(
            (codex.runtime, codex.role),
            ("codex", "Codex's app-server sidecar")
        );
        assert_eq!(
            helper_of(&argv("node /x/@openai/codex/bin/codex.js app-server")).map(|h| h.runtime),
            Some("codex")
        );
        assert_eq!(runtime_of(&argv("codex app-server --stdio")), None);
        for command in [
            "codex resume 01a0",
            "sleep --chrome-native-host",
            "chrome-native-host",
            "node /x/other/cli.js --chrome-native-host",
        ] {
            assert_eq!(helper_of(&argv(command)), None, "{command}");
        }
    }

    /// Only Codex's own binary in its detached app-server role is the MCP
    /// host above a 0.160 terminal session; the plain sidecar a receiver
    /// speaks to, the session itself and other programs are not.
    #[test]
    fn a_codex_terminal_names_the_thread_it_resumed() {
        let argv = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let thread = "de4e3b54-48e1-7b9b-82cc-773c517fc9c5";
        for resumed in [
            format!(
                "/opt/homebrew/lib/node_modules/@openai/codex/node_modules/@openai/codex-darwin-arm64/vendor/aarch64-apple-darwin/bin/codex resume {thread} --yolo"
            ),
            format!("codex --yolo resume {thread}"),
            format!("codex resume --yolo {thread}"),
            format!("codex -c model=gpt-x resume {thread}"),
            format!("codex --model=gpt-x resume -s workspace-write {thread} fix-it"),
            format!("node /usr/lib/node_modules/@openai/codex/bin/codex.js resume {thread}"),
        ] {
            assert!(codex_resumes(&argv(&resumed), thread), "{resumed}");
        }
        for other in [
            "codex resume another-thread".to_owned(),
            "codex resume --last".to_owned(),
            "codex".to_owned(),
            format!("codex fix the resume {thread}"),
            format!("codex exec resume {thread}"),
            format!("codex --search exec resume {thread}"),
            format!("codex --profile resume {thread}"),
            format!("codex -i a.png resume {thread}"),
            format!("codex --unknown resume {thread}"),
            format!("codex -- resume {thread}"),
            format!("claude --resume {thread}"),
        ] {
            assert!(!codex_resumes(&argv(&other), thread), "{other}");
        }
        // One argument with a space in it is a prompt, not a subcommand.
        let prompt = vec!["codex".to_owned(), format!("resume {thread}")];
        assert!(!codex_resumes(&prompt, thread));
        assert!(!codex_resumes(&argv("codex resume "), ""));
    }

    #[cfg(unix)]
    #[test]
    fn a_process_arguments_are_read_whole() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r held", "sh", "resume one-thread"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Until the child has exec'd, Linux shows it with no command line
        // at all (a vfork'd child): wait for the one it was given.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let read = loop {
            let read = arguments(child.id());
            if read
                .as_ref()
                .is_some_and(|r| r.last().map(String::as_str) == Some("resume one-thread"))
                || std::time::Instant::now() > deadline
            {
                break read;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        drop(child.stdin.take());
        let _ = child.wait();
        let read = read.expect("our own child's arguments");
        assert_eq!(read.last().map(String::as_str), Some("resume one-thread"));
        assert_eq!(&read[1..3], ["-c", "read -r held"]);
    }

    #[test]
    fn a_detached_codex_app_server_is_recognised_by_its_own_command_line() {
        let argv = |command: &str| {
            command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        for command in [
            "/Users/me/.codex/packages/app-server-daemon/releases/0.160.0-aarch64-apple-darwin/bin/codex app-server --listen unix:// --managed-daemon",
            "node /x/@openai/codex/bin/codex.js app-server --managed-daemon",
        ] {
            assert!(detached_codex_app_server(&argv(command)), "{command}");
        }
        for command in [
            "codex app-server --stdio",
            "codex",
            "codex resume 01a0 --managed-daemon",
            "other app-server --managed-daemon",
        ] {
            assert!(!detached_codex_app_server(&argv(command)), "{command}");
        }
    }

    use super::*;

    #[test]
    fn own_process_has_a_recent_start_time() {
        let started = start_time(std::process::id()).expect("readable on this platform");
        let age = Utc::now() - started;
        assert!(
            age.num_seconds() >= 0,
            "start time in the future: {started}"
        );
        assert!(
            age.num_hours() < 24 * 365,
            "implausible start time: {started}"
        );
    }

    /// The kernel's table gives the birth `proc_pidinfo` gives, and gives
    /// one for another user's process (the first process, root's), but
    /// none for a process that has ended, reaped or not.
    #[cfg(target_os = "macos")]
    #[test]
    fn any_process_s_birth_is_read_from_the_kernel_s_table() {
        let me = std::process::id();
        assert_eq!(imp::kernel_start_time(me), start_time(me));
        assert!(start_time(1).is_none(), "proc_pidinfo cannot read root's");
        assert!(start_time_of_any(1).is_some(), "the table can");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        // Exited and not yet reaped: a zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while start_time(pid).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(start_time_of_any(pid), None, "a zombie");
        child.wait().unwrap();
        assert_eq!(start_time_of_any(pid), None, "reaped");
    }

    /// One read gives a process's parent and its birth, the same birth
    /// [`start_time`] reads: a child's parent is this process.
    #[cfg(unix)]
    #[test]
    fn a_process_s_parent_and_birth_are_read_together() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let read = parent_and_birth(child.id());
        let born = start_time(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(read.map(|(ppid, _)| ppid), Some(std::process::id()));
        assert_eq!(read.map(|(_, birth)| birth), born);
        assert!(parent_and_birth(child.id()).is_none(), "it has ended");
    }

    #[test]
    fn dead_process_has_none() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(start_time(pid).is_none());
        assert!(inspect(pid).is_none());
    }

    #[test]
    fn process_table_shows_a_child_with_its_arguments_and_cwd() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let pid = child.id();

        let row = processes()
            .unwrap()
            .into_iter()
            .find(|p| p.pid == pid)
            .expect("child is in the table");
        assert_eq!(row.ppid, std::process::id());
        assert_eq!(basename(&row.argv[0]), "sleep");
        assert_eq!(row.argv[1], "30");
        assert_eq!(inspect(pid).as_ref(), Some(&row));
        assert_eq!(cwd(pid), Some(dir.path().canonicalize().unwrap()));

        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Docker Agent's `run` and `new` are sessions under its standalone
    /// name, its earlier name and the plugin form the Docker CLI starts;
    /// its servers and board are named helpers; what ends at once is
    /// neither.
    #[test]
    fn docker_agent_runs_are_sessions_and_its_servers_are_helpers() {
        let argv = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        for session in [
            "/usr/local/bin/docker-agent run ./agent.yaml",
            "cagent run --tui=false team.yaml hello",
            "/home/fixture/.docker/cli-plugins/docker-agent agent run ./agent.yaml",
            "docker-agent --debug run agent.yaml",
            "docker-agent --log-file /tmp/da.log --data-dir /tmp/d run agent.yaml",
            "docker-agent agent --config-dir /c run agent.yaml",
            "docker-agent --log-file=/tmp/da.log run agent.yaml",
            "docker-agent new",
            // The default invocation is a `run` of the project's agent
            // file, standalone and through the Docker CLI.
            "docker-agent",
            "docker-agent agent",
            "/home/fixture/.docker/cli-plugins/docker-agent --debug agent",
            // The Docker CLI's own global options come first in a
            // plugin's arguments, with their values as separate words
            // or joined.
            "docker-agent --context desktop-linux agent run agent.yaml",
            "docker-agent -c desktop-linux -H unix:///var/run/docker.sock agent run agent.yaml",
            "docker-agent --config /home/fixture/.docker -l debug -D agent new",
            "docker-agent --tlsverify --tlscacert /c/ca.pem --tlscert /c/cert.pem --tlskey /c/key.pem agent run a.yaml",
            "docker-agent --context=desktop-linux --host=tcp://h:2376 agent run agent.yaml",
            "docker-agent --context desktop-linux agent",
        ] {
            assert_eq!(
                runtime_of(&argv(session)),
                Some("docker-agent"),
                "{session}"
            );
            assert_eq!(helper_of(&argv(session)), None, "{session}");
        }
        // A prompt that says `--help` in one argument is the run's, and so
        // is every word after a `--`.
        let whole = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        for session in [
            whole(&["docker-agent", "run", "agent.yaml", "explain --help"]),
            whole(&[
                "docker-agent",
                "agent",
                "run",
                "agent.yaml",
                "what does -h do",
            ]),
            whole(&["docker-agent", "run", "agent.yaml", "--", "--help"]),
            whole(&["docker-agent", "agent", "run", "--", "-h", "--version"]),
        ] {
            assert_eq!(runtime_of(&session), Some("docker-agent"), "{session:?}");
            assert_eq!(helper_of(&session), None, "{session:?}");
        }
        for (helper, word) in [
            ("docker-agent serve api ./agents", "serving"),
            (
                "/usr/libexec/docker/cli-plugins/docker-agent agent serve mcp a.yaml",
                "serving",
            ),
            ("cagent serve acp agent.yaml", "serving"),
            ("docker-agent agent board", "board"),
            (
                "docker-agent --context desktop-linux agent serve api",
                "serving",
            ),
        ] {
            assert_eq!(runtime_of(&argv(helper)), None, "{helper}");
            let found = helper_of(&argv(helper)).unwrap_or_else(|| panic!("{helper}"));
            assert_eq!(found.runtime, "docker-agent");
            assert!(found.role.contains(word), "{helper}: {}", found.role);
        }
        for other in [
            "docker-agent version",
            "docker-agent share push a.yaml docker.io/me/a:1",
            "docker-agent help",
            "docker-agent --help",
            "docker-agent -h",
            "docker-agent agent --help",
            "docker-agent --version",
            "docker-agent run --help",
            "docker-agent agent run --help",
            "docker-agent --context desktop-linux agent run -h",
            // pflag takes a help flag after the agent file and the message
            // words too.
            "docker-agent run agent.yaml --help",
            "docker-agent agent run agent.yaml -h",
            "docker-agent run agent.yaml explain --help",
            "cagent run --yolo team.yaml hello --version",
            "docker-agent agent serve api ./agents --help",
            "docker-agent docker-cli-plugin-metadata",
            "docker-agent --context desktop-linux agent version",
            // The Docker CLI in front of the plugin is not the session; the
            // plugin process it starts is.
            "docker agent run ./agent.yaml",
        ] {
            assert_eq!(runtime_of(&argv(other)), None, "{other}");
            assert_eq!(helper_of(&argv(other)), None, "{other}");
        }
    }

    #[test]
    fn runtimes_by_executable_or_package() {
        let argv = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            runtime_of(&argv("/usr/local/bin/claude")),
            Some("claude-code")
        );
        assert_eq!(
            runtime_of(&argv(
                "node /opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js --resume"
            )),
            Some("claude-code")
        );
        assert_eq!(runtime_of(&argv("claude bg-spare --bg-spare /tmp/x")), None);
        // A background session's own process is that session to a caller,
        // though discovery leaves it to register itself; its terminal and
        // host are not.
        assert_eq!(
            session_runtime_of(&argv("claude bg-spare --bg-spare /tmp/x")),
            Some("claude-code")
        );
        assert_eq!(
            session_runtime_of(&argv("node /x/@anthropic-ai/claude-code/cli.js bg-spare")),
            Some("claude-code")
        );
        assert_eq!(
            session_runtime_of(&argv("claude bg-pty-host --bg-pty-host /tmp/x")),
            None
        );
        #[cfg(windows)]
        assert_eq!(
            session_runtime_of(&[
                "node.exe".to_owned(),
                r"C:\Users\a\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js"
                    .to_owned(),
                "bg-spare".to_owned(),
            ]),
            Some("claude-code")
        );
        assert_eq!(session_runtime_of(&argv("claude attach")), None);
        assert_eq!(session_runtime_of(&argv("claude daemon run")), None);
        assert_eq!(
            session_runtime_of(&argv("codex --full-auto")),
            Some("codex")
        );
        assert_eq!(runtime_of(&argv("claude daemon run --origin x")), None);
        assert_eq!(runtime_of(&argv("claude --resume")), Some("claude-code"));
        assert_eq!(runtime_of(&argv("codex --full-auto")), Some("codex"));
        assert_eq!(
            runtime_of(&argv("node /x/@openai/codex/bin/codex.js")),
            Some("codex")
        );
        assert_eq!(runtime_of(&argv("gemini")), Some("gemini-cli"));
        assert_eq!(runtime_of(&argv("cursor-agent")), Some("cursor"));
        assert_eq!(
            runtime_of(&argv("python3 /venv/lib/aider/main.py")),
            Some("aider")
        );
        assert_eq!(runtime_of(&argv("node /x/some/other.js")), None);
        assert_eq!(runtime_of(&argv("/bin/zsh -l")), None);
        assert_eq!(runtime_of(&[]), None);
        // The API sidecar is Codex's binary but not a session.
        let sidecar: Vec<String> = ["/opt/codex/bin/codex", "app-server", "--stdio"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(runtime_of(&sidecar), None);
        assert!(is_codex_binary(&sidecar));
        let session: Vec<String> = ["/opt/codex/bin/codex", "resume", "abc"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(runtime_of(&session), Some("codex"));
        for interpreter in ["node", "bun", "deno", "python", "python3"] {
            let args = |mode: &str| {
                [
                    interpreter,
                    "/x/@openai/codex/bin/codex.js",
                    mode,
                    "--stdio",
                ]
                .map(str::to_owned)
            };
            assert_eq!(runtime_of(&args("app-server")), None);
            assert_eq!(runtime_of(&args("resume")), Some("codex"));
        }
    }

    /// The Antigravity CLI runs as `antigravity` whatever started it
    /// (`agy` execs it): a session with no subcommand, with flags or with
    /// a prompt, and a helper when its first argument is one of its
    /// servers or management commands. A helper is neither listed as a
    /// session nor taken for one by whoever asks which session a command
    /// comes from; a prompt that says one of those words later is still a
    /// session.
    #[test]
    fn an_antigravity_session_is_told_from_the_clis_servers_and_commands() {
        let argv =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        for session in [
            "/opt/tools/antigravity-cli/1.0/antigravity",
            "antigravity",
            "agy",
            "antigravity --model gemini-example-high",
            "antigravity -c",
            "antigravity -p acp",
            "antigravity --print mcp",
            "antigravity -i help",
        ] {
            assert_eq!(runtime_of(&argv(session)), Some("antigravity"), "{session}");
            assert_eq!(session_runtime_of(&argv(session)), Some("antigravity"));
            assert_eq!(helper_of(&argv(session)), None, "{session}");
        }
        for helper in [
            "antigravity acp",
            "antigravity acp --login",
            "antigravity remote-control start",
            "antigravity mic-serve",
            "antigravity mcp list",
            "antigravity plugin install x",
            "antigravity plugins",
            "antigravity models",
            "antigravity agents",
            "antigravity agent",
            "antigravity conversations list",
            "antigravity changelog",
            "antigravity update",
            "antigravity install",
            "antigravity help mcp",
            "agy acp",
        ] {
            assert_eq!(runtime_of(&argv(helper)), None, "{helper}");
            assert_eq!(session_runtime_of(&argv(helper)), None, "{helper}");
            let found = helper_of(&argv(helper)).unwrap_or_else(|| panic!("{helper}"));
            assert_eq!(found.runtime, "antigravity", "{helper}");
            assert!(found.role.contains("Antigravity CLI"), "{helper}");
        }
        // The desktop app's own executable is another program.
        assert_eq!(
            runtime_of(&argv(
                "/Applications/Antigravity.app/Contents/MacOS/Antigravity"
            )),
            None
        );
    }

    /// On Linux and Windows the desktop app runs under the CLI's own
    /// name. Its processes are told from a CLI session by what an
    /// Electron program's have: `--type=` on every child, and for the
    /// main process the `resources` folder beside its executable (or an
    /// application bundle around it). None of them is a session, a
    /// helper of the CLI, or a session to whoever asks where a command
    /// came from, so a command typed in the app's own terminal is the
    /// person's.
    #[test]
    fn the_desktop_app_under_the_clis_name_is_not_a_session() {
        let argv =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        for child in [
            "/usr/share/antigravity/antigravity --type=renderer --enable-sandbox",
            "/usr/share/antigravity/antigravity --type=utility --utility-sub-type=node.mojom.NodeService",
            "/usr/share/antigravity/antigravity --type=zygote",
            "antigravity --type=gpu-process",
            "antigravity --no-sandbox --type=ptyHost",
        ] {
            assert_eq!(runtime_of(&argv(child)), None, "{child}");
            assert_eq!(session_runtime_of(&argv(child)), None, "{child}");
            assert_eq!(helper_of(&argv(child)), None, "{child}");
        }
        assert_eq!(
            runtime_of(&argv("/opt/Antigravity.app/Contents/MacOS/antigravity")),
            None,
            "inside an application bundle"
        );
        // The main process: started from the program's own folder.
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("resources")).unwrap();
        let app_bin = app.join("antigravity");
        std::fs::write(&app_bin, b"").unwrap();
        let main = app_bin.display().to_string();
        assert_eq!(runtime_of(std::slice::from_ref(&main)), None);
        assert_eq!(session_runtime_of(&[main.clone(), ".".into()]), None);
        assert_eq!(helper_of(&[main, "acp".into()]), None);
        // The CLI: one file with nothing of an app beside it.
        let cli = dir.path().join("bin");
        std::fs::create_dir_all(&cli).unwrap();
        let cli_bin = cli.join("antigravity");
        std::fs::write(&cli_bin, b"").unwrap();
        let cli = cli_bin.display().to_string();
        assert_eq!(runtime_of(std::slice::from_ref(&cli)), Some("antigravity"));
        assert_eq!(
            helper_of(&[cli, "acp".into()]).map(|helper| helper.runtime),
            Some("antigravity")
        );
        // Through a link, as a package installs a launcher in a bin
        // folder: the app (its own folder, or a bundle) is still the app,
        // the CLI still a session, whatever the link is named.
        #[cfg(unix)]
        {
            let bundle_bin = dir
                .path()
                .join("Antigravity.app/Contents/MacOS/antigravity");
            std::fs::create_dir_all(bundle_bin.parent().unwrap()).unwrap();
            std::fs::write(&bundle_bin, b"").unwrap();
            let link = |target: &Path, folder: &str, name: &str| -> String {
                let folder = dir.path().join(folder);
                std::fs::create_dir_all(&folder).unwrap();
                let link = folder.join(name);
                std::os::unix::fs::symlink(target, &link).unwrap();
                link.display().to_string()
            };
            for via_link in [
                link(&app_bin, "links", "antigravity"),
                link(&bundle_bin, "bundle-links", "antigravity"),
            ] {
                assert_eq!(
                    runtime_of(std::slice::from_ref(&via_link)),
                    None,
                    "{via_link}"
                );
                assert_eq!(
                    session_runtime_of(&[via_link.clone(), ".".into()]),
                    None,
                    "{via_link}"
                );
                assert_eq!(
                    helper_of(&[via_link.clone(), "acp".into()]),
                    None,
                    "{via_link}"
                );
            }
            for via_link in [
                link(&cli_bin, "links", "agy"),
                link(&cli_bin, "cli-links", "antigravity"),
            ] {
                assert_eq!(
                    runtime_of(std::slice::from_ref(&via_link)),
                    Some("antigravity"),
                    "{via_link}"
                );
                assert_eq!(
                    session_runtime_of(std::slice::from_ref(&via_link)),
                    Some("antigravity"),
                    "{via_link}"
                );
                assert_eq!(
                    helper_of(&[via_link.clone(), "acp".into()]).map(|helper| helper.runtime),
                    Some("antigravity"),
                    "{via_link}"
                );
            }
        }
        // A bare name, as a shell found it on the path, is the CLI.
        assert_eq!(runtime_of(&argv("antigravity")), Some("antigravity"));
        // A prompt that mentions the flag is not the flag.
        assert_eq!(
            runtime_of(&argv("antigravity -p explain--type=renderer")),
            Some("antigravity")
        );
    }

    #[test]
    fn codex_interpreter_launcher_is_not_a_second_session() {
        let process = |pid, ppid, command: &str| Process {
            pid,
            ppid,
            argv: command.split_whitespace().map(str::to_owned).collect(),
        };
        let wrapper = process(10, 1, "node /x/@openai/codex/bin/codex.js");
        let native = process(11, 10, "/x/vendor/bin/codex");
        assert_eq!(
            codex_launchers(&[wrapper.clone(), native.clone()]),
            [10].into()
        );
        // A standalone JS runtime, a nested native agent, and an unrelated
        // node host are all separate observations.
        assert!(codex_launchers(&[wrapper]).is_empty());
        assert!(codex_launchers(&[native.clone(), process(12, 11, "codex")]).is_empty());
        assert!(
            codex_launchers(&[process(10, 1, "node /app/server.js"), native.clone()]).is_empty()
        );
        for host in ["node", "bun", "deno", "python", "python3"] {
            let wrapper = process(10, 1, &format!("{host} /x/@openai/codex/bin/codex.js"));
            assert_eq!(codex_launchers(&[wrapper, native.clone()]), [10].into());
        }
    }

    #[test]
    fn ps_lines_parse_and_zombies_are_dropped() {
        let rows = parse_ps(
            "  123     1 /sbin/launchd\n 4567   123 node /a/b.js --flag\n 999 1 (claude)\nbad line\n",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, 123);
        assert_eq!(rows[1].argv, ["node", "/a/b.js", "--flag"]);
    }

    #[test]
    fn parent_and_name_reads_current_process_without_spawning() {
        let pid = std::process::id();
        let (ppid, name) = parent_and_name(pid).expect("current process has parent and name");
        let (birth_ppid, _) = parent_and_birth(pid).expect("current process has parent and birth");
        assert_eq!(ppid, birth_ppid);
        assert!(!name.is_empty());
        assert!(parent_and_name(0).is_none());
    }
}
