//! Guided terminal launch (`agentdocker`, `agentdocker start`) and zero-argument
//! interactive pickers (`agentdocker role`, `agentdocker standby`).
//!
//! Uses `libc::termios` raw mode directly (no external TUI crate), draws on
//! `stderr`, waits 50 ms on a lone `0x1b` before reading it as `Esc` so split
//! arrow sequences are never misread, redraws on `SIGWINCH`, restores cooked
//! mode and clears drawn lines before `exec`, and exits `130` on `Ctrl-C`.
//!
//! Nothing prompts unless [`is_person_interactive`] holds: stdin, stdout, and
//! stderr are all terminals, `TERM != "dumb"`, `CI` and `AGENTDOCKER_NO_GUIDE`
//! are unset, and the caller is outside every agent session.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use agentdocker_core::runtime::{LaunchBinding, RUNTIMES, RuntimeInfo, RuntimeSpec, SupportTier};
use agentdocker_core::{
    AgentId, AgentRecord, HUMAN, LaunchRole, ProjectSource, Request, Response, RoleDef,
};
use agentdocker_host::dirs;
use agentdocker_host::project;
use agentdocker_host::runtimes::{self, Roots};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::client::Client;

/// Milliseconds to wait after `0x1b` before treating it as a lone `Esc`,
/// avoiding false cancels on split arrow-key sequences over slow links.
pub(crate) const ESC_PREFIX_WAIT_MS: i32 = 50;

/// Options for `agentdocker start`.
#[derive(clap::Args, Debug, Default)]
pub struct StartArgs {
    /// Start this runtime directly instead of asking which tool (`claude-code`,
    /// `codex`, `antigravity`, or their CLI names `claude`, `codex`, `agy`).
    #[arg(help = "Start the named tool directly", long_help)]
    #[arg(long, value_name = "TOOL", conflicts_with_all = ["from_shell", "unmute"])]
    pub tool: Option<String>,
    /// Give this new session a name instead of asking on the Name line.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["from_shell", "unmute"],
        help = "Name the new session", long_help)]
    pub name: Option<String>,
    /// Invoked from the `setup --shell` wrapper for this tool: fails open to
    /// plain tool execution on non-interactive terminals, non-session arguments,
    /// muted projects, Esc, or daemon errors.
    #[arg(long, value_name = "TOOL", hide = true, conflicts_with_all = ["tool", "unmute"])]
    pub from_shell: Option<String>,
    /// Re-enable guided shell prompts for the current project (reverses
    /// "Start plain (don't ask again in this project)").
    #[arg(help = "Restore guided prompts for this project", long_help)]
    #[arg(long, conflicts_with_all = ["tool", "from_shell"])]
    pub unmute: bool,
    /// Do not open interactive prompts; require explicit flags or print usage.
    #[arg(help = "Skip interactive prompts", long_help)]
    #[arg(long)]
    pub no_guide: bool,
    /// Extra arguments passed straight through to the launched tool after `--`.
    #[arg(help = "Arguments passed to the tool after --", long_help)]
    #[arg(last = true, allow_hyphen_values = true)]
    pub arguments: Vec<String>,
}

const GUIDED_START_FORMAT: u32 = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct GuidedStartPrefs {
    format: u32,
    #[serde(default)]
    muted_projects: BTreeSet<String>,
}

fn prefs_path(home: &Path) -> PathBuf {
    home.join(agentdocker_core::paths::GUIDED_START_FILE)
}

fn canonical_project_key(root: &Path) -> String {
    project::try_canonical(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .display()
        .to_string()
}

fn read_prefs(home: &Path) -> Result<Option<GuidedStartPrefs>> {
    let path = prefs_path(home);
    let mut file = match dirs::read_private_file(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let prefs: GuidedStartPrefs = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    if prefs.format != GUIDED_START_FORMAT {
        bail!(
            "{} uses unsupported format {} (this build reads format {GUIDED_START_FORMAT})",
            path.display(),
            prefs.format
        );
    }
    Ok(Some(prefs))
}

fn write_prefs(home: &Path, prefs: &GuidedStartPrefs) -> Result<()> {
    dirs::ensure_private_dir(home)?;
    let path = prefs_path(home);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through symlink {}", path.display());
    }
    let tmp = home.join(format!(
        ".{}.tmp-{}",
        agentdocker_core::paths::GUIDED_START_FILE,
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let mut file = dirs::create_private_file(&tmp)
        .with_context(|| format!("cannot create {}", tmp.display()))?;
    let bytes = serde_json::to_vec_pretty(prefs)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path).with_context(|| format!("cannot update {}", path.display()))?;
    Ok(())
}

/// True when `canonical_root` is recorded as muted in `<home>/guided-start.json`.
/// Fails open (`false`, with a stderr warning on corrupt/future files) so a broken
/// prefs file never blocks a shell launch.
pub(crate) fn is_project_muted(home: &Path, root: &Path) -> bool {
    match read_prefs(home) {
        Ok(Some(prefs)) => prefs.muted_projects.contains(&canonical_project_key(root)),
        Ok(None) => false,
        Err(err) => {
            eprintln!("AgentDocker: ignoring unreadable mute preferences: {err:#}");
            false
        }
    }
}

/// Record `root` as muted in `<home>/guided-start.json` (`0600`, format 1).
pub(crate) fn mute_project(home: &Path, root: &Path) -> Result<()> {
    let mut prefs = read_prefs(home)?.unwrap_or(GuidedStartPrefs {
        format: GUIDED_START_FORMAT,
        muted_projects: BTreeSet::new(),
    });
    prefs.muted_projects.insert(canonical_project_key(root));
    write_prefs(home, &prefs)
}

/// Remove `root` from `<home>/guided-start.json`. Returns `true` if it was muted.
pub(crate) fn unmute_project(home: &Path, root: &Path) -> Result<bool> {
    let Some(mut prefs) = read_prefs(home)? else {
        return Ok(false);
    };
    let removed = prefs.muted_projects.remove(&canonical_project_key(root));
    if removed {
        write_prefs(home, &prefs)?;
    }
    Ok(removed)
}

fn is_value_flag(arg: &str, flags: &[&str]) -> Option<bool> {
    for flag in flags {
        if arg == *flag {
            return Some(true); // consumes next arg
        }
        if let Some(rest) = arg.strip_prefix(flag)
            && rest.starts_with('=')
        {
            return Some(false); // self-contained `flag=value`
        }
    }
    None
}

/// Strict allow-list deciding whether a shell-wrapped invocation (`--from-shell`)
/// opens the guided prompt. Any non-session subcommand, unknown flag, or
/// single-word positional argument (Fold-in #1) returns `false` and passes
/// straight through to the plain tool.
pub(crate) fn should_prompt_from_shell(runtime: &str, args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut i = 0;
    let mut prompt_seen = false;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            let tail = &args[i + 1..];
            return match tail {
                [] => true,
                [single] if !prompt_seen => single.chars().any(char::is_whitespace),
                _ => false,
            };
        }
        match runtime {
            "claude-code" => {
                if matches!(arg.as_str(), "-c" | "--continue" | "--yolo") {
                    i += 1;
                    continue;
                }
                if arg == "-r" || arg == "--resume" {
                    i += 1;
                    if i < args.len() && !args[i].starts_with('-') {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with("--resume=") {
                    i += 1;
                    continue;
                }
                if let Some(needs_next) = is_value_flag(
                    arg,
                    &["--model", "--effort", "--add-dir", "--permission-mode"],
                ) {
                    if needs_next {
                        if i + 1 >= args.len() {
                            return false;
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with('-') {
                    return false;
                }
                // Fold-in #1: a lone positional counts as a prompt only when it
                // contains whitespace; single-word subcommands pass through plain.
                if !prompt_seen && arg.chars().any(char::is_whitespace) {
                    prompt_seen = true;
                    i += 1;
                    continue;
                }
                return false;
            }
            "codex" => {
                if i == 0 && arg == "resume" {
                    // Fold-in #2: prompt only when an exact UUID is supplied for
                    // `Startup.resume`; bare `codex resume` passes through plain.
                    let Some(next) = args.get(1) else {
                        return false;
                    };
                    if uuid::Uuid::parse_str(next).is_err() {
                        return false;
                    }
                    i += 2;
                    continue;
                }
                if arg == "--yolo" {
                    i += 1;
                    continue;
                }
                if let Some(needs_next) = is_value_flag(
                    arg,
                    &[
                        "-m",
                        "--model",
                        "--effort",
                        "--add-dir",
                        "-s",
                        "--sandbox",
                        "-a",
                        "--ask-for-approval",
                    ],
                ) {
                    if needs_next {
                        if i + 1 >= args.len() {
                            return false;
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with('-') {
                    return false;
                }
                if !prompt_seen && arg.chars().any(char::is_whitespace) {
                    prompt_seen = true;
                    i += 1;
                    continue;
                }
                return false;
            }
            "antigravity" => {
                if matches!(arg.as_str(), "-c" | "--continue" | "--yolo") {
                    i += 1;
                    continue;
                }
                if arg == "-r" || arg == "--resume" {
                    i += 1;
                    if i < args.len() && !args[i].starts_with('-') {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with("--resume=") {
                    i += 1;
                    continue;
                }
                if let Some(needs_next) = is_value_flag(
                    arg,
                    &[
                        "-m",
                        "--model",
                        "--effort",
                        "--add-dir",
                        "--conversation",
                        "-i",
                        "--prompt-interactive",
                    ],
                ) {
                    if needs_next {
                        if i + 1 >= args.len() {
                            return false;
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if arg.starts_with('-') {
                    return false;
                }
                if !prompt_seen && arg.chars().any(char::is_whitespace) {
                    prompt_seen = true;
                    i += 1;
                    continue;
                }
                return false;
            }
            _ => return false,
        }
    }
    true
}

/// Pure test-friendly check for whether interactive guided prompts may open.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_person_interactive(
    stdin_tty: bool,
    stdout_tty: bool,
    stderr_tty: bool,
    term: Option<&str>,
    no_guide_flag: bool,
    no_guide_env: Option<&str>,
    ci_env: Option<&str>,
    agent_id_env: Option<&str>,
    is_person_process: bool,
) -> bool {
    if !stdin_tty || !stdout_tty || !stderr_tty {
        return false;
    }
    if term.is_some_and(|t| t.eq_ignore_ascii_case("dumb")) {
        return false;
    }
    if no_guide_flag {
        return false;
    }
    if no_guide_env.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")) {
        return false;
    }
    if ci_env.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")) {
        return false;
    }
    if agent_id_env.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    is_person_process
}

/// True only in a person's interactive terminal outside every agent session.
pub fn is_person_interactive(no_guide_flag: bool) -> bool {
    let env_str = |name: &str| std::env::var(name).ok();
    let term = env_str("TERM");
    let no_guide_env = env_str("AGENTDOCKER_NO_GUIDE");
    let ci_env = env_str("CI");
    let agent_id_env = env_str("AGENTDOCKER_AGENT_ID");
    let is_person = crate::sender::ensure_person_offline(None).is_ok();
    check_person_interactive(
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        io::stderr().is_terminal(),
        term.as_deref(),
        no_guide_flag,
        no_guide_env.as_deref(),
        ci_env.as_deref(),
        agent_id_env.as_deref(),
        is_person,
    )
}

/// Entry point for bare `agentdocker` with no subcommand.
pub async fn run_bare(client: Client) -> Result<()> {
    if !is_person_interactive(false) {
        let mut cmd = <crate::Cli as clap::CommandFactory>::command();
        let _ = write!(io::stderr(), "{}", cmd.render_help());
        std::process::exit(2);
    }
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let found = project::discover(&cwd);
    if matches!(found.source, ProjectSource::Directory) {
        eprintln!("AgentDocker — guided terminal start works inside a project folder.");
        eprintln!("Move into a git repository or Agentfile project and run:");
        eprintln!("  cd <project> && agentdocker");
        eprintln!("Or run `agentdocker start` here, or `agentdocker --help` for all commands.");
        return Ok(());
    }
    run_start(client, StartArgs::default()).await
}

/// Entry point for `agentdocker start`.
pub async fn run_start(client: Client, args: StartArgs) -> Result<()> {
    if args.unmute {
        let cwd = std::env::current_dir().context("cannot read the current directory")?;
        let found = project::discover(&cwd);
        let home = dirs::home();
        if unmute_project(&home, &found.root)? {
            println!("Re-enabled guided shell start in {}", found.root.display());
        } else {
            println!(
                "Guided shell start was not muted in {}",
                found.root.display()
            );
        }
        return Ok(());
    }
    if let Some(shell_tool) = args.from_shell.clone() {
        #[cfg(not(unix))]
        {
            let _ = (client, shell_tool, args);
            bail!("guided shell start runs only on macOS and Linux");
        }
        #[cfg(unix)]
        return unix::run_from_shell(client, shell_tool, args).await;
    }
    if let Some(name) = &args.name {
        agentdocker_core::agent::check_name(name).map_err(anyhow::Error::msg)?;
    }
    #[cfg(unix)]
    if args.no_guide && args.name.is_some() && args.tool.is_some() && is_person_interactive(false) {
        return unix::start_named(client, args).await;
    }
    if !is_person_interactive(args.no_guide) {
        bail!(
            "`agentdocker start` is interactive and requires a person's terminal (stdin/stdout/stderr TTY, not CI, not inside an agent session, and without --no-guide / AGENTDOCKER_NO_GUIDE)"
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (client, args);
        bail!("guided terminal start runs only on macOS and Linux");
    }
    #[cfg(unix)]
    unix::run_start_interactive(client, args).await
}

/// Interactive picker for `agentdocker role` when agent and/or roles are omitted.
pub async fn pick_role(client: Client, preselected_agent: Option<String>) -> Result<()> {
    if !is_person_interactive(false) {
        bail!("name the agent and roles it holds, or use --add, --remove or --clear");
    }
    #[cfg(not(unix))]
    {
        let _ = (client, preselected_agent);
        bail!("interactive role picker runs only on macOS and Linux");
    }
    #[cfg(unix)]
    unix::run_role_picker(&client, preselected_agent.as_deref()).await
}

/// Interactive picker for `agentdocker standby` when agent and/or bound are omitted.
pub async fn pick_standby(
    client: Client,
    preselected_agent: Option<String>,
    from: Option<String>,
) -> Result<()> {
    if !is_person_interactive(false) {
        bail!("name the agent and standby bound (`8h`, `30m`, `off`)");
    }
    #[cfg(not(unix))]
    {
        let _ = (client, preselected_agent, from);
        bail!("interactive standby picker runs only on macOS and Linux");
    }
    #[cfg(unix)]
    unix::run_standby_picker(&client, preselected_agent.as_deref(), from).await
}

/// Map a user `--tool` name or CLI alias onto a known runtime with a launch binding.
pub(crate) fn resolve_tool_spec(name: &str) -> Result<&'static RuntimeSpec> {
    let needle = name.trim().to_ascii_lowercase();
    let found = RUNTIMES.iter().find(|spec| {
        spec.launch_binding.is_some()
            && (spec.name == needle
                || spec.clis.iter().any(|cli| *cli == needle)
                || (needle == "claude" && spec.name == "claude-code"))
    });
    match found {
        Some(spec) => Ok(spec),
        None => {
            let names: Vec<&str> = RUNTIMES
                .iter()
                .filter(|s| s.launch_binding.is_some())
                .map(|s| s.name)
                .collect();
            bail!(
                "unknown guided-start tool `{name}`; supported tools are {}",
                names.join(", ")
            )
        }
    }
}

/// Pick the smart default index in the role list: first unheld role in
/// `[lead, implementer, reviewer]`, then any unheld role, else `No role`.
pub(crate) fn default_role_index(catalog: &[RoleDef], live_agents: &[AgentRecord]) -> usize {
    let is_held = |slug: &str| {
        live_agents
            .iter()
            .any(|a| a.status.is_live() && a.roles().contains(&slug))
    };
    for preferred in ["lead", "implementer", "reviewer"] {
        if let Some(pos) = catalog.iter().position(|r| r.role == preferred)
            && !is_held(preferred)
        {
            return pos;
        }
    }
    if let Some(pos) = catalog.iter().position(|r| !is_held(&r.role)) {
        return pos;
    }
    // Last entry is "No role".
    catalog.len()
}

/// Ended sessions in this project that held a role and can be brought back
/// directly from `agentdocker start`: filtered by `fixed_runtime` when set,
/// ordered newest ended first, deduplicated to one entry per name (the newest),
/// and capped at five.
pub(crate) fn bring_back_candidates(
    project_agents: &[AgentRecord],
    fixed_runtime: Option<&str>,
    windows: bool,
) -> Vec<AgentRecord> {
    let mut eligible: Vec<&AgentRecord> = project_agents
        .iter()
        .filter(|a| {
            !a.status.is_live()
                && a.spec.runtime != agentdocker_core::HUMAN_RUNTIME
                && !a.roles().is_empty()
                && fixed_runtime.is_none_or(|rt| a.spec.runtime == rt)
                && agentdocker_core::identity::can_bring_back_on(a, project_agents, windows)
        })
        .collect();
    eligible.sort_by(|a, b| {
        b.finished_at
            .unwrap_or(b.last_seen)
            .cmp(&a.finished_at.unwrap_or(a.last_seen))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut seen_names = BTreeSet::new();
    let mut out = Vec::new();
    for agent in eligible {
        if seen_names.insert(agent.spec.name.clone()) {
            out.push(agent.clone());
            if out.len() >= 5 {
                break;
            }
        }
    }
    out
}

/// An installed runtime offered in Step 2 of `agentdocker start`.
#[derive(Clone, Debug)]
pub(crate) struct ToolCandidate {
    pub spec: &'static RuntimeSpec,
    pub info: RuntimeInfo,
    pub wired: bool,
}

/// Prefer a wired tool from a different vendor than live holders of counterpart
/// roles (`reviewer` vs `lead`/`implementer`) for cross-vendor review by default.
pub(crate) fn default_tool_index(
    tools: &[ToolCandidate],
    chosen_role: Option<&str>,
    live_agents: &[AgentRecord],
) -> usize {
    let counterpart_vendors: Vec<&str> = live_agents
        .iter()
        .filter(|a| a.status.is_live() && a.spec.runtime != agentdocker_core::HUMAN_RUNTIME)
        .filter(|a| match chosen_role {
            Some("reviewer") => a
                .roles()
                .iter()
                .any(|r| *r == "lead" || *r == "implementer"),
            Some("lead" | "implementer") => a.roles().contains(&"reviewer"),
            _ => false,
        })
        .filter_map(|a| agentdocker_core::runtime::spec(&a.spec.runtime).map(|s| s.vendor))
        .collect();

    if !counterpart_vendors.is_empty() {
        if let Some(idx) = tools
            .iter()
            .position(|t| t.wired && !counterpart_vendors.contains(&t.spec.vendor))
        {
            return idx;
        }
        if let Some(idx) = tools
            .iter()
            .position(|t| !counterpart_vendors.contains(&t.spec.vendor))
        {
            return idx;
        }
    }
    tools.iter().position(|t| t.wired).unwrap_or(0)
}

/// Apply only the person's selection for a fresh launch. An explicit
/// permissions option wins as a whole, with no second, competing flag.
fn permission_args(runtime: &str, full: bool, args: &mut Vec<String>) -> Option<String> {
    let flag = agentdocker_core::access::full_access_flag(runtime)?;
    let options = agentdocker_core::access::options(runtime, args);
    if options.resume {
        return None;
    }
    if let Some(given) = options.conflict {
        return (full || options.full).then(|| given.to_owned());
    }
    if full {
        args.insert(0, flag.to_owned());
    }
    None
}

/// Prepare Claude Code launch arguments: ensure the AgentDocker development
/// channel flag is present unless the caller already passed it.
pub(crate) fn claude_launch_args(user_args: &[String]) -> Vec<String> {
    let mut out = user_args.to_vec();
    let has_channel = user_args.iter().any(|arg| {
        arg == "--dangerously-load-development-channels"
            || arg.starts_with("--dangerously-load-development-channels=")
    });
    if !has_channel {
        out.splice(
            0..0,
            [
                "--dangerously-load-development-channels".to_owned(),
                "server:agentdocker".to_owned(),
            ],
        );
    }
    out
}

/// Fold-in #2: extract `codex resume <uuid>` onto `Startup.resume` when a valid
/// UUID is given; otherwise return `CodexLaunchPlan::PlainExec` for bare
/// `codex resume` (so it passes through plain instead of passing `resume` as a
/// raw option ahead of the launcher's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexLaunchPlan {
    Managed {
        resume: Option<uuid::Uuid>,
        arguments: Vec<String>,
    },
    PlainExec {
        arguments: Vec<String>,
    },
}

pub(crate) fn plan_codex_launch(user_args: &[String]) -> CodexLaunchPlan {
    if let Some(first) = user_args.first()
        && first == "resume"
    {
        if let Some(second) = user_args.get(1)
            && let Ok(uuid) = uuid::Uuid::parse_str(second)
        {
            return CodexLaunchPlan::Managed {
                resume: Some(uuid),
                arguments: user_args[2..].to_vec(),
            };
        }
        return CodexLaunchPlan::PlainExec {
            arguments: user_args.to_vec(),
        };
    }
    CodexLaunchPlan::Managed {
        resume: None,
        arguments: user_args.to_vec(),
    }
}

/// Decoded keystroke from the raw terminal reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Backspace,
    Esc,
    CtrlC,
    Char(char),
    Other,
}

/// Decode bytes following an `0x1b` byte (CSI `[A`/`[B`/`[C`/`[D` or SS3 `OA`..`OD`).
pub(crate) fn decode_escape_tail(tail: &[u8]) -> Key {
    match tail {
        [] => Key::Esc,
        [b'[', b'A'] | [b'O', b'A'] => Key::Up,
        [b'[', b'B'] | [b'O', b'B'] => Key::Down,
        [b'[', b'C'] | [b'O', b'C'] => Key::Right,
        [b'[', b'D'] | [b'O', b'D'] => Key::Left,
        _ => Key::Other,
    }
}

/// Decode a single non-ESC byte from raw mode.
pub(crate) fn decode_single_byte(byte: u8) -> Key {
    match byte {
        0x03 => Key::CtrlC,
        b'\r' | b'\n' => Key::Enter,
        0x7f | 0x08 => Key::Backspace,
        b'k' => Key::Up,
        b'j' => Key::Down,
        b'h' => Key::Left,
        b'l' => Key::Right,
        0x20..=0x7e => Key::Char(byte as char),
        _ => Key::Other,
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    static WINCH_FLAG: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_sigwinch(_: libc::c_int) {
        WINCH_FLAG.store(true, Ordering::SeqCst);
    }

    struct WinchGuard {
        prev: libc::sigaction,
    }

    impl WinchGuard {
        fn install() -> Option<Self> {
            WINCH_FLAG.store(false, Ordering::SeqCst);
            // SAFETY: installing a minimal async-signal-safe `AtomicBool` setter
            // for `SIGWINCH` and saving the previous disposition to restore.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handle_sigwinch as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = 0; // Do not set SA_RESTART so poll() wakes on resize.
                let mut prev: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(libc::SIGWINCH, &action, &mut prev) == 0 {
                    Some(Self { prev })
                } else {
                    None
                }
            }
        }
    }

    impl Drop for WinchGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the previous `SIGWINCH` handler saved at install.
            unsafe {
                let _ = libc::sigaction(libc::SIGWINCH, &self.prev, std::ptr::null_mut());
            }
        }
    }

    struct PickerTerm {
        stdin_fd: libc::c_int,
        saved: libc::termios,
        active: bool,
        drawn_lines: usize,
        _winch: Option<WinchGuard>,
    }

    impl PickerTerm {
        fn enter() -> io::Result<Self> {
            let stdin_fd = io::stdin().as_raw_fd();
            // SAFETY: `saved` is populated by `tcgetattr` before `cfmakeraw`.
            let saved = unsafe {
                let mut saved: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(stdin_fd, &mut saved) < 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut raw = saved;
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(stdin_fd, libc::TCSANOW, &raw) < 0 {
                    return Err(io::Error::last_os_error());
                }
                saved
            };
            let _ = write!(io::stderr(), "\x1b[?25l");
            let _ = io::stderr().flush();
            Ok(Self {
                stdin_fd,
                saved,
                active: true,
                drawn_lines: 0,
                _winch: WinchGuard::install(),
            })
        }

        fn clear_drawn(&mut self) {
            if self.drawn_lines > 0 {
                let mut err = io::stderr();
                // Move up to top of picker block and erase to end of display.
                if self.drawn_lines > 1 {
                    let _ = write!(err, "\r\x1b[{}A\x1b[J", self.drawn_lines - 1);
                } else {
                    let _ = write!(err, "\r\x1b[J");
                }
                let _ = err.flush();
                self.drawn_lines = 0;
            }
        }

        fn width() -> usize {
            agentdocker_host::pty::window_size(io::stderr().as_raw_fd())
                .map(|(cols, _)| cols as usize)
                .unwrap_or(80)
                .max(20)
        }

        fn draw_lines(&mut self, lines: &[String]) {
            self.clear_drawn();
            let width = Self::width();
            let mut err = io::stderr();
            for (idx, line) in lines.iter().enumerate() {
                let clipped = clip_line(line, width);
                if idx + 1 < lines.len() {
                    let _ = write!(err, "\r\x1b[2K{clipped}\r\n");
                } else {
                    let _ = write!(err, "\r\x1b[2K{clipped}");
                }
            }
            let _ = err.flush();
            self.drawn_lines = lines.len();
        }

        /// Restore cooked terminal mode and clear picker lines explicitly
        /// (must be called before `exec`, which does not run `Drop`).
        fn finish(mut self) {
            self.restore();
        }

        fn restore(&mut self) {
            if !self.active {
                return;
            }
            self.clear_drawn();
            let _ = write!(io::stderr(), "\x1b[?25h");
            let _ = io::stderr().flush();
            // SAFETY: restoring original `termios` captured at `enter()`.
            unsafe {
                let _ = libc::tcsetattr(self.stdin_fd, libc::TCSANOW, &self.saved);
            }
            self.active = false;
        }

        /// Wait for one keystroke, returning `None` if `SIGWINCH` arrived so
        /// the caller immediately redraws at the new terminal size.
        fn read_key(&self) -> io::Result<Option<Key>> {
            let mut pfd = libc::pollfd {
                fd: self.stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: valid single-element `pollfd`; blocks until key or EINTR.
            let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
            if WINCH_FLAG.swap(false, Ordering::SeqCst) {
                return Ok(None);
            }
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(err);
            }
            let Some(first) = read_one_byte(self.stdin_fd)? else {
                return Ok(Some(Key::Esc));
            };
            if first != 0x1b {
                return Ok(Some(decode_single_byte(first)));
            }
            // Wait up to ESC_PREFIX_WAIT_MS (50 ms) for `[` or `O` so a split
            // arrow-key escape sequence never registers as a lone Esc.
            let mut tail = Vec::with_capacity(2);
            if poll_timeout(self.stdin_fd, ESC_PREFIX_WAIT_MS)
                && let Some(b1) = read_one_byte(self.stdin_fd)?
            {
                tail.push(b1);
                if (b1 == b'[' || b1 == b'O')
                    && poll_timeout(self.stdin_fd, ESC_PREFIX_WAIT_MS)
                    && let Some(b2) = read_one_byte(self.stdin_fd)?
                {
                    tail.push(b2);
                }
            }
            Ok(Some(decode_escape_tail(&tail)))
        }
    }

    impl Drop for PickerTerm {
        fn drop(&mut self) {
            self.restore();
        }
    }

    fn poll_timeout(fd: libc::c_int, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid stack `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    fn read_one_byte(fd: libc::c_int) -> io::Result<Option<u8>> {
        let mut byte = [0u8; 1];
        // SAFETY: reading one byte into stack buffer.
        let n = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else if n == 0 {
            Ok(None)
        } else {
            Ok(Some(byte[0]))
        }
    }

    fn clip_line(line: &str, max_cols: usize) -> String {
        // Count visible characters (skip ANSI CSI sequences) so color codes
        // never get sliced mid-escape.
        let mut out = String::with_capacity(line.len());
        let mut visible = 0usize;
        let mut chars = line.chars().peekable();
        let mut truncated = false;
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                out.push(ch);
                if chars.peek() == Some(&'[') {
                    out.push(chars.next().unwrap());
                    for esc_ch in chars.by_ref() {
                        out.push(esc_ch);
                        if ('@'..='~').contains(&esc_ch) {
                            break;
                        }
                    }
                }
                continue;
            }
            if visible + 1 >= max_cols {
                truncated = true;
                break;
            }
            out.push(ch);
            visible += 1;
        }
        if truncated {
            out.push('…');
            out.push_str("\x1b[0m");
        }
        out
    }

    enum MenuOutcome {
        Selected(usize),
        Back,
        Cancel,
        Hotkey(char),
    }

    fn run_menu(
        term: &mut PickerTerm,
        header: &[String],
        items: &[String],
        default_idx: usize,
        allow_back: bool,
        hotkeys: &[char],
        esc_label: &str,
    ) -> io::Result<MenuOutcome> {
        menu_with_notes(
            term,
            header,
            (items, &[]),
            default_idx,
            allow_back,
            hotkeys,
            esc_label,
        )
    }

    fn menu_with_notes(
        term: &mut PickerTerm,
        header: &[String],
        (items, notes): (&[String], &[String]),
        default_idx: usize,
        allow_back: bool,
        hotkeys: &[char],
        esc_label: &str,
    ) -> io::Result<MenuOutcome> {
        let mut selected = default_idx.min(items.len().saturating_sub(1));
        loop {
            let width = PickerTerm::width();
            let mut lines = Vec::with_capacity(header.len() + items.len() + 2);
            lines.extend(header.iter().cloned());
            for (idx, item) in items.iter().enumerate() {
                if idx == selected {
                    lines.push(format!("\x1b[1;36m❯ {item}\x1b[0m"));
                } else {
                    lines.push(format!("  {item}"));
                }
                if let Some(note) = notes.get(idx) {
                    // The scope of the choice must survive a narrow terminal.
                    for paragraph in note.lines() {
                        let mut part = String::new();
                        for word in paragraph.split_whitespace() {
                            if !part.is_empty() && part.len() + word.len() + 5 >= width {
                                lines.push(format!("    \x1b[2m{part}\x1b[0m"));
                                part.clear();
                            }
                            if !part.is_empty() {
                                part.push(' ');
                            }
                            part.push_str(word);
                        }
                        lines.push(format!("    \x1b[2m{part}\x1b[0m"));
                    }
                }
            }
            let hint = if allow_back {
                format!("↑/↓ move · Enter select · ← back · {esc_label}")
            } else {
                format!("↑/↓ move · Enter select · {esc_label}")
            };
            lines.push(format!("\x1b[2m{hint}\x1b[0m"));
            term.draw_lines(&lines);

            let Some(key) = term.read_key()? else {
                continue; // SIGWINCH -> redraw
            };
            match key {
                Key::Up => {
                    if selected == 0 {
                        selected = items.len().saturating_sub(1);
                    } else {
                        selected -= 1;
                    }
                }
                Key::Down => {
                    if !items.is_empty() {
                        selected = (selected + 1) % items.len();
                    }
                }
                Key::Enter => return Ok(MenuOutcome::Selected(selected)),
                Key::Left | Key::Backspace if allow_back => return Ok(MenuOutcome::Back),
                Key::Esc => return Ok(MenuOutcome::Cancel),
                Key::CtrlC => {
                    term.restore();
                    std::process::exit(130);
                }
                Key::Char(ch) if hotkeys.contains(&ch) => return Ok(MenuOutcome::Hotkey(ch)),
                _ => {}
            }
        }
    }

    fn discover_tools() -> Result<Vec<ToolCandidate>> {
        let mut roots = Roots::from_env();
        roots.versions = false;
        let inv = runtimes::inventory(&roots, "agentdocker")
            .context("cannot inspect installed agent tools")?;
        let mut out = Vec::new();
        for spec in RUNTIMES.iter().filter(|s| s.launch_binding.is_some()) {
            let Some(info) = inv.iter().find(|r| r.name == spec.name).cloned() else {
                continue;
            };
            if info.cli.is_none() {
                continue;
            }
            let wired = !info.mcp.needs_review() && (!spec.hooks || !info.hooks.needs_review());
            out.push(ToolCandidate { spec, info, wired });
        }
        Ok(out)
    }

    async fn fetch_project_context(
        client: &Client,
        project_selector: &str,
    ) -> Result<(Vec<AgentRecord>, Vec<AgentRecord>, Vec<RoleDef>)> {
        let all_agents = match client
            .call(&Request::List {
                all: true,
                project: Some(project_selector.to_owned()),
                labels: BTreeMap::new(),
            })
            .await?
        {
            Response::Agents { agents, .. } => agents,
            other => bail!("unexpected reply listing agents: {other:?}"),
        };
        let live_agents = all_agents
            .iter()
            .filter(|a| a.status.is_live() && a.spec.runtime != agentdocker_core::HUMAN_RUNTIME)
            .cloned()
            .collect();
        let roles = match client
            .call(&Request::RoleCatalog {
                project: Some(project_selector.to_owned()),
            })
            .await?
        {
            Response::RoleCatalog { roles } => roles,
            other => bail!("unexpected reply reading project roles: {other:?}"),
        };
        Ok((all_agents, live_agents, roles))
    }

    struct PendingLaunch {
        tool: ToolCandidate,
        project_root: String,
        role: Option<LaunchRole>,
        name: agentdocker_core::agent::LaunchName,
        standby_secs: Option<u64>,
        user_args: Vec<String>,
    }

    enum StartDecision {
        Done,
        StartPlain,
        BringBack(Box<(AgentRecord, Vec<AgentRecord>)>),
        Launch(Box<PendingLaunch>),
    }

    struct PlainFallback<'a> {
        runtime: &'a str,
        cli_name: &'a str,
        program: &'a Path,
        args: &'a [String],
    }

    /// Plain tool launch for `--from-shell` pass-throughs, Esc, muted projects,
    /// and pre-launch fail-open. Preserves `AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1`
    /// and `--dangerously-load-development-channels server:agentdocker` for
    /// Claude Code so upgrading `setup --shell` never loses idle terminal wake
    /// when the guided picker is skipped.
    fn exec_plain(runtime: Option<&str>, program: &Path, user_args: &[String]) -> Result<()> {
        let mut cmd = std::process::Command::new(program);
        if runtime == Some("claude-code") {
            cmd.env("AGENTDOCKER_CLAUDE_CHANNEL_INPUT", "1")
                .args(claude_launch_args(user_args));
        } else {
            cmd.args(user_args);
        }
        let error = cmd.exec();
        bail!("cannot start {}: {error}", program.display())
    }

    /// Shell-wrapper entry point (`agentdocker start --from-shell <tool> -- ...`):
    /// passes straight through to the real binary on non-interactive calls,
    /// non-allowlisted args, directories outside projects, muted projects, Esc,
    /// or any error before launching the tool. Once a managed launcher starts
    /// the tool, its exit is returned directly without re-launching plain.
    pub(super) async fn run_from_shell(
        client: Client,
        shell_tool: String,
        mut args: StartArgs,
    ) -> Result<()> {
        let roots = Roots::from_env();
        let (spec, cli_name, program) = match resolve_tool_spec(&shell_tool) {
            Ok(spec) => {
                let cli_name = spec.clis.first().copied().unwrap_or(spec.name).to_owned();
                let program =
                    runtimes::find_cli(spec, &roots).unwrap_or_else(|| PathBuf::from(&cli_name));
                (Some(spec), cli_name, program)
            }
            Err(_) => (None, shell_tool.clone(), PathBuf::from(&shell_tool)),
        };
        let Some(spec) = spec else {
            return exec_plain(None, &program, &args.arguments);
        };
        let runtime = Some(spec.name);
        if !is_person_interactive(args.no_guide)
            || !should_prompt_from_shell(spec.name, &args.arguments)
        {
            return exec_plain(runtime, &program, &args.arguments);
        }
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(_) => return exec_plain(runtime, &program, &args.arguments),
        };
        let found = project::discover(&cwd);
        if matches!(found.source, ProjectSource::Directory) {
            return exec_plain(runtime, &program, &args.arguments);
        }
        let home = dirs::home();
        if is_project_muted(&home, &found.root) {
            return exec_plain(runtime, &program, &args.arguments);
        }
        let plain_args = args.arguments.clone();
        args.tool = Some(spec.name.to_owned());
        args.from_shell = None;
        match run_start_flow(&client, args, true).await {
            Ok(StartDecision::Done) => Ok(()),
            Ok(StartDecision::StartPlain) => exec_plain(runtime, &program, &plain_args),
            Ok(StartDecision::BringBack(picked)) => {
                let (record, all_agents) = *picked;
                let current_project = crate::reconnect::current_project_id(&all_agents);
                crate::reconnect::reconnect_record(
                    &client,
                    record,
                    &all_agents,
                    current_project.as_ref(),
                    crate::reconnect::Options::default(),
                )
                .await
            }
            Ok(StartDecision::Launch(pending)) => {
                launch_selected_tool(
                    client,
                    *pending,
                    Some(PlainFallback {
                        runtime: spec.name,
                        cli_name: &cli_name,
                        program: &program,
                        args: &plain_args,
                    }),
                )
                .await
            }
            Err(err) => {
                eprintln!(
                    "AgentDocker: guided start unavailable ({err:#}); starting {cli_name} plain."
                );
                exec_plain(runtime, &program, &plain_args)
            }
        }
    }

    // The picker uses j, k, h and l for navigation. On an input line they
    // and every other printable character must be available literally.
    fn name_line(term: &mut PickerTerm, prompt: &str, notice: &str) -> Result<Option<String>> {
        let mut bytes = Vec::new();
        loop {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                term.draw_lines(&[notice.to_owned(), format!("{prompt} {text}▏")]);
            }
            match read_one_byte(term.stdin_fd) {
                Ok(Some(3)) => {
                    term.restore();
                    std::process::exit(130);
                }
                Ok(None | Some(4 | 27)) => return Ok(None),
                Ok(Some(b'\r' | b'\n')) => return Ok(Some(String::from_utf8(bytes)?)),
                Ok(Some(8 | 127)) => {
                    bytes.pop();
                    while std::str::from_utf8(&bytes).is_err() {
                        bytes.pop();
                    }
                }
                Ok(Some(byte @ 32..)) if bytes.len() < 512 => {
                    bytes.push(byte);
                    if let Err(error) = std::str::from_utf8(&bytes)
                        && error.error_len().is_some()
                    {
                        bytes.truncate(error.valid_up_to());
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    // This is a suggestion, never a reservation. Register allocates the
    // final spelling with all live sessions in the daemon's registry.
    async fn choose_name(
        client: &Client,
        runtime: &str,
        role: Option<&LaunchRole>,
        typed: Option<&str>,
        mut term: Option<&mut PickerTerm>,
    ) -> Result<Option<agentdocker_core::agent::LaunchName>> {
        use agentdocker_core::agent::{LaunchName, available_name, check_name};
        let mut default = LaunchName::for_start(runtime, role.map(|r| r.role.as_str()), None);
        // A role may itself be an address such as "all".
        if check_name(&default.base).is_err() {
            default.base.push_str("-2");
        }
        async fn live_names(client: &Client) -> Result<std::collections::BTreeSet<String>> {
            let Response::Agents { agents, .. } = client
                .call(&Request::List {
                    all: false,
                    project: None,
                    labels: BTreeMap::new(),
                })
                .await?
            else {
                bail!("unexpected reply listing live sessions");
            };
            Ok(agents
                .into_iter()
                .filter(|a| a.status.is_live())
                .map(|a| a.spec.name)
                .collect())
        }
        let mut notice = String::new();
        loop {
            let name = match (typed, term.as_deref_mut()) {
                (Some(name), _) => name.to_owned(),
                (None, Some(term)) => {
                    let live = live_names(client).await?;
                    let suggested = available_name(&default.base, |s| live.contains(s));
                    let Some(name) = name_line(term, &format!("Name [{suggested}]"), &notice)?
                    else {
                        return Ok(None);
                    };
                    if name.is_empty() {
                        return Ok(Some(default));
                    }
                    name
                }
                (None, None) => return Ok(Some(default)),
            };
            // Another terminal could have taken the typed name while the
            // line was open. Check again before handing the tool the TTY.
            let live = live_names(client).await?;
            notice = if let Err(reason) = check_name(&name) {
                reason.to_owned()
            } else if live.contains(&name) {
                format!(
                    "{name} is held by a live session; {} is free",
                    available_name(&name, |s| live.contains(s))
                )
            } else {
                return Ok(Some(LaunchName {
                    base: name,
                    generated: false,
                }));
            };
            if typed.is_some() {
                bail!("{notice}");
            }
        }
    }

    pub(super) async fn start_named(client: Client, args: StartArgs) -> Result<()> {
        let spec = resolve_tool_spec(args.tool.as_deref().expect("explicit tool"))?;
        let tool = discover_tools()?
            .into_iter()
            .find(|t| t.spec.name == spec.name)
            .with_context(|| format!("{} is not installed on PATH", spec.label))?;
        ensure!(
            tool.wired,
            "run agentdocker setup before starting {} without the guide",
            spec.label
        );
        let name = choose_name(&client, spec.name, None, args.name.as_deref(), None)
            .await?
            .expect("explicit name");
        let project_root = project::discover(&std::env::current_dir()?)
            .root
            .display()
            .to_string();
        launch_selected_tool(
            client,
            PendingLaunch {
                tool,
                project_root,
                role: None,
                name,
                standby_secs: None,
                user_args: args.arguments,
            },
            None,
        )
        .await
    }

    pub(super) async fn run_start_interactive(client: Client, args: StartArgs) -> Result<()> {
        match run_start_flow(&client, args, false).await? {
            StartDecision::Launch(pending) => {
                launch_selected_tool(client, *pending, None).await?;
            }
            StartDecision::BringBack(picked) => {
                let (record, all_agents) = *picked;
                let current_project = crate::reconnect::current_project_id(&all_agents);
                crate::reconnect::reconnect_record(
                    &client,
                    record,
                    &all_agents,
                    current_project.as_ref(),
                    crate::reconnect::Options::default(),
                )
                .await?;
            }
            StartDecision::Done | StartDecision::StartPlain => {}
        }
        Ok(())
    }

    async fn run_start_flow(
        client: &Client,
        args: StartArgs,
        from_shell: bool,
    ) -> Result<StartDecision> {
        let cwd = std::env::current_dir().context("cannot read the current directory")?;
        let found = project::discover(&cwd);
        let project_root = found.root.display().to_string();
        let project_name = found
            .root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&project_root)
            .to_owned();
        let esc_label = if from_shell {
            "Esc start plain"
        } else {
            "Esc cancel"
        };
        let cancel_decision = || {
            if from_shell {
                StartDecision::StartPlain
            } else {
                StartDecision::Done
            }
        };

        let (mut all_project_agents, mut live_agents, catalog) =
            fetch_project_context(client, &project_root).await?;
        let mut tools = discover_tools()?;
        let fixed_tool = match &args.tool {
            Some(name) => {
                let spec = resolve_tool_spec(name)?;
                let found_tool = tools
                    .iter()
                    .find(|t| t.spec.name == spec.name)
                    .cloned()
                    .with_context(|| format!("{} is not installed on PATH", spec.label))?;
                Some(found_tool)
            }
            None => None,
        };
        ensure!(
            !tools.is_empty(),
            "no supported terminal agent CLI (claude, codex, agy) was found on PATH"
        );

        let mut term = PickerTerm::enter().context("cannot open interactive terminal menu")?;

        // State machine supporting clean Back navigation across every step.
        let mut chosen_role: Option<Option<LaunchRole>> = None;
        let mut chosen_tool: Option<ToolCandidate> = fixed_tool.clone();
        let mut chosen_standby: Option<u64> = None;

        enum Step {
            Role,
            ReplaceOrShare(String, Vec<AgentRecord>),
            Tool,
            Setup(ToolCandidate),
            Permissions(ToolCandidate),
            Standby(ToolCandidate, bool),
            Launch(ToolCandidate, bool),
        }

        let mut step = Step::Role;
        loop {
            match std::mem::replace(&mut step, Step::Role) {
                Step::Role => {
                    let bring_back = bring_back_candidates(
                        if args.name.is_some() {
                            &[]
                        } else {
                            &all_project_agents
                        },
                        fixed_tool.as_ref().map(|t| t.spec.name),
                        cfg!(windows),
                    );
                    let roleless: Vec<&AgentRecord> = live_agents
                        .iter()
                        .filter(|a| a.roles().is_empty())
                        .collect();
                    let mut header = vec![format!(
                        "\x1b[1mAgentDocker · {project_name}\x1b[0m  —  Step 1: {}",
                        if bring_back.is_empty() {
                            "Role for this session"
                        } else {
                            "Bring back a session, or pick a role for a new one"
                        }
                    )];
                    let mut hotkeys = Vec::new();
                    if !roleless.is_empty() {
                        let names: Vec<&str> =
                            roleless.iter().map(|a| a.spec.name.as_str()).collect();
                        header.push(format!(
                            "\x1b[33m! {} joined with no role — press r to give one a role, or pick below to start a new session\x1b[0m",
                            names.join(", ")
                        ));
                        hotkeys.push('r');
                    }
                    let now = chrono::Utc::now();
                    let mut items: Vec<String> = bring_back
                        .iter()
                        .map(|a| {
                            let roles_text = a.roles().join(", ");
                            let tool_label = agentdocker_core::runtime::spec(&a.spec.runtime)
                                .map(|s| s.label)
                                .unwrap_or(a.spec.runtime.as_str());
                            let ended_when = agentdocker_core::journal::ago(
                                now,
                                a.finished_at.unwrap_or(a.last_seen),
                            );
                            format!(
                                "Bring back {}  \x1b[2m({roles_text} · {tool_label} · ended {ended_when})\x1b[0m",
                                a.spec.name
                            )
                        })
                        .collect();
                    items.extend(catalog.iter().map(|r| {
                        let holders: Vec<&str> = live_agents
                            .iter()
                            .filter(|a| a.roles().contains(&r.role.as_str()))
                            .map(|a| a.spec.name.as_str())
                            .collect();
                        if holders.is_empty() {
                            if r.description.is_empty() {
                                r.name.clone()
                            } else {
                                format!("{}  \x1b[2m— {}\x1b[0m", r.name, r.description)
                            }
                        } else {
                            format!(
                                "{}  \x1b[33m(held by {})\x1b[0m",
                                r.name,
                                holders.join(", ")
                            )
                        }
                    }));
                    let no_role_idx = bring_back.len() + catalog.len();
                    items.push("No role".to_owned());
                    let mute_idx = if from_shell {
                        items.push("Start plain (don't ask again in this project)".to_owned());
                        Some(items.len() - 1)
                    } else {
                        None
                    };
                    let default_idx = if bring_back.is_empty() {
                        default_role_index(&catalog, &live_agents)
                    } else {
                        0
                    };
                    match run_menu(
                        &mut term,
                        &header,
                        &items,
                        default_idx,
                        false,
                        &hotkeys,
                        esc_label,
                    )? {
                        MenuOutcome::Cancel => {
                            term.finish();
                            return Ok(cancel_decision());
                        }
                        MenuOutcome::Hotkey('r') => {
                            let assigned = assign_role_for_live_session(
                                &mut term,
                                client,
                                &live_agents,
                                &catalog,
                                true,
                            )
                            .await?;
                            if assigned {
                                let (refreshed_all, refreshed_live, _) =
                                    fetch_project_context(client, &project_root).await?;
                                all_project_agents = refreshed_all;
                                live_agents = refreshed_live;
                            }
                            step = Step::Role;
                        }
                        MenuOutcome::Selected(idx) => {
                            if idx < bring_back.len() {
                                term.finish();
                                return Ok(StartDecision::BringBack(Box::new((
                                    bring_back[idx].clone(),
                                    all_project_agents,
                                ))));
                            }
                            if Some(idx) == mute_idx {
                                term.finish();
                                match mute_project(&dirs::home(), &found.root) {
                                    Ok(()) => eprintln!(
                                        "AgentDocker: muted guided shell start in this project (re-enable with `agentdocker start --unmute`)."
                                    ),
                                    Err(err) => eprintln!(
                                        "AgentDocker: could not save mute preference ({err:#}); starting plain."
                                    ),
                                }
                                return Ok(StartDecision::StartPlain);
                            }
                            if idx == no_role_idx {
                                chosen_role = Some(None);
                                step = match &fixed_tool {
                                    Some(tool) => {
                                        if tool.wired {
                                            Step::Permissions(tool.clone())
                                        } else {
                                            Step::Setup(tool.clone())
                                        }
                                    }
                                    None => Step::Tool,
                                };
                            } else {
                                let role = catalog[idx - bring_back.len()].role.clone();
                                let holders: Vec<AgentRecord> = live_agents
                                    .iter()
                                    .filter(|a| a.roles().contains(&role.as_str()))
                                    .cloned()
                                    .collect();
                                if holders.is_empty() {
                                    chosen_role = Some(Some(LaunchRole {
                                        role,
                                        replace: Vec::new(),
                                    }));
                                    step = match &fixed_tool {
                                        Some(tool) => {
                                            if tool.wired {
                                                Step::Permissions(tool.clone())
                                            } else {
                                                Step::Setup(tool.clone())
                                            }
                                        }
                                        None => Step::Tool,
                                    };
                                } else {
                                    step = Step::ReplaceOrShare(role, holders);
                                }
                            }
                        }
                        MenuOutcome::Back | MenuOutcome::Hotkey(_) => {}
                    }
                }
                Step::ReplaceOrShare(role, holders) => {
                    let names: Vec<&str> = holders.iter().map(|a| a.spec.name.as_str()).collect();
                    let header = vec![format!(
                        "\x1b[1m{role}\x1b[0m is currently held by {}",
                        names.join(", ")
                    )];
                    let items = vec![
                        format!(
                            "Replace {} (moves {role} to this session)",
                            names.join(", ")
                        ),
                        format!("Share {role} with {}", names.join(", ")),
                        "Back".to_owned(),
                    ];
                    let default_idx = if holders.len() == 1 { 0 } else { 1 };
                    match run_menu(
                        &mut term,
                        &header,
                        &items,
                        default_idx,
                        true,
                        &[],
                        esc_label,
                    )? {
                        MenuOutcome::Cancel => {
                            term.finish();
                            return Ok(cancel_decision());
                        }
                        MenuOutcome::Back | MenuOutcome::Selected(2) => {
                            step = Step::Role;
                        }
                        MenuOutcome::Selected(0) => {
                            chosen_role = Some(Some(LaunchRole {
                                role,
                                replace: holders.iter().map(|h| h.id.clone()).collect(),
                            }));
                            step = match &fixed_tool {
                                Some(tool) => {
                                    if tool.wired {
                                        Step::Permissions(tool.clone())
                                    } else {
                                        Step::Setup(tool.clone())
                                    }
                                }
                                None => Step::Tool,
                            };
                        }
                        MenuOutcome::Selected(1) => {
                            chosen_role = Some(Some(LaunchRole {
                                role,
                                replace: Vec::new(),
                            }));
                            step = match &fixed_tool {
                                Some(tool) => {
                                    if tool.wired {
                                        Step::Permissions(tool.clone())
                                    } else {
                                        Step::Setup(tool.clone())
                                    }
                                }
                                None => Step::Tool,
                            };
                        }
                        MenuOutcome::Hotkey(_) | MenuOutcome::Selected(_) => {
                            step = Step::ReplaceOrShare(role, holders);
                        }
                    }
                }
                Step::Tool => {
                    let role_slug = chosen_role
                        .as_ref()
                        .and_then(|r| r.as_ref())
                        .map(|lr| lr.role.as_str());
                    let role_label = role_slug.unwrap_or("no role");
                    let header = vec![format!(
                        "\x1b[1mAgentDocker · {project_name}\x1b[0m  —  Step 2: Tool ({role_label})"
                    )];
                    let items: Vec<String> = tools
                        .iter()
                        .map(|t| {
                            let status = if t.wired {
                                "\x1b[32mwired\x1b[0m".to_owned()
                            } else {
                                "\x1b[33mneeds setup\x1b[0m".to_owned()
                            };
                            let tier = if t.info.support_tier != SupportTier::Supported {
                                format!(" · {}", t.info.support_label())
                            } else {
                                String::new()
                            };
                            format!("{} ({})  [{status}{tier}]", t.spec.label, t.spec.vendor)
                        })
                        .collect();
                    let default_idx = default_tool_index(&tools, role_slug, &live_agents);
                    match run_menu(
                        &mut term,
                        &header,
                        &items,
                        default_idx,
                        true,
                        &[],
                        esc_label,
                    )? {
                        MenuOutcome::Cancel => {
                            term.finish();
                            return Ok(cancel_decision());
                        }
                        MenuOutcome::Back => {
                            step = Step::Role;
                        }
                        MenuOutcome::Selected(idx) => {
                            let tool = tools[idx].clone();
                            chosen_tool = Some(tool.clone());
                            if !tool.wired {
                                step = Step::Setup(tool);
                            } else {
                                step = Step::Permissions(tool);
                            }
                        }
                        MenuOutcome::Hotkey(_) => {}
                    }
                }
                Step::Setup(tool) => {
                    let planned = crate::setup::guided::preview_runtime_setup(tool.spec.name)
                        .unwrap_or_default();
                    let mut header = vec![format!(
                        "\x1b[1m{} is not yet wired into AgentDocker\x1b[0m",
                        tool.spec.label
                    )];
                    if planned.is_empty() {
                        header.push("Setup will verify and apply AgentDocker's wiring.".to_owned());
                    } else {
                        header.push(
                            "Planned changes (undoable via `agentdocker setup --undo`):".to_owned(),
                        );
                        for (channel, action, path) in &planned {
                            header.push(format!("  • {channel}: {action} ({path})"));
                        }
                    }
                    let items = vec!["Apply setup and continue".to_owned(), "Back".to_owned()];
                    match run_menu(&mut term, &header, &items, 0, true, &[], esc_label)? {
                        MenuOutcome::Cancel => {
                            term.finish();
                            return Ok(cancel_decision());
                        }
                        MenuOutcome::Back | MenuOutcome::Selected(1) => {
                            step = if fixed_tool.is_some() {
                                Step::Role
                            } else {
                                Step::Tool
                            };
                        }
                        MenuOutcome::Selected(0) => {
                            term.clear_drawn();
                            let plan_id =
                                crate::setup::guided::apply_runtime_setup(tool.spec.name)?;
                            let _ = write!(
                                io::stderr(),
                                "\rAgentDocker: wired {} (receipt {plan_id}).\r\n",
                                tool.spec.label
                            );
                            let _ = io::stderr().flush();
                            tools = discover_tools()?;
                            let refreshed = tools
                                .iter()
                                .find(|t| t.spec.name == tool.spec.name)
                                .cloned()
                                .unwrap_or(tool);
                            chosen_tool = Some(refreshed.clone());
                            step = Step::Permissions(refreshed);
                        }
                        MenuOutcome::Hotkey(_) | MenuOutcome::Selected(_) => {
                            step = Step::Setup(tool);
                        }
                    }
                }
                Step::Permissions(tool) => {
                    let runtime = tool.spec.name;
                    let Some(flag) =
                        agentdocker_core::access::full_access_flag(runtime).filter(|_| {
                            !agentdocker_core::access::options(runtime, &args.arguments).resume
                        })
                    else {
                        step = Step::Standby(tool, false);
                        continue;
                    };
                    let label = tool.spec.label;
                    let program = tool.spec.clis.first().copied().unwrap_or(runtime);
                    let sandbox = if runtime == "codex" {
                        " Codex runs without its sandbox."
                    } else {
                        ""
                    };
                    let header = [format!(
                        "\x1b[1mAgentDocker · {project_name}\x1b[0m  —  Step 3: Permissions"
                    )];
                    let choices = [
                        "Ask before acting".to_owned(),
                        "Full access".to_owned(),
                        "Back".to_owned(),
                    ];
                    let notes = [
                        format!(
                            "{label} asks before it runs commands or changes files, by its own settings."
                        ),
                        format!(
                            "{label} can run commands and change files, in this project and outside it, without asking you.{sandbox}\nStarts {program} with {flag}."
                        ),
                    ];
                    // Enter always means Ask, including after Back. Nothing
                    // has touched the arguments a plain fallback will use.
                    step = match menu_with_notes(
                        &mut term,
                        &header,
                        (&choices, &notes),
                        0,
                        true,
                        &[],
                        esc_label,
                    )? {
                        MenuOutcome::Cancel => {
                            term.finish();
                            return Ok(cancel_decision());
                        }
                        MenuOutcome::Back | MenuOutcome::Selected(2) => {
                            if fixed_tool.is_some() {
                                Step::Role
                            } else {
                                Step::Tool
                            }
                        }
                        MenuOutcome::Selected(1) => Step::Standby(tool, true),
                        _ => Step::Standby(tool, false),
                    };
                }
                Step::Standby(tool, full) => {
                    if tool.spec.standby {
                        let default_span =
                            crate::format::span_secs(agentdocker_core::agent::STANDBY_LAUNCH_SECS);
                        let header = vec![format!(
                            "\x1b[1mAgentDocker · {project_name}\x1b[0m  —  Step 4: Idle wake ({})",
                            tool.spec.label
                        )];
                        let items = vec![
                            format!(
                                "Live terminal channel + {default_span} standby fallback (recommended)"
                            ),
                            "Live terminal channel (standby fallback off)".to_owned(),
                            "Back".to_owned(),
                        ];
                        match run_menu(&mut term, &header, &items, 0, true, &[], esc_label)? {
                            MenuOutcome::Cancel => {
                                term.finish();
                                return Ok(cancel_decision());
                            }
                            MenuOutcome::Back | MenuOutcome::Selected(2) => {
                                step = if agentdocker_core::access::full_access_flag(tool.spec.name)
                                    .is_some()
                                    && !agentdocker_core::access::options(
                                        tool.spec.name,
                                        &args.arguments,
                                    )
                                    .resume
                                {
                                    Step::Permissions(tool)
                                } else if fixed_tool.is_some() {
                                    Step::Role
                                } else {
                                    Step::Tool
                                };
                            }
                            MenuOutcome::Selected(0) => {
                                chosen_standby = Some(agentdocker_core::agent::STANDBY_LAUNCH_SECS);
                                step = Step::Launch(tool, full);
                            }
                            MenuOutcome::Selected(1) => {
                                chosen_standby = Some(0);
                                step = Step::Launch(tool, full);
                            }
                            MenuOutcome::Hotkey(_) | MenuOutcome::Selected(_) => {
                                step = Step::Standby(tool, full);
                            }
                        }
                    } else {
                        chosen_standby = None;
                        step = Step::Launch(tool, full);
                    }
                }
                Step::Launch(tool, full) => {
                    let launch_role = chosen_role.flatten();
                    let Some(name) = choose_name(
                        client,
                        tool.spec.name,
                        launch_role.as_ref(),
                        args.name.as_deref(),
                        Some(&mut term),
                    )
                    .await?
                    else {
                        term.finish();
                        return Ok(cancel_decision());
                    };
                    // Always restore cooked mode and clear picker BEFORE exec/spawn.
                    term.finish();
                    let mut user_args = args.arguments;
                    if let Some(flag) = permission_args(tool.spec.name, full, &mut user_args) {
                        eprintln!(
                            "You gave {flag} after --, so the Permissions choice was not applied."
                        );
                    }
                    let _ = chosen_tool;
                    return Ok(StartDecision::Launch(Box::new(PendingLaunch {
                        tool,
                        project_root,
                        role: launch_role,
                        name,
                        standby_secs: chosen_standby,
                        user_args,
                    })));
                }
            }
        }
    }

    async fn launch_selected_tool(
        client: Client,
        pending: PendingLaunch,
        fail_open: Option<PlainFallback<'_>>,
    ) -> Result<()> {
        let PendingLaunch {
            tool,
            project_root,
            role,
            name,
            standby_secs,
            user_args,
        } = pending;
        let role_note = role
            .as_ref()
            .map(|r| format!(" as {}", r.role))
            .unwrap_or_default();
        match (tool.spec.name, tool.spec.launch_binding) {
            ("antigravity", Some(LaunchBinding::ExecPid)) => {
                let bound = standby_secs.unwrap_or(agentdocker_core::agent::STANDBY_LAUNCH_SECS);
                let prepared = match crate::agy::prepare_guided(
                    bound,
                    user_args,
                    Some(project_root),
                    role,
                    name,
                ) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        if let Some(fallback) = fail_open {
                            eprintln!(
                                "AgentDocker: guided start unavailable ({err:#}); starting {} plain.",
                                fallback.cli_name
                            );
                            return exec_plain(
                                Some(fallback.runtime),
                                fallback.program,
                                fallback.args,
                            );
                        }
                        return Err(err);
                    }
                };
                eprintln!(
                    "AgentDocker: starting Antigravity CLI{role_note} with live terminal channel."
                );
                crate::agy::run_prepared_guided(client, prepared).await
            }
            ("claude-code", Some(LaunchBinding::ExecPid)) => {
                let program = match tool.info.cli.as_deref().map(PathBuf::from) {
                    Some(program) => program,
                    None => {
                        let err = anyhow::anyhow!("Claude Code CLI path unavailable");
                        if let Some(fallback) = fail_open {
                            eprintln!(
                                "AgentDocker: guided start unavailable ({err:#}); starting {} plain.",
                                fallback.cli_name
                            );
                            return exec_plain(
                                Some(fallback.runtime),
                                fallback.program,
                                fallback.args,
                            );
                        }
                        return Err(err);
                    }
                };
                let launch_args = claude_launch_args(&user_args);
                let recorded_command =
                    agentdocker_host::provider_input::sanitize_claude_launch_command(
                        &program, &user_args,
                    );
                {
                    let prepare_result: Result<()> = async {
                        let pid = std::process::id();
                        let born = agentdocker_host::procinfo::start_time(pid)
                            .context("this process's start time cannot be read")?;
                        client
                            .call(&Request::PrepareLaunch {
                                from: HUMAN.into(),
                                project: Some(project_root),
                                pid,
                                born,
                                role,
                                name: Some(name),
                                standby_secs: None,
                                command: recorded_command,
                                allow_agentdocker_tools: false,
                            })
                            .await?;
                        Ok(())
                    }
                    .await;
                    if let Err(err) = prepare_result {
                        if let Some(fallback) = fail_open {
                            eprintln!(
                                "AgentDocker: guided start unavailable ({err:#}); starting {} plain.",
                                fallback.cli_name
                            );
                            return exec_plain(
                                Some(fallback.runtime),
                                fallback.program,
                                fallback.args,
                            );
                        }
                        return Err(err);
                    }
                }
                eprintln!(
                    "AgentDocker: starting Claude Code{role_note} with live channel input enabled."
                );
                let error = std::process::Command::new(&program)
                    .env("AGENTDOCKER_CLAUDE_CHANNEL_INPUT", "1")
                    .args(&launch_args)
                    .exec();
                bail!("cannot start {}: {error}", program.display())
            }
            ("codex", Some(LaunchBinding::OwnedLauncher)) => match plan_codex_launch(&user_args) {
                CodexLaunchPlan::Managed { resume, arguments } => {
                    let program = match agentdocker_host::codex_binary::native_codex_on_path() {
                        Ok(program) => program,
                        Err(err) => {
                            let err = anyhow::anyhow!("cannot locate native Codex: {err:?}");
                            if let Some(fallback) = fail_open {
                                eprintln!(
                                    "AgentDocker: guided start unavailable ({err:#}); starting {} plain.",
                                    fallback.cli_name
                                );
                                return exec_plain(
                                    Some(fallback.runtime),
                                    fallback.program,
                                    fallback.args,
                                );
                            }
                            return Err(err);
                        }
                    };
                    eprintln!(
                        "AgentDocker: starting Codex{role_note} with native live message receiver."
                    );
                    let codex_args =
                        crate::codex_input::external::launch::Args::new(program, None, arguments)
                            .with_resume(resume)
                            .with_role(role)
                            .with_start_name(name);
                    crate::codex_input::external::launch::run(client, codex_args).await
                }
                CodexLaunchPlan::PlainExec { arguments } => {
                    let program = tool
                        .info
                        .cli
                        .as_deref()
                        .map(PathBuf::from)
                        .context("Codex CLI path unavailable")?;
                    if let Some(dropped) = &role {
                        eprintln!(
                            "AgentDocker: starting plain `codex resume` — chosen role `{}` was not applied (pass a session UUID to resume with live receiver and role, or run `agentdocker role` after it starts).",
                            dropped.role
                        );
                    } else {
                        eprintln!(
                            "AgentDocker: starting plain `codex resume` (pass a session UUID to resume with live receiver)."
                        );
                    }
                    let error = std::process::Command::new(&program).args(&arguments).exec();
                    bail!("cannot start {}: {error}", program.display())
                }
            },
            (other, _) => bail!("guided launch is not implemented for runtime `{other}`"),
        }
    }

    async fn assign_role_for_live_session(
        term: &mut PickerTerm,
        client: &Client,
        live_agents: &[AgentRecord],
        catalog: &[RoleDef],
        only_roleless: bool,
    ) -> Result<bool> {
        let candidates: Vec<&AgentRecord> = if only_roleless {
            live_agents
                .iter()
                .filter(|a| a.roles().is_empty())
                .collect()
        } else {
            live_agents.iter().collect()
        };
        if candidates.is_empty() {
            return Ok(false);
        }
        let target = if candidates.len() == 1 {
            candidates[0].clone()
        } else {
            let header = vec!["\x1b[1mPick a live session to assign a role\x1b[0m".to_owned()];
            let items: Vec<String> = candidates
                .iter()
                .map(|a| {
                    let current = match a.roles().as_slice() {
                        [] => "no role".to_owned(),
                        rs => rs.join(", "),
                    };
                    format!("{}  [{} · {current}]", a.spec.name, a.spec.runtime)
                })
                .collect();
            match run_menu(term, &header, &items, 0, true, &[], "Esc cancel")? {
                MenuOutcome::Selected(idx) => candidates[idx].clone(),
                _ => return Ok(false),
            }
        };
        pick_and_apply_role_for_agent(term, client, &target, live_agents, catalog).await
    }

    async fn pick_and_apply_role_for_agent(
        term: &mut PickerTerm,
        client: &Client,
        target: &AgentRecord,
        live_agents: &[AgentRecord],
        catalog: &[RoleDef],
    ) -> Result<bool> {
        let current_roles: Vec<String> = target.roles().into_iter().map(str::to_owned).collect();
        let current_label = if current_roles.is_empty() {
            "no role".to_owned()
        } else {
            current_roles.join(", ")
        };
        let header = vec![format!(
            "\x1b[1mRole for {}\x1b[0m  (currently: {current_label})",
            target.spec.name
        )];
        let mut items: Vec<String> = catalog
            .iter()
            .map(|r| {
                let holders: Vec<&str> = live_agents
                    .iter()
                    .filter(|a| a.id != target.id && a.roles().contains(&r.role.as_str()))
                    .map(|a| a.spec.name.as_str())
                    .collect();
                if holders.is_empty() {
                    r.name.clone()
                } else {
                    format!(
                        "{}  \x1b[33m(held by {})\x1b[0m",
                        r.name,
                        holders.join(", ")
                    )
                }
            })
            .collect();
        items.push("No role (clear)".to_owned());
        let default_idx = default_role_index(catalog, live_agents);
        let selected_idx =
            match run_menu(term, &header, &items, default_idx, true, &[], "Esc cancel")? {
                MenuOutcome::Selected(idx) => idx,
                _ => return Ok(false),
            };
        let (add, remove, replace) = if selected_idx == catalog.len() {
            (Vec::new(), current_roles, Vec::new())
        } else {
            let role = catalog[selected_idx].role.clone();
            let other_holders: Vec<&AgentRecord> = live_agents
                .iter()
                .filter(|a| a.id != target.id && a.roles().contains(&role.as_str()))
                .collect();
            let replace: Vec<AgentId> = if other_holders.is_empty() {
                Vec::new()
            } else {
                let names: Vec<&str> = other_holders.iter().map(|a| a.spec.name.as_str()).collect();
                let sub_header = vec![format!(
                    "\x1b[1m{role}\x1b[0m is currently held by {}",
                    names.join(", ")
                )];
                let sub_items = vec![
                    format!(
                        "Replace {} (moves {role} to {})",
                        names.join(", "),
                        target.spec.name
                    ),
                    format!("Share {role} with {}", names.join(", ")),
                    "Cancel".to_owned(),
                ];
                let sub_default = if other_holders.len() == 1 { 0 } else { 1 };
                match run_menu(
                    term,
                    &sub_header,
                    &sub_items,
                    sub_default,
                    true,
                    &[],
                    "Esc cancel",
                )? {
                    MenuOutcome::Selected(0) => {
                        other_holders.iter().map(|a| a.id.clone()).collect()
                    }
                    MenuOutcome::Selected(1) => Vec::new(),
                    _ => return Ok(false),
                }
            };
            let remove: Vec<String> = current_roles.into_iter().filter(|r| r != &role).collect();
            (vec![role], remove, replace)
        };
        let response = client
            .call(&Request::RoleAssign {
                from: HUMAN.into(),
                agent: target.id.to_string(),
                add,
                remove,
                replace,
            })
            .await?;
        if let Response::Agent { agent } = response {
            term.clear_drawn();
            match agent.roles().as_slice() {
                [] => {
                    let _ = write!(io::stderr(), "\r{} holds no role\r\n", agent.spec.name);
                }
                roles => {
                    let _ = write!(
                        io::stderr(),
                        "\r{} holds {}\r\n",
                        agent.spec.name,
                        roles.join(", ")
                    );
                }
            }
            let _ = io::stderr().flush();
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn run_role_picker(
        client: &Client,
        preselected_agent: Option<&str>,
    ) -> Result<()> {
        let cwd = std::env::current_dir().context("cannot read the current directory")?;
        let found = project::discover(&cwd);
        let project_root = found.root.display().to_string();
        let (_, live_agents, catalog) = fetch_project_context(client, &project_root).await?;
        ensure!(
            !live_agents.is_empty(),
            "no live agent sessions in this project; start one with `agentdocker start`"
        );
        let mut term = PickerTerm::enter().context("cannot open interactive terminal menu")?;
        if let Some(agent_ref) = preselected_agent {
            let target = match client
                .call(&Request::Inspect {
                    agent: agent_ref.to_owned(),
                })
                .await?
            {
                Response::Agent { agent } => agent,
                other => bail!("cannot inspect {agent_ref}: {other:?}"),
            };
            let _ =
                pick_and_apply_role_for_agent(&mut term, client, &target, &live_agents, &catalog)
                    .await?;
        } else {
            let _ = assign_role_for_live_session(&mut term, client, &live_agents, &catalog, false)
                .await?;
        }
        term.finish();
        Ok(())
    }

    pub(super) async fn run_standby_picker(
        client: &Client,
        preselected_agent: Option<&str>,
        from: Option<String>,
    ) -> Result<()> {
        let cwd = std::env::current_dir().context("cannot read the current directory")?;
        let found = project::discover(&cwd);
        let project_root = found.root.display().to_string();
        let (_, live_agents, _) = fetch_project_context(client, &project_root).await?;
        let standby_agents: Vec<AgentRecord> = live_agents
            .into_iter()
            .filter(|a| {
                agentdocker_core::runtime::spec(&a.spec.runtime).is_some_and(|spec| spec.standby)
            })
            .collect();
        let mut term = PickerTerm::enter().context("cannot open interactive terminal menu")?;
        let target_id = if let Some(agent_ref) = preselected_agent {
            agent_ref.to_owned()
        } else {
            ensure!(
                !standby_agents.is_empty(),
                "no live standby-capable sessions in this project"
            );
            if standby_agents.len() == 1 {
                standby_agents[0].id.to_string()
            } else {
                let header = vec!["\x1b[1mPick a session for standby\x1b[0m".to_owned()];
                let items: Vec<String> = standby_agents
                    .iter()
                    .map(|a| {
                        let bound = a
                            .standby
                            .as_ref()
                            .filter(|s| s.bound_secs > 0)
                            .map(|s| crate::format::span_secs(s.bound_secs))
                            .unwrap_or_else(|| "off".to_owned());
                        format!("{}  (standby: {bound})", a.spec.name)
                    })
                    .collect();
                match run_menu(&mut term, &header, &items, 0, false, &[], "Esc cancel")? {
                    MenuOutcome::Selected(idx) => standby_agents[idx].id.to_string(),
                    _ => {
                        term.finish();
                        return Ok(());
                    }
                }
            }
        };

        let default_secs = agentdocker_core::agent::STANDBY_LAUNCH_SECS;
        let max_secs = agentdocker_core::agent::STANDBY_MAX_SECS;
        let choices = [
            (
                format!("{} (default)", crate::format::span_secs(default_secs)),
                default_secs,
            ),
            ("1h".to_owned(), 3600),
            (
                format!("{} (max)", crate::format::span_secs(max_secs)),
                max_secs,
            ),
            ("Off (disable standby)".to_owned(), 0),
        ];
        let header = vec!["\x1b[1mStandby bound\x1b[0m".to_owned()];
        let items: Vec<String> = choices.iter().map(|(label, _)| label.clone()).collect();
        let selected = match run_menu(&mut term, &header, &items, 0, false, &[], "Esc cancel")? {
            MenuOutcome::Selected(idx) => choices[idx].1,
            _ => {
                term.finish();
                return Ok(());
            }
        };
        term.finish();
        let asker = crate::sender::resolve(client, from)
            .await?
            .unwrap_or_else(|| HUMAN.into());
        if let Response::Agent { agent } = client
            .call(&Request::StandbySet {
                agent: asker,
                target: target_id,
                bound_secs: selected,
            })
            .await?
        {
            match agent
                .standby
                .as_ref()
                .filter(|standby| standby.bound_secs > 0)
            {
                Some(standby) => println!(
                    "{}: standby armed for up to {} at the end of each turn",
                    agent.spec.name,
                    crate::format::span_secs(standby.bound_secs)
                ),
                None => println!("{}: standby off", agent.spec.name),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::runtime::{Wiring, support_of};
    use agentdocker_core::{AgentSpec, AgentStatus};

    #[test]
    fn person_interactive_gate_requires_all_three_ttys_non_dumb_term_and_no_agent_context() {
        assert!(check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            false,
            None,
            None,
            None,
            true
        ));
        assert!(!check_person_interactive(
            false,
            true,
            true,
            Some("xterm-256color"),
            false,
            None,
            None,
            None,
            true
        ));
        assert!(
            !check_person_interactive(
                true,
                false,
                true,
                Some("xterm-256color"),
                false,
                None,
                None,
                None,
                true
            ),
            "piped stdout (`claude | tee`) must not prompt"
        );
        assert!(!check_person_interactive(
            true,
            true,
            false,
            Some("xterm-256color"),
            false,
            None,
            None,
            None,
            true
        ));
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("dumb"),
            false,
            None,
            None,
            None,
            true
        ));
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            true,
            None,
            None,
            None,
            true
        ));
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            false,
            Some("1"),
            None,
            None,
            true
        ));
        assert!(
            check_person_interactive(
                true,
                true,
                true,
                Some("xterm-256color"),
                false,
                Some("0"),
                None,
                None,
                true
            ),
            "AGENTDOCKER_NO_GUIDE=0 keeps prompts enabled"
        );
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            false,
            None,
            Some("true"),
            None,
            true
        ));
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            false,
            None,
            None,
            Some("agent-123"),
            true
        ));
        assert!(!check_person_interactive(
            true,
            true,
            true,
            Some("xterm-256color"),
            false,
            None,
            None,
            None,
            false
        ));
    }

    #[test]
    fn permission_choice_applies_once_and_keeps_tool_options_intact() {
        let words = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (runtime, flag) in [
            ("claude-code", "--dangerously-skip-permissions"),
            ("antigravity", "--dangerously-skip-permissions"),
            ("codex", "--dangerously-bypass-approvals-and-sandbox"),
        ] {
            for full in [false, true, false] {
                let mut args = words(&["--model", "mine"]);
                assert_eq!(permission_args(runtime, full, &mut args), None);
                let expected = if full {
                    words(&[flag, "--model", "mine"])
                } else {
                    words(&["--model", "mine"])
                };
                assert_eq!(args, expected);
            }
        }
        for (tool, raw, full, option) in [
            (
                "claude-code",
                vec!["--permission-mode=plan"],
                true,
                "--permission-mode",
            ),
            ("antigravity", vec!["--sandbox"], true, "--sandbox"),
            (
                "codex",
                vec![
                    "--config",
                    "sandbox_workspace_write.writable_roots=['private']",
                ],
                true,
                "--config",
            ),
            ("codex", vec!["--yolo"], false, "--yolo"),
        ] {
            let mut args = words(&raw);
            assert_eq!(
                permission_args(tool, full, &mut args).as_deref(),
                Some(option)
            );
            assert_eq!(args, raw);
        }
        for (tool, raw) in [
            ("claude-code", vec!["--continue"]),
            ("codex", vec!["resume", "thread"]),
            ("antigravity", vec!["--conversation=id"]),
            ("opencode", vec![]),
            ("custom", vec![]),
        ] {
            let mut args = words(&raw);
            assert_eq!(permission_args(tool, true, &mut args), None);
            assert_eq!(args, raw);
        }
    }

    #[test]
    fn key_decoding_handles_arrows_ss3_ctrl_c_and_lone_esc() {
        assert_eq!(decode_escape_tail(&[]), Key::Esc);
        assert_eq!(decode_escape_tail(b"[A"), Key::Up);
        assert_eq!(decode_escape_tail(b"[B"), Key::Down);
        assert_eq!(decode_escape_tail(b"[C"), Key::Right);
        assert_eq!(decode_escape_tail(b"[D"), Key::Left);
        assert_eq!(decode_escape_tail(b"OA"), Key::Up);
        assert_eq!(decode_escape_tail(b"OB"), Key::Down);
        assert_eq!(decode_single_byte(0x03), Key::CtrlC);
        assert_eq!(decode_single_byte(b'\r'), Key::Enter);
        assert_eq!(decode_single_byte(0x7f), Key::Backspace);
        assert_eq!(decode_single_byte(b'r'), Key::Char('r'));
        assert_eq!(ESC_PREFIX_WAIT_MS, 50);
    }

    #[test]
    fn default_role_and_cross_vendor_tool_defaults_match_team_state() {
        let now = chrono::Utc::now();
        let catalog =
            agentdocker_core::role::defaults(&agentdocker_core::ProjectId::from("p"), now);
        assert_eq!(default_role_index(&catalog, &[]), 0);

        let mut lead = AgentRecord::new(
            AgentSpec {
                name: "lead-1".into(),
                runtime: "antigravity".into(),
                labels: [("role".into(), "lead".into())].into(),
                ..Default::default()
            },
            false,
            now,
        );
        lead.status = AgentStatus::Running;
        assert_eq!(default_role_index(&catalog, std::slice::from_ref(&lead)), 1);

        let make_tool = |name: &'static str, wired: bool| {
            let spec = agentdocker_core::runtime::spec(name).unwrap();
            let (support_tier, missing_capabilities) = support_of(name);
            ToolCandidate {
                spec,
                info: RuntimeInfo {
                    name: name.into(),
                    vendor: spec.vendor.into(),
                    label: spec.label.into(),
                    cli: Some(PathBuf::from(format!("/usr/bin/{}", spec.clis[0]))),
                    version: None,
                    apps: vec![],
                    extensions: vec![],
                    incomplete: vec![],
                    config_dir: None,
                    mcp: if wired {
                        Wiring::Wired
                    } else {
                        Wiring::Missing
                    },
                    hooks: if wired {
                        Wiring::Wired
                    } else {
                        Wiring::Missing
                    },
                    shell: Wiring::Unsupported,
                    hooks_missing: vec![],
                    running: 0,
                    support_tier,
                    missing_capabilities,
                    unfinished_setup: None,
                },
                wired,
            }
        };
        let tools = vec![
            make_tool("antigravity", true),
            make_tool("claude-code", true),
        ];
        // Lead runs on Google (antigravity); reviewer defaults to Anthropic (claude-code).
        assert_eq!(
            default_tool_index(&tools, Some("reviewer"), &[lead]),
            1,
            "reviewer must default to a cross-vendor tool when lead runs on Google"
        );
    }

    #[test]
    fn claude_launch_args_and_codex_resume_plan_follow_contract() {
        assert_eq!(
            claude_launch_args(&[]),
            vec![
                "--dangerously-load-development-channels",
                "server:agentdocker"
            ]
        );
        assert_eq!(
            claude_launch_args(&["doctor".into()]),
            vec![
                "--dangerously-load-development-channels",
                "server:agentdocker",
                "doctor",
            ]
        );
        assert_eq!(
            claude_launch_args(&[
                "--dangerously-load-development-channels=server:agentdocker".into(),
                "--model".into(),
                "opus".into(),
            ]),
            vec![
                "--dangerously-load-development-channels=server:agentdocker",
                "--model",
                "opus",
            ]
        );

        let id = uuid::Uuid::new_v4();
        assert_eq!(
            plan_codex_launch(&[
                "resume".into(),
                id.to_string(),
                "--model".into(),
                "gpt-6".into()
            ]),
            CodexLaunchPlan::Managed {
                resume: Some(id),
                arguments: vec!["--model".into(), "gpt-6".into()],
            }
        );
        assert_eq!(
            plan_codex_launch(&["resume".into()]),
            CodexLaunchPlan::PlainExec {
                arguments: vec!["resume".into()],
            }
        );
        assert_eq!(
            plan_codex_launch(&["--model".into(), "gpt-6".into()]),
            CodexLaunchPlan::Managed {
                resume: None,
                arguments: vec!["--model".into(), "gpt-6".into()],
            }
        );
    }

    #[test]
    fn from_shell_allow_list_and_whitespace_prompt_rule_follow_contract() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        let id = uuid::Uuid::new_v4().to_string();

        // Empty args prompt for all three tools.
        for rt in ["claude-code", "codex", "antigravity"] {
            assert!(should_prompt_from_shell(rt, &[]), "{rt}");
        }

        // Claude Code: allow-listed interactive flags + multi-word prompt prompt;
        // one-word subcommands/prompts (Fold-in #1) and non-session flags pass through.
        assert!(should_prompt_from_shell(
            "claude-code",
            &s(&["--model", "opus", "--effort=high", "-c"])
        ));
        assert!(should_prompt_from_shell("claude-code", &s(&["-r"])));
        assert!(should_prompt_from_shell(
            "claude-code",
            &s(&["--resume", "sess-123", "review this PR"])
        ));
        assert!(should_prompt_from_shell(
            "claude-code",
            &s(&["fix the failing test"])
        ));
        for pass_through in [
            s(&["doctor"]),
            s(&["mcp"]),
            s(&["update"]),
            s(&["future-subcommand"]),
            s(&["hello"]), // one-word prompt fails safe plain (Fold-in #1)
            s(&["-p", "explain this"]),
            s(&["--print", "explain this"]),
            s(&["-h"]),
            s(&["--help"]),
            s(&["-V"]),
            s(&["--version"]),
            s(&["--unknown-flag"]),
            s(&["--model"]), // missing value
        ] {
            assert!(
                !should_prompt_from_shell("claude-code", &pass_through),
                "claude-code should pass through: {pass_through:?}"
            );
        }

        // Codex: resume with exact UUID prompts (Fold-in #2); bare resume, exec,
        // login, one-word args and unknown flags pass through plain.
        assert!(should_prompt_from_shell(
            "codex",
            &s(&["resume", &id, "--model", "gpt-6"])
        ));
        assert!(should_prompt_from_shell(
            "codex",
            &s(&["--yolo", "fix tests"])
        ));
        for pass_through in [
            s(&["resume"]),
            s(&["resume", "--last"]),
            s(&["exec", "run tests"]),
            s(&["login"]),
            s(&["mcp"]),
            s(&["--help"]),
            s(&["-V"]),
            s(&["hello"]),
        ] {
            assert!(
                !should_prompt_from_shell("codex", &pass_through),
                "codex should pass through: {pass_through:?}"
            );
        }

        // Antigravity: interactive flags + multi-word prompt prompt; acp/mcp/one-word pass through.
        assert!(should_prompt_from_shell(
            "antigravity",
            &s(&["--model", "gemini", "-i", "ready"])
        ));
        assert!(should_prompt_from_shell(
            "antigravity",
            &s(&["--conversation", "conv-1"])
        ));
        assert!(should_prompt_from_shell(
            "antigravity",
            &s(&["investigate the crash"])
        ));
        for pass_through in [
            s(&["acp"]),
            s(&["mcp"]),
            s(&["doctor"]),
            s(&["-p", "non-interactive"]),
            s(&["--help"]),
            s(&["hello"]),
        ] {
            assert!(
                !should_prompt_from_shell("antigravity", &pass_through),
                "antigravity should pass through: {pass_through:?}"
            );
        }
    }

    #[test]
    fn guided_start_mute_file_is_private_round_trips_and_fails_open_on_corrupt_or_future() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("project");
        std::fs::create_dir_all(&proj).unwrap();

        assert!(!is_project_muted(&home, &proj));
        mute_project(&home, &proj).unwrap();
        assert!(is_project_muted(&home, &proj));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(prefs_path(&home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "guided-start.json must be private 0600");
        }
        assert!(unmute_project(&home, &proj).unwrap());
        assert!(!is_project_muted(&home, &proj));
        assert!(!unmute_project(&home, &proj).unwrap());

        // Future format fails open on read, refuses clobbering on write.
        std::fs::write(prefs_path(&home), r#"{"format": 99, "muted_projects": []}"#).unwrap();
        assert!(!is_project_muted(&home, &proj));
        assert!(mute_project(&home, &proj).is_err());

        // Corrupt JSON fails open on read.
        std::fs::write(prefs_path(&home), "{not json").unwrap();
        assert!(!is_project_muted(&home, &proj));
    }

    #[test]
    fn bring_back_candidates_filters_roles_dedups_by_name_orders_newest_and_caps_at_five() {
        let base = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let project = agentdocker_core::ProjectRef::directory("/work/app");
        let make = |id: &str,
                    name: &str,
                    runtime: &str,
                    role: Option<&str>,
                    session: Option<&str>,
                    ended_offset_secs: Option<i64>| {
            let mut labels = BTreeMap::new();
            if let Some(role) = role {
                labels.insert(agentdocker_core::agent::ROLE_LABEL.into(), role.into());
            }
            if let Some(session) = session {
                labels.insert("session_id".into(), session.into());
            }
            let mut rec = AgentRecord::new(
                agentdocker_core::AgentSpec {
                    name: name.into(),
                    runtime: runtime.into(),
                    workdir: Some(PathBuf::from("/work/app")),
                    labels,
                    ..Default::default()
                },
                false,
                base,
            );
            rec.id = id.into();
            rec.project = Some(project.clone());
            if let Some(offset) = ended_offset_secs {
                rec.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
                rec.finished_at = Some(base + chrono::Duration::seconds(offset));
            } else {
                rec.status = agentdocker_core::AgentStatus::Running;
            }
            rec
        };

        let agents = vec![
            // Older and newer duplicate name: only newest should be offered.
            make(
                "1111",
                "neon",
                "antigravity",
                Some("implementer"),
                Some("conv-old"),
                Some(10),
            ),
            make(
                "2222",
                "neon",
                "antigravity",
                Some("implementer"),
                Some("conv-new"),
                Some(60),
            ),
            // Roleless ended session: excluded.
            make(
                "3333",
                "no-role",
                "claude-code",
                None,
                Some("conv-nr"),
                Some(90),
            ),
            // Unsupported runtime: excluded.
            make(
                "4444",
                "oc",
                "opencode",
                Some("reviewer"),
                Some("conv-oc"),
                Some(95),
            ),
            // Live session holding a role: excluded.
            make(
                "5555",
                "live-lead",
                "claude-code",
                Some("lead"),
                Some("conv-live"),
                None,
            ),
            // Five more distinct eligible sessions to verify 5-item cap and newest-first order.
            make(
                "6666",
                "codex-a",
                "codex",
                Some("reviewer"),
                Some("11111111-1111-4111-8111-111111111111"),
                Some(50),
            ),
            make(
                "7777",
                "claude-b",
                "claude-code",
                Some("lead"),
                Some("conv-b"),
                Some(40),
            ),
            make(
                "8888",
                "claude-c",
                "claude-code",
                Some("tester"),
                Some("conv-c"),
                Some(30),
            ),
            make(
                "9999",
                "claude-d",
                "claude-code",
                Some("explorer"),
                Some("conv-d"),
                Some(20),
            ),
            make(
                "aaaa",
                "claude-e",
                "claude-code",
                Some("implementer"),
                Some("conv-e"),
                Some(5),
            ),
        ];

        // Unix: neon (60), codex-a (50), claude-b (40), claude-c (30), claude-d (20); claude-e (5) capped out.
        let unix_all = bring_back_candidates(&agents, None, false);
        let ids: Vec<&str> = unix_all.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["2222", "6666", "7777", "8888", "9999"]);

        // Filtered by --tool codex: only codex-a.
        let codex_only = bring_back_candidates(&agents, Some("codex"), false);
        assert_eq!(
            codex_only
                .iter()
                .map(|a| a.spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["codex-a"]
        );

        // On Windows: Antigravity is excluded, so claude-e enters the top 5.
        let win_all = bring_back_candidates(&agents, None, true);
        let win_ids: Vec<&str> = win_all.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(win_ids, vec!["6666", "7777", "8888", "9999", "aaaa"]);
    }
}
