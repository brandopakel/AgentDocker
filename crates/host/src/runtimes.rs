//! What agent tools are installed on this machine, and whether AgentDocker
//! is wired into each: the looking behind `agentdocker runtimes`. The
//! table of what to look for lives in core; this module only consults the
//! filesystem, `PATH`, and each tool's own configuration.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentdocker_core::runtime::{McpWiring, RUNTIMES, RuntimeInfo, RuntimeSpec, Wiring};

use crate::command;

pub mod browser;
mod desktop;
pub mod health;
pub mod setup_receipts;
pub mod shell;

/// Where to look: injectable so tests can build a machine in a temp dir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Roots {
    pub home: PathBuf,
    /// Explicit Codex host configuration root, when set by the caller.
    pub codex_home: Option<PathBuf>,
    /// Explicit Claude Code configuration profile, separate from its default home.
    pub claude_config_dir: Option<PathBuf>,
    /// `PATH`, split.
    pub path: Vec<PathBuf>,
    /// Standard installation directories, used for CLI inventory only.
    pub install_dirs: Vec<PathBuf>,
    /// Linux desktop-entry directories in XDG precedence order.
    pub desktop_dirs: Vec<PathBuf>,
    /// Where macOS app bundles live; injectable on other hosts for tests.
    pub app_dirs: Vec<PathBuf>,
    /// Each browser's user-data directory, where its profiles keep their
    /// extensions; injectable for tests.
    pub browser_dirs: Vec<browser::BrowserDir>,
    /// The person's login shell (`$SHELL`), for the terminal-launch check.
    pub shell: Option<String>,
    /// Only an absolute ZDOTDIR exported to this process can select a different zsh startup file.
    pub zdotdir: Option<PathBuf>,
    /// Ask each CLI for its version; off in tests that only lay out files.
    pub versions: bool,
    /// Where each runtime's hooks leave word that they ran
    /// ([`hook_ran`]); `None` says nothing about whether they did.
    pub hook_stamps: Option<PathBuf>,
}

/// The file a runtime's hooks touch each time one runs: where `setup
/// --check` reads whether the provider has ever run them, which for Codex
/// says whether the person has trusted them.
pub fn hook_stamp(stamps: &Path, runtime: &str) -> PathBuf {
    stamps.join(format!("{runtime}.ran"))
}

/// Where hooks leave word that they ran, beneath AgentDocker's home.
pub fn hook_stamps() -> PathBuf {
    crate::dirs::home().join(agentdocker_core::paths::HOOKS_DIR)
}

/// Leave word that one of `runtime`'s hooks ran, now. Only where
/// AgentDocker's home already is: a hook never makes the home for it, as
/// it never starts a daemon. Best effort: a hook never fails for it.
pub fn hook_ran(runtime: &str) {
    hook_ran_in(&crate::dirs::home(), runtime);
}

/// [`hook_ran`] beneath `home`.
pub fn hook_ran_in(home: &Path, runtime: &str) {
    if !home.is_dir() {
        return;
    }
    let stamps = home.join(agentdocker_core::paths::HOOKS_DIR);
    let _ = std::fs::create_dir_all(&stamps)
        .and_then(|()| std::fs::write(hook_stamp(&stamps, runtime), b""));
}

impl Roots {
    pub fn from_env() -> Self {
        Self::from_vars(&|name| std::env::var_os(name))
    }

    /// The roots a process whose environment `vars` answers would see:
    /// its `PATH`, its home, the profiles `CODEX_HOME` and
    /// `CLAUDE_CONFIG_DIR` name. A launch with an environment of its own
    /// is looked for under these rather than this process's.
    pub fn from_vars(vars: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let set = |name: &str| vars(name).filter(|value| !value.is_empty());
        // As `std::env::home_dir` reads it, from the given environment.
        let home = set(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let path = vars("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .filter(|p| p.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        let app_dirs = if cfg!(target_os = "macos") {
            vec![PathBuf::from("/Applications"), home.join("Applications")]
        } else {
            Vec::new()
        };
        Self {
            codex_home: set("CODEX_HOME").map(PathBuf::from),
            claude_config_dir: set("CLAUDE_CONFIG_DIR")
                .map(|path| crate::project::canonical(&PathBuf::from(path))),
            install_dirs: desktop::install_dirs(&home, std::env::consts::OS),
            desktop_dirs: if cfg!(target_os = "linux") {
                desktop::xdg_dirs(
                    &home,
                    vars("XDG_DATA_HOME").as_deref(),
                    vars("XDG_DATA_DIRS").as_deref(),
                )
            } else {
                Vec::new()
            },
            browser_dirs: browser::browser_dirs(
                &home,
                std::env::consts::OS,
                vars("LOCALAPPDATA").map(PathBuf::from).as_deref(),
            ),
            shell: shell::login_shell_of(vars("SHELL")),
            zdotdir: set("ZDOTDIR")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute()),
            home,
            path,
            app_dirs,
            versions: true,
            hook_stamps: Some(hook_stamps()),
        }
    }

    /// A machine with nothing on it but `home`: no `PATH`, no install,
    /// app or desktop directories, this platform's browser layout beneath
    /// `home`, no shell and no CLI asked for its version. What a test
    /// inventories when it must not read the machine it runs on.
    pub fn bare(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            codex_home: None,
            claude_config_dir: None,
            path: Vec::new(),
            install_dirs: Vec::new(),
            desktop_dirs: Vec::new(),
            app_dirs: Vec::new(),
            browser_dirs: browser::browser_dirs(home, std::env::consts::OS, None),
            shell: None,
            zdotdir: None,
            versions: false,
            hook_stamps: None,
        }
    }
}

/// How long one `--version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);

/// Every known runtime, installed or not, with what was found of it.
/// `marker` is what identifies AgentDocker in a registration — the
/// binary's name — paired with the explicit MCP subcommand.
pub fn inventory(roots: &Roots, marker: &str) -> std::io::Result<Vec<RuntimeInfo>> {
    // A failed scan must not become an apparently empty installation inventory.
    std::thread::scope(|scope| {
        let handles = RUNTIMES
            .iter()
            .map(|spec| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || inspect(spec, roots, marker))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| std::io::Error::other("runtime inventory worker failed"))?
            })
            .collect()
    })
}

/// Inspect one selected runtime without consulting unrelated desktop entries.
pub fn inspect(spec: &RuntimeSpec, roots: &Roots, marker: &str) -> std::io::Result<RuntimeInfo> {
    let cli = find_cli(spec, roots);
    let version = cli
        .as_deref()
        .filter(|_| roots.versions)
        .and_then(|cli| version_of(cli, &roots.home));
    let apps = desktop::apps(spec, roots)?;
    let browser::Inventory {
        found: extensions,
        incomplete,
    } = browser::extensions(spec, roots);
    let config_dir = if spec.name == "codex" {
        roots.codex_home.clone()
    } else if spec.name == "claude-code" {
        roots.claude_config_dir.clone()
    } else {
        None
    }
    .or_else(|| spec.config_dir.map(|rel| roots.home.join(rel)))
    .filter(|dir| dir.is_dir());
    Ok(RuntimeInfo {
        name: spec.name.to_owned(),
        vendor: spec.vendor.to_owned(),
        label: spec.label.to_owned(),
        cli,
        version,
        apps,
        extensions,
        incomplete,
        config_dir,
        mcp: mcp_wiring(spec, roots, marker),
        shell: if spec.launch_binding.is_some() {
            shell::wiring_for(spec.name, roots)
        } else {
            Wiring::Unsupported
        },
        hooks: if spec.name == "opencode" {
            opencode_wiring(roots)
        } else {
            hooks_wiring_file(spec, &hook_config_path(spec, roots), marker)
        },
        hooks_missing: hooks_missing_file(spec, &hook_config_path(spec, roots), marker),
        running: 0,
        support_tier: spec.support_tier(),
        missing_capabilities: spec.missing_capabilities(),
        unfinished_setup: None,
    })
}

/// The hook events our command is not wired for, by name: empty when
/// the file is wired, unreadable or not a hooks configuration at all —
/// those are `hooks_wiring_file`'s to describe — and every required
/// event when the file does not exist.
fn hooks_missing_file(spec: &RuntimeSpec, file: &Path, marker: &str) -> Vec<String> {
    if !hooks_supported(spec) {
        return Vec::new();
    }
    let value = match health::read_configuration(file) {
        Ok(raw) => match parsed_hooks(spec.name, &raw) {
            Some(value) if value.is_object() => value,
            _ => return Vec::new(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(Default::default())
        }
        Err(_) => return Vec::new(),
    };
    if !hook_configuration_shape_valid(&value) {
        return Vec::new();
    }
    missing_hook_events(&value, marker, spec.name)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Whether a runtime's hooks document, in the runtime's own shape, runs
/// AgentDocker's adapter for every event it answers: well formed, not
/// switched off, each event covered with its matcher.
pub fn hooks_run(runtime: &str, document: &serde_json::Value, marker: &str) -> bool {
    hooks_configuration_matches_for(&hooks_document(runtime, document.clone()), marker, runtime)
}

/// The hooks files a project keeps for `runtime`, relative to the folder a
/// session runs in: the runtime reads each of them beside its own file
/// ([`hook_config_path`]) and runs the hooks of both (the Antigravity CLI
/// once the person has trusted the folder). The first is the one `hook
/// install` writes without `--user`. None for a runtime without a hooks
/// adapter.
pub fn project_hook_files(runtime: &str) -> Vec<PathBuf> {
    match runtime {
        "claude-code" => vec![
            Path::new(".claude").join("settings.json"),
            Path::new(".claude").join("settings.local.json"),
        ],
        "codex" => vec![Path::new(".codex").join("hooks.json")],
        "antigravity" => vec![Path::new(".agents").join("hooks.json")],
        _ => Vec::new(),
    }
}

/// Whether a runtime's hooks file runs AgentDocker's adapter for any event,
/// its hooks not switched off: one of our commands is enough, since that
/// event then runs it once more beside any other file that runs it. A file
/// that is absent, unreadable or not a hooks document runs none.
pub fn hooks_file_runs_adapter(runtime: &str, file: &Path, marker: &str) -> bool {
    let Ok(raw) = health::read_configuration(file) else {
        return false;
    };
    let Some(value) = parsed_hooks(runtime, &raw) else {
        return false;
    };
    value["disableAllHooks"] != true
        && value["hooks"].as_object().is_some_and(|events| {
            events
                .values()
                .filter_map(serde_json::Value::as_array)
                .flatten()
                .flat_map(|entry| entry["hooks"].as_array().into_iter().flatten())
                .any(|hook| {
                    hook["type"] == "command"
                        && hook["command"].as_str().is_some_and(|command| {
                            hook_command_matches_for(command, marker, runtime)
                        })
                })
        })
}

/// The project hooks files ([`project_hook_files`]) in any of `folders` that
/// run AgentDocker's adapter for `spec`, each once, the provider's own file
/// never: a folder that is the provider's configuration root (Claude Code's
/// in the home folder) holds that file, not a copy of it.
pub fn project_hook_files_running(
    spec: &RuntimeSpec,
    roots: &Roots,
    folders: &[PathBuf],
    marker: &str,
) -> Vec<PathBuf> {
    if !hooks_supported(spec) {
        return Vec::new();
    }
    let mut seen = std::collections::BTreeSet::from([crate::project::canonical(
        &hook_config_path(spec, roots),
    )]);
    let mut running = Vec::new();
    for folder in folders {
        for file in project_hook_files(spec.name) {
            let file = folder.join(file);
            if seen.insert(crate::project::canonical(&file))
                && hooks_file_runs_adapter(spec.name, &file, marker)
            {
                running.push(file);
            }
        }
    }
    running
}

/// How a project's copy of AgentDocker's hooks is taken out: `hook
/// uninstall` in its folder for the file `hook install` writes there, by
/// hand for another (Claude Code's local settings).
pub fn project_copy_removal(runtime: &str, copy: &Path) -> String {
    if project_hook_files(runtime)
        .first()
        .is_some_and(|file| copy.ends_with(file))
    {
        format!("`agentdocker hook uninstall {runtime}` in its folder")
    } else {
        "taking AgentDocker's entries out of it by hand".to_owned()
    }
}

/// The project hooks files in `folders` that run AgentDocker's adapter while
/// the provider's own file runs it too: a session in such a folder runs the
/// adapter once from each file for every event they share, two
/// registrations, two reports, two turn ends asking to stand by. Empty when
/// the provider's file runs none of it.
pub fn duplicate_hook_files(
    spec: &RuntimeSpec,
    roots: &Roots,
    folders: &[PathBuf],
    marker: &str,
) -> Vec<PathBuf> {
    if !hooks_supported(spec)
        || !hooks_file_runs_adapter(spec.name, &hook_config_path(spec, roots), marker)
    {
        return Vec::new();
    }
    project_hook_files_running(spec, roots, folders, marker)
}

/// A runtime's hooks file, parsed and put into the common shape
/// ([`hooks_document`]). A file with nothing in it holds no hooks: a
/// provider that makes its configuration files empty has not broken them.
/// `None` for text that is not JSON.
fn parsed_hooks(runtime: &str, raw: &str) -> Option<serde_json::Value> {
    let document = if raw.trim().is_empty() {
        serde_json::Value::Object(Default::default())
    } else {
        serde_json::from_str(raw).ok()?
    };
    Some(hooks_document(runtime, document))
}

/// The runtime's command-line tool as the inventory finds it: the first of
/// its names on `PATH`, else in a standard installation directory.
pub fn find_cli(spec: &RuntimeSpec, roots: &Roots) -> Option<PathBuf> {
    spec.clis
        .iter()
        .find_map(|name| which(roots, name).or_else(|| which_in(&roots.install_dirs, name)))
}

fn which(roots: &Roots, name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return which_in(&[path.parent()?.to_owned()], path.file_name()?.to_str()?);
    }
    if path.components().count() != 1 {
        return None;
    }
    which_in(&roots.path, name)
}

/// The first program of that name on the path, as the launch gate finds it
/// too (`command::find_program`): the executable bit on Unix, the
/// launcher extensions on Windows, where an npm-installed CLI is a `.cmd`
/// shim. A data file that happens to share the name is not a CLI, and the
/// working directory is never searched.
fn which_in(paths: &[PathBuf], name: &str) -> Option<PathBuf> {
    command::find_program(paths, name)
}

pub const OPENCODE_HEADER: &str = "// AgentDocker OpenCode 2 server plug-in.";

pub fn opencode_plugin_path(roots: &Roots) -> PathBuf {
    roots.home.join(".config/opencode/plugins/agentdocker.js")
}

/// Detect the installed generation. Presence alone cannot prove a hook
/// ran: the former V1 module is in the same place.
pub fn opencode_wiring(roots: &Roots) -> Wiring {
    match health::read_configuration(&opencode_plugin_path(roots)) {
        Ok(raw) if raw.lines().next() == Some(OPENCODE_HEADER) => Wiring::Wired,
        Ok(_) => Wiring::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Wiring::Missing,
        Err(_) => Wiring::Unverified,
    }
}

/// The first line of `<cli> --version`, trimmed to something table-sized.
pub fn version_of(cli: &Path, home: &Path) -> Option<String> {
    let argv = vec![cli.to_string_lossy().into_owned(), "--version".to_owned()];
    let output = command::run(home, &argv, VERSION_TIMEOUT).ok()?;
    if !output.success {
        return None;
    }
    let line = output.text.lines().find(|l| !l.trim().is_empty())?.trim();
    Some(line.chars().take(48).collect())
}

/// A macOS bundle's short version, read from its Info.plist.
fn app_version(bundle: &Path) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let plist = bundle.join("Contents/Info.plist");
    let argv = vec![
        "defaults".to_owned(),
        "read".to_owned(),
        plist.to_string_lossy().into_owned(),
        "CFBundleShortVersionString".to_owned(),
    ];
    let output = command::run(bundle, &argv, VERSION_TIMEOUT).ok()?;
    output
        .success
        .then(|| output.stdout.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Resolve configuration from injectable Codex and Claude profile roots.
pub fn mcp_config_path(spec: &RuntimeSpec, roots: &Roots) -> Option<PathBuf> {
    match spec.mcp {
        // Docker Agent's servers live in each agent's YAML, which the
        // person names at setup; the inventory has no file to read.
        McpWiring::None | McpWiring::AgentConfig => None,
        McpWiring::JsonServers { file }
        | McpWiring::TomlServers { file }
        | McpWiring::OpencodeJson { file } => {
            if spec.name == "codex" {
                if let Some(home) = &roots.codex_home {
                    return Some(home.join("config.toml"));
                }
            }
            if spec.name == "claude-code" {
                if let Some(directory) = &roots.claude_config_dir {
                    return Some(directory.join(".claude.json"));
                }
            }
            Some(roots.home.join(file))
        }
    }
}

/// Recognize an explicit AgentDocker MCP launch, not mentions in unrelated args.
/// Recognize the bare launch and the runtime arguments written by setup,
/// including Claude's channel-capable entry. This proves configuration, not
/// provider consent or a live input receiver. Other forms remain unverified.
pub fn mcp_command_matches(
    command: Option<&str>,
    args: &[&str],
    marker: &str,
    runtime: &str,
) -> bool {
    command.is_some_and(|command| adapter_executable_matches(command, marker))
        && (args == ["mcp"]
            || args == ["mcp", "--runtime", runtime]
            || (runtime == "claude-code"
                && args == ["mcp", "--runtime", "claude-code", "--claude-channel"]))
}

/// Match the executable basename using native naming rules. Windows accepts
/// case-insensitive names with an optional `.exe`; other platforms match exactly.
pub fn adapter_executable_matches(command: &str, marker: &str) -> bool {
    let Some(name) = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case(marker) || name.eq_ignore_ascii_case(&format!("{marker}.exe"))
    }
    #[cfg(not(windows))]
    {
        name == marker
    }
}

/// Whether the runtime's MCP configuration registers AgentDocker.
pub fn mcp_wiring(spec: &RuntimeSpec, roots: &Roots, marker: &str) -> Wiring {
    let Some(path) = mcp_config_path(spec, roots) else {
        return Wiring::Unsupported;
    };
    let is_toml = matches!(spec.mcp, McpWiring::TomlServers { .. });
    let value = match health::configuration("mcp", &path, is_toml) {
        Ok(value) => value,
        Err(check) => {
            return if check.status == health::Status::Missing {
                Wiring::Missing
            } else {
                Wiring::Unverified
            };
        }
    };
    let Some(config) = value.as_object() else {
        return Wiring::Unverified;
    };
    let Some(servers) = config.get(servers_key(spec)) else {
        return Wiring::Missing;
    };
    let Some(servers) = servers.as_object() else {
        return Wiring::Unverified;
    };
    let recognized = |server: &serde_json::Value| {
        server_launch(spec, server)
            .is_some_and(|(command, args)| mcp_command_matches(command, &args, marker, spec.name))
    };
    let enabled =
        |server: &serde_json::Value| server["enabled"] != false && server["disabled"] != true;
    // A valid alias cannot hide a conflicting reserved entry: setup must
    // preserve it and ask the user to inspect the configuration.
    if servers
        .get(marker)
        .is_some_and(|server| !recognized(server) || !enabled(server))
    {
        return Wiring::Unverified;
    }
    if servers
        .values()
        .any(|server| recognized(server) && enabled(server))
    {
        Wiring::Wired
    } else if servers.values().any(recognized) {
        Wiring::Unverified
    } else {
        Wiring::Missing
    }
}

/// The object a runtime's configuration keeps its MCP servers in.
pub fn servers_key(spec: &RuntimeSpec) -> &'static str {
    match spec.mcp {
        McpWiring::TomlServers { .. } => "mcp_servers",
        McpWiring::OpencodeJson { .. } => "mcp",
        McpWiring::JsonServers { .. } | McpWiring::AgentConfig | McpWiring::None => "mcpServers",
    }
}

/// What one configured server launches: the executable and its arguments.
/// Most runtimes write `command` and `args`; OpenCode writes one `command`
/// array whose first element is the executable. `None` when the entry is
/// not in the runtime's shape.
pub fn server_launch<'a>(
    spec: &RuntimeSpec,
    server: &'a serde_json::Value,
) -> Option<(Option<&'a str>, Vec<&'a str>)> {
    if matches!(spec.mcp, McpWiring::OpencodeJson { .. }) {
        let words: Vec<&str> = server["command"]
            .as_array()?
            .iter()
            .map(serde_json::Value::as_str)
            .collect::<Option<_>>()?;
        let (command, args) = words.split_first()?;
        return Some((Some(command), args.to_vec()));
    }
    let args: Vec<&str> = server["args"]
        .as_array()?
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<_>>()?;
    Some((server["command"].as_str(), args))
}

/// Recognize the direct adapter invocation, including a quoted executable path.
/// Mentions and arbitrary shell wrappers remain unverified.
pub fn hook_command_matches(command: &str, marker: &str) -> bool {
    hook_command_matches_for(command, marker, "claude-code")
}

pub fn hook_command_matches_for(command: &str, marker: &str, runtime: &str) -> bool {
    let Some(words) = shlex::split(command) else {
        return false;
    };
    // The command alone, or followed by the shell's `|| true` where a
    // runtime takes a failing hook for a refusal ([`fail_open`]).
    let plain = words.len() == 3;
    let failing_open = words.len() == 5 && words[3] == "||" && words[4] == "true";
    (plain || failing_open)
        && adapter_executable_matches(&words[0], marker)
        && words[1] == "hook"
        && words[2] == runtime
}

/// The hook command for a runtime that blocks a tool when its pre-tool
/// hook exits non-zero (the Antigravity CLI): the same command, made to
/// succeed whatever becomes of it, so that an AgentDocker that was
/// moved or removed after setup stops no session's tools. The adapter
/// itself always exits zero; this covers its not being there to run.
pub fn fail_open(command: &str) -> String {
    format!("{command} || true")
}

/// Render the executable as one shell argument, including spaces and quotes.
pub fn claude_hook_command(exe: &Path) -> std::io::Result<String> {
    hook_command(exe, "claude-code")
}

pub fn hook_command(exe: &Path, runtime: &str) -> std::io::Result<String> {
    let exe = exe
        .to_str()
        .ok_or_else(|| std::io::Error::other("hook executable path is not UTF-8"))?;
    shlex::try_join([exe, "hook", runtime])
        .map_err(|error| std::io::Error::other(error.to_string()))
}

/// Whether AgentDocker installs hooks for a runtime on this platform:
/// where it has an adapter, except the Antigravity CLI's on Windows.
pub fn hooks_supported(spec: &RuntimeSpec) -> bool {
    hooks_supported_on(spec, cfg!(windows))
}

/// [`hooks_supported`], for a platform that is or is not Windows.
///
/// The Antigravity CLI runs a hook's command through `cmd` on Windows,
/// where the words that make the installed command fail open mean
/// nothing, and that CLI blocks a tool whose pre-tool hook fails: a
/// command that cannot run there would stop every tool of every
/// Antigravity surface on the machine. So none is installed on Windows,
/// and a session there joins through its MCP server alone.
pub fn hooks_supported_on(spec: &RuntimeSpec, windows: bool) -> bool {
    spec.hooks && !(windows && spec.name == "antigravity")
}

/// The Antigravity CLI's own settings beneath `home` (`settings.json`),
/// read only: what a session's `--settings` is built on and what says
/// which folders agy trusts. A missing or empty file is no settings.
pub fn antigravity_person_settings(home: &Path) -> Result<serde_json::Value, String> {
    let path = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    match health::read_configuration(&path) {
        Ok(raw) if raw.trim().is_empty() => Ok(serde_json::json!({})),
        Ok(raw) => {
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|error| format!("{} is not JSON: {error}", path.display()))?;
            if value.is_object() {
                Ok(value)
            } else {
                Err(format!("{} is not a JSON object", path.display()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::json!({})),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Whether the person's agy trusts `folder`: on its `trustedWorkspaces`,
/// each compared by canonical path (on macOS `/tmp` is `/private/tmp`).
/// agy trusts exact folders, not what is beneath them.
pub fn antigravity_trusts(settings: &serde_json::Value, folder: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder = canonical(folder);
    settings
        .get("trustedWorkspaces")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|trusted| {
            trusted
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|path| canonical(Path::new(path)) == folder)
        })
}

/// The Antigravity CLI's hooks file beneath a home directory: the one
/// every Antigravity surface on the machine reads.
const ANTIGRAVITY_HOOKS_FILE: &str = ".gemini/config/hooks.json";

/// Whether the runtime's user-level hooks run AgentDocker's adapter.
pub fn hooks_wiring(spec: &RuntimeSpec, home: &Path, marker: &str) -> Wiring {
    let file = home.join(match spec.name {
        "codex" => ".codex/hooks.json",
        "antigravity" => ANTIGRAVITY_HOOKS_FILE,
        _ => ".claude/settings.json",
    });
    hooks_wiring_file(spec, &file, marker)
}

/// Where a runtime's user-level hooks are configured. Only asked of a
/// runtime with a hooks adapter; the last arm is Claude Code's.
pub fn hook_config_path(spec: &RuntimeSpec, roots: &Roots) -> PathBuf {
    match spec.name {
        "codex" => roots
            .codex_home
            .clone()
            .unwrap_or_else(|| roots.home.join(".codex"))
            .join("hooks.json"),
        "antigravity" => roots.home.join(ANTIGRAVITY_HOOKS_FILE),
        _ => roots
            .claude_config_dir
            .clone()
            .unwrap_or_else(|| roots.home.join(".claude"))
            .join("settings.json"),
    }
}

/// The events a runtime's adapter is installed for: the table's, and none
/// for a runtime without an adapter.
pub fn hook_events(runtime: &str) -> &'static [(&'static str, Option<&'static str>)] {
    agentdocker_core::runtime::hook_events(runtime)
}

/// A runtime's hooks document in the one shape the checks below read:
/// Claude Code's, `{disableAllHooks?, hooks: {Event: [{matcher?, hooks:
/// [handler…]}]}}`, which Codex's file has as well.
///
/// The Antigravity CLI's file is another shape: an object of named
/// hooks, each `{enabled?, Event: […]}`, where a tool event's entries
/// are groups (`{matcher, hooks: [handler…]}`) and every other event's
/// are the handlers themselves. Only the hook AgentDocker names
/// ([`agentdocker_core::runtime::ANTIGRAVITY_HOOK_NAME`]) is its own to
/// judge: that entry is put into the common shape, a handler becoming a
/// group of one and `enabled: false` the whole set disabled. A file
/// without the entry reads as hooks never set up; an entry that is not
/// an object stays malformed, which is unknown rather than missing.
pub fn hooks_document(runtime: &str, document: serde_json::Value) -> serde_json::Value {
    use serde_json::{Value, json};
    if runtime != "antigravity" {
        return document;
    }
    let Some(named) = document
        .as_object()
        .map(|hooks| hooks.get(agentdocker_core::runtime::ANTIGRAVITY_HOOK_NAME))
    else {
        return document;
    };
    let Some(named) = named else {
        return json!({ "hooks": {} });
    };
    let Some(named) = named.as_object() else {
        return json!({ "hooks": null });
    };
    let mut events = serde_json::Map::new();
    for (event, entries) in named.iter().filter(|(key, _)| key.as_str() != "enabled") {
        let grouped = match entries.as_array() {
            Some(entries) => Value::Array(
                entries
                    .iter()
                    .map(|entry| {
                        if entry.get("hooks").is_some() || !entry.is_object() {
                            entry.clone()
                        } else {
                            json!({ "hooks": [entry] })
                        }
                    })
                    .collect(),
            ),
            None => entries.clone(),
        };
        events.insert(event.clone(), grouped);
    }
    let mut common = json!({ "hooks": events });
    match named.get("enabled") {
        None | Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => common["disableAllHooks"] = json!(true),
        // Not a yes or a no: malformed, as a non-boolean is for the rest.
        Some(other) => common["disableAllHooks"] = other.clone(),
    }
    common
}

fn hooks_wiring_file(spec: &RuntimeSpec, file: &Path, marker: &str) -> Wiring {
    if !hooks_supported(spec) {
        return Wiring::Unsupported;
    }
    let raw = match health::read_configuration(file) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Wiring::Missing,
        Err(_) => return Wiring::Unverified,
    };
    let Some(value) = parsed_hooks(spec.name, &raw) else {
        return Wiring::Unverified;
    };
    if !hook_configuration_shape_valid(&value) {
        return Wiring::Unverified;
    }
    if hooks_configuration_matches_for(&value, marker, spec.name) {
        if spec.name == "codex" {
            Wiring::Unverified
        } else {
            Wiring::Wired
        }
    } else {
        Wiring::Missing
    }
}

/// Whether one Claude Code settings document runs every one of our hooks,
/// judged as the inventory judges the user's settings file: well formed,
/// hooks not disabled, every required event covered by our command with
/// its full matcher. For a document read from anywhere: a project's
/// settings, or the version of them a commit holds.
pub fn claude_settings_run_hooks(text: &str, marker: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .is_ok_and(|value| hooks_configuration_matches_for(&value, marker, "claude-code"))
}

/// [`claude_settings_run_hooks`] for a file, opened as the inventory opens
/// configuration (never blocking on a FIFO, bounded); a file that is not
/// there or cannot be read runs none.
pub fn claude_settings_file_runs_hooks(file: &Path, marker: &str) -> bool {
    health::read_configuration(file).is_ok_and(|text| claude_settings_run_hooks(&text, marker))
}

/// Every required event must include our command with the full matcher.
fn hooks_configuration_matches_for(value: &serde_json::Value, marker: &str, runtime: &str) -> bool {
    if !hook_configuration_shape_valid(value) || value["disableAllHooks"] == true {
        return false;
    }
    value.get("hooks").is_some_and(|h| h.is_object())
        && missing_hook_events(value, marker, runtime).is_empty()
}

// Missing configuration is actionable. Malformed configuration is unknown:
// notably a non-string matcher must not be treated as an absent matcher.
fn hook_configuration_shape_valid(value: &serde_json::Value) -> bool {
    value.is_object()
        && value
            .get("disableAllHooks")
            .is_none_or(|disabled| disabled.is_boolean())
        && value.get("hooks").is_none_or(|hooks| {
            hooks.as_object().is_some_and(|events| {
                events.values().all(|entries| {
                    entries.as_array().is_some_and(|entries| {
                        entries.iter().all(|entry| {
                            entry.is_object()
                                && entry
                                    .get("matcher")
                                    .is_none_or(|matcher| matcher.is_string())
                                && entry
                                    .get("hooks")
                                    .and_then(|hooks| hooks.as_array())
                                    .is_some_and(|hooks| hooks.iter().all(|hook| hook.is_object()))
                        })
                    })
                })
            })
        })
}

/// The required events that do not include our command with the full
/// matcher, in the order the runtime's list gives them. Every event when
/// hooks are disabled wholesale or there are none. Malformed configurations
/// return no names: their wiring is unknown, rather than missing.
pub fn missing_hook_events<'a>(
    value: &serde_json::Value,
    marker: &str,
    runtime: &'a str,
) -> Vec<&'a str> {
    if !hook_configuration_shape_valid(value) {
        return Vec::new();
    }
    let disabled = value["disableAllHooks"] == true;
    let events = value.get("hooks").and_then(|h| h.as_object());
    let wired = |event: &str, matcher: Option<&str>| -> bool {
        let Some(entries) = events
            .and_then(|events| events.get(event))
            .and_then(|v| v.as_array())
        else {
            return false;
        };
        entries.iter().any(|entry| {
            if entry
                .get("matcher")
                .is_some_and(|matcher| !matcher.is_string())
            {
                return false;
            }
            let actual = entry.get("matcher").and_then(|v| v.as_str());
            let covers = actual == Some("*")
                || match matcher {
                    Some(expected) => actual == Some(expected),
                    None => actual.is_none() || actual == Some(""),
                };
            covers
                && entry
                    .get("hooks")
                    .and_then(|h| h.as_array())
                    .is_some_and(|hooks| {
                        hooks.iter().any(|hook| {
                            hook.get("type").and_then(|v| v.as_str()) == Some("command")
                                && hook
                                    .get("command")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|c| hook_command_matches_for(c, marker, runtime))
                                // An event that must give the hook room
                                // (the Antigravity CLI's turn end, where a
                                // standby waits) is set up only with it: an
                                // older, shorter entry is put right.
                                && agentdocker_core::runtime::hook_timeout_floor(runtime, event)
                                    .is_none_or(|floor| {
                                        hook.get("timeout")
                                            .and_then(|v| v.as_u64())
                                            .is_some_and(|timeout| timeout >= floor)
                                    })
                        })
                    })
        })
    };
    hook_events(runtime)
        .iter()
        .filter(|(event, matcher)| disabled || !wired(event, *matcher))
        .map(|(event, _)| *event)
        .collect()
}

#[cfg(test)]
mod tests {

    /// A hook leaves word that it ran only where AgentDocker's home already
    /// is: it never makes the home for it.
    #[test]
    fn a_hook_stamps_only_an_existing_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("state");
        hook_ran_in(&home, "codex");
        assert!(!home.exists(), "the home is not made");
        std::fs::create_dir(&home).unwrap();
        hook_ran_in(&home, "codex");
        assert!(hook_stamp(&home.join("hooks"), "codex").is_file());
    }
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn adapter_recognition_uses_native_executable_names() {
        let directory = tempfile::tempdir().unwrap();
        for (name, recognized) in [
            ("agentdocker", true),
            ("agentdocker.exe", cfg!(windows)),
            ("AgentDocker.EXE", cfg!(windows)),
            ("agentdocker.exe.bak", false),
            ("agentdocker-wrapper.exe", false),
        ] {
            let executable = directory.path().join("path with spaces").join(name);
            let command = executable.to_str().unwrap();
            assert_eq!(
                mcp_command_matches(
                    Some(command),
                    &["mcp", "--runtime", "claude-code", "--claude-channel"],
                    "agentdocker",
                    "claude-code"
                ),
                recognized,
                "{command}"
            );
            let hook = claude_hook_command(&executable).unwrap();
            assert_eq!(
                hook_command_matches(&hook, "agentdocker"),
                recognized,
                "{hook}"
            );
            assert!(!mcp_command_matches(
                Some(command),
                &["mcp", "--runtime", "codex"],
                "agentdocker",
                "claude-code"
            ));
        }
    }

    /// The roots of another environment are its own: its `PATH`, home and
    /// profiles, the empty value read as unset, as for this process's.
    #[test]
    fn roots_are_read_from_the_environment_given() {
        let vars = std::collections::BTreeMap::from([
            (
                if cfg!(windows) { "USERPROFILE" } else { "HOME" },
                "/x/home",
            ),
            (
                "PATH",
                if cfg!(windows) {
                    "C:\\a;C:\\b"
                } else {
                    "/a:/b:relative"
                },
            ),
            ("CODEX_HOME", "/x/codex"),
            ("CLAUDE_CONFIG_DIR", ""),
            ("SHELL", "/bin/zsh"),
        ]);
        let roots = Roots::from_vars(&|name| vars.get(name).map(OsString::from));
        assert_eq!(roots.home, PathBuf::from("/x/home"));
        if cfg!(not(windows)) {
            assert_eq!(roots.path, [PathBuf::from("/a"), PathBuf::from("/b")]);
            assert_eq!(roots.shell.as_deref(), Some("/bin/zsh"));
        }
        assert_eq!(roots.codex_home, Some(PathBuf::from("/x/codex")));
        assert_eq!(roots.claude_config_dir, None, "empty is unset");
        assert_eq!(
            Roots::from_env(),
            Roots::from_vars(&|name| std::env::var_os(name)),
            "this process's roots are the same reading of its own environment"
        );
    }

    /// A settings document runs our hooks only when it is well formed,
    /// covers every required event and does not disable hooks; a file is
    /// judged the same way, and one that is not there runs none.
    #[test]
    fn a_settings_document_runs_our_hooks_only_when_wired_for_every_event() {
        let exe = Path::new("/opt/agentdocker");
        let command = claude_hook_command(exe).unwrap();
        let mut hooks = serde_json::Map::new();
        for (event, matcher) in hook_events("claude-code") {
            let mut entry = serde_json::json!({"hooks": [{"type": "command", "command": command}]});
            if let Some(matcher) = matcher {
                entry["matcher"] = serde_json::Value::String((*matcher).to_owned());
            }
            hooks.insert((*event).to_owned(), serde_json::json!([entry]));
        }
        let wired = serde_json::json!({"hooks": hooks}).to_string();
        assert!(claude_settings_run_hooks(&wired, "agentdocker"));
        let mut disabled: serde_json::Value = serde_json::from_str(&wired).unwrap();
        disabled["disableAllHooks"] = true.into();
        assert!(!claude_settings_run_hooks(
            &disabled.to_string(),
            "agentdocker"
        ));
        let mut partial: serde_json::Value = serde_json::from_str(&wired).unwrap();
        partial["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("PreToolUse");
        assert!(!claude_settings_run_hooks(
            &partial.to_string(),
            "agentdocker"
        ));
        for other in ["{}", "{broken", r#"{"hooks":"x"}"#, "null"] {
            assert!(!claude_settings_run_hooks(other, "agentdocker"), "{other}");
        }
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("settings.json");
        assert!(!claude_settings_file_runs_hooks(&file, "agentdocker"));
        std::fs::write(&file, &wired).unwrap();
        assert!(claude_settings_file_runs_hooks(&file, "agentdocker"));
    }

    #[test]
    fn invalid_hook_files_are_unverified_instead_of_missing() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("hooks.json");
        let spec = agentdocker_core::runtime::spec("codex").unwrap();
        assert_eq!(
            hooks_wiring_file(spec, &file, "agentdocker"),
            Wiring::Missing
        );
        for raw in ["{broken", "[]", "null", r#"{"hooks":[]}"#] {
            std::fs::write(&file, raw).unwrap();
            assert_eq!(
                hooks_wiring_file(spec, &file, "agentdocker"),
                Wiring::Unverified
            );
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(
            hooks_wiring_file(spec, &file, "agentdocker"),
            Wiring::Unverified
        );
    }

    /// A settings file wired for every event but the one a release began
    /// to require is Missing, and says which event; a file wired for all
    /// of them is Wired with nothing missing; no file at all misses every
    /// event; a broken file is Unverified and names none, since there is
    /// nothing to add to it.
    #[test]
    fn missing_hooks_are_named() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("settings.json");
        let spec = agentdocker_core::runtime::spec("claude-code").unwrap();
        let every: Vec<&str> = hook_events("claude-code").iter().map(|(e, _)| *e).collect();
        assert_eq!(hooks_missing_file(spec, &file, "agentdocker"), every);
        let entry = |event: &str| {
            let matcher = hook_events("claude-code")
                .iter()
                .find(|(e, _)| *e == event)
                .and_then(|(_, m)| *m);
            let mut entry = serde_json::json!({
                "hooks": [{"type": "command", "command": "/opt/agentdocker hook claude-code"}]
            });
            if let Some(matcher) = matcher {
                entry["matcher"] = serde_json::Value::String(matcher.to_owned());
            }
            entry
        };
        let mut hooks = serde_json::Map::new();
        for event in every.iter().filter(|e| **e != "StopFailure") {
            hooks.insert(event.to_string(), serde_json::json!([entry(event)]));
        }
        let mut settings = serde_json::json!({"model": "opus", "hooks": hooks});
        std::fs::write(&file, settings.to_string()).unwrap();
        assert_eq!(
            hooks_wiring_file(spec, &file, "agentdocker"),
            Wiring::Missing
        );
        assert_eq!(
            hooks_missing_file(spec, &file, "agentdocker"),
            vec!["StopFailure"],
            "the one event the file lacks"
        );
        settings["hooks"]["StopFailure"] = serde_json::json!([entry("StopFailure")]);
        std::fs::write(&file, settings.to_string()).unwrap();
        assert_eq!(hooks_wiring_file(spec, &file, "agentdocker"), Wiring::Wired);
        assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
        for malformed in [
            serde_json::json!(42),
            serde_json::Value::Null,
            serde_json::json!([]),
        ] {
            let mut invalid = settings.clone();
            invalid["hooks"]["StopFailure"][0]["matcher"] = malformed;
            std::fs::write(&file, invalid.to_string()).unwrap();
            assert_eq!(
                hooks_wiring_file(spec, &file, "agentdocker"),
                Wiring::Unverified
            );
            assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
            assert!(!hooks_configuration_matches_for(
                &invalid,
                "agentdocker",
                "claude-code"
            ));
            assert!(missing_hook_events(&invalid, "agentdocker", "claude-code").is_empty());
        }
        for malformed in [
            serde_json::json!("bad"),
            serde_json::Value::Null,
            serde_json::json!([42]),
        ] {
            let mut invalid = settings.clone();
            invalid["hooks"]["StopFailure"][0]["hooks"] = malformed;
            std::fs::write(&file, invalid.to_string()).unwrap();
            assert_eq!(
                hooks_wiring_file(spec, &file, "agentdocker"),
                Wiring::Unverified
            );
            assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
            assert!(missing_hook_events(&invalid, "agentdocker", "claude-code").is_empty());
        }
        for malformed in [
            serde_json::json!("false"),
            serde_json::json!(0),
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let mut invalid = settings.clone();
            invalid["disableAllHooks"] = malformed;
            std::fs::write(&file, invalid.to_string()).unwrap();
            assert_eq!(
                hooks_wiring_file(spec, &file, "agentdocker"),
                Wiring::Unverified
            );
            assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
            assert!(!hooks_configuration_matches_for(
                &invalid,
                "agentdocker",
                "claude-code"
            ));
            assert!(missing_hook_events(&invalid, "agentdocker", "claude-code").is_empty());
        }
        settings["disableAllHooks"] = serde_json::Value::Bool(false);
        std::fs::write(&file, settings.to_string()).unwrap();
        assert_eq!(hooks_wiring_file(spec, &file, "agentdocker"), Wiring::Wired);
        assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
        settings["disableAllHooks"] = serde_json::Value::Bool(true);
        std::fs::write(&file, settings.to_string()).unwrap();
        assert_eq!(hooks_missing_file(spec, &file, "agentdocker"), every);
        std::fs::write(&file, "{broken").unwrap();
        assert_eq!(
            hooks_wiring_file(spec, &file, "agentdocker"),
            Wiring::Unverified
        );
        assert!(hooks_missing_file(spec, &file, "agentdocker").is_empty());
    }

    pub(super) fn machine() -> (tempfile::TempDir, Roots) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let apps = tmp.path().join("Applications");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        for cli in ["claude", "codex"] {
            #[cfg(unix)]
            let path = {
                let path = bin.join(cli);
                std::fs::write(&path, "#!/bin/sh\necho 9.9.9\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            };
            #[cfg(windows)]
            let path = {
                let path = bin.join(format!("{cli}.cmd"));
                std::fs::write(&path, "@echo off\r\necho 9.9.9\r\n").unwrap();
                path
            };
            // Run once here, with no deadline: a new executable's first
            // run waits on the operating system's assessment of it (on
            // macOS a tenth of a second alone, and seconds while other
            // tests in the same run have it assess their fresh copies of
            // the test binary, as the launcher fixtures do). A version is
            // read under a deadline only once that has been paid.
            let first = std::process::Command::new(&path)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(first.status.success(), "{}", path.display());
        }
        std::fs::create_dir_all(apps.join("Claude.app/Contents")).unwrap();
        let roots = Roots {
            codex_home: None,
            claude_config_dir: None,
            home,
            path: vec![bin],
            install_dirs: vec![],
            desktop_dirs: vec![],
            app_dirs: vec![apps],
            browser_dirs: vec![],
            shell: None,
            zdotdir: None,
            versions: false,
            hook_stamps: None,
        };
        (tmp, roots)
    }

    #[test]
    fn inventory_reports_what_is_installed_and_what_is_wired() {
        let (_tmp, roots) = machine();
        let home = roots.home.clone();
        std::fs::write(
            home.join(".codex/config.toml"),
            "[projects.\"/x\"]\ntrust_level = \"trusted\"\n\n[mcp_servers.agentdocker]\ncommand = \"/opt/agentdocker\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"other":{"command":"x"}}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/opt/agentdocker hook claude-code"}]}]}}"#,
        )
        .unwrap();

        // A file that is not executable is not a CLI, and a name in some
        // other field is a mention, not a registration.
        std::fs::write(roots.path[0].join("gemini"), "not a program").unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"mcpServers":{"x":{"command":"cat","env":{"NOTE":"agentdocker"}}}}"#,
        )
        .unwrap();

        let all = inventory(&roots, "agentdocker").unwrap();
        assert_eq!(all.len(), RUNTIMES.len());
        let by = |name: &str| all.iter().find(|r| r.name == name).unwrap().clone();
        let claude = by("claude-code");
        assert!(claude.installed());
        #[cfg(unix)]
        assert!(claude.cli.as_ref().unwrap().ends_with("bin/claude"));
        #[cfg(windows)]
        assert!(claude.cli.as_ref().unwrap().ends_with("bin/claude.cmd"));
        assert!(claude.apps.is_empty(), "the CLI is separate from Desktop");
        assert_eq!(by("claude-desktop").apps[0].label, "Claude Desktop");
        assert_eq!(by("claude-desktop").hooks, Wiring::Unsupported);
        assert!(claude.config_dir.is_some());
        assert_eq!(claude.mcp, Wiring::Missing, "another server is not ours");
        assert_eq!(
            claude.hooks,
            Wiring::Missing,
            "one event is not the complete adapter"
        );
        let codex = by("codex");
        assert!(codex.installed());
        assert_eq!(codex.mcp, Wiring::Wired);
        assert_eq!(codex.hooks, Wiring::Missing);
        let gemini = by("gemini-cli");
        assert!(!gemini.installed(), "a non-executable file is not a CLI");
        assert_eq!(
            gemini.mcp,
            Wiring::Missing,
            "a name outside command and args is not wiring"
        );
        assert_eq!(by("aider").mcp, Wiring::Unsupported);
    }

    #[test]
    fn cli_and_desktop_identities_do_not_share_integration_health() {
        let (_tmp, mut roots) = machine();
        roots.install_dirs = std::mem::take(&mut roots.path);
        for bundle in ["Codex.app", "ChatGPT.app"] {
            std::fs::create_dir_all(roots.app_dirs[0].join(bundle)).unwrap();
        }
        std::fs::write(
            roots.home.join(".codex/config.toml"),
            "[mcp_servers.agentdocker]\ncommand = \"agentdocker\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();
        let all = inventory(&roots, "agentdocker").unwrap();
        let codex = all.iter().find(|r| r.name == "codex").unwrap();
        assert!(
            codex.cli.is_some(),
            "GUI inventory searches standard install locations"
        );
        assert!(codex.apps.is_empty());
        assert_eq!(codex.mcp, Wiring::Wired);
        for name in ["codex-desktop", "chatgpt"] {
            let app = all.iter().find(|r| r.name == name).unwrap();
            assert!(app.installed());
            assert_eq!(app.apps.len(), 1);
            assert!(app.cli.is_none());
            assert!(app.config_dir.is_none());
            assert_eq!(app.mcp, Wiring::Unsupported);
        }
        // Inventory's fallback must not certify a bare MCP executable against
        // a PATH that the GUI/daemon did not inherit.
        let helper = roots.install_dirs[0].join(if cfg!(windows) {
            "agentdocker.cmd"
        } else {
            "agentdocker"
        });
        std::fs::copy(codex.cli.as_ref().unwrap(), helper).unwrap();
        let check = health::inspect(
            agentdocker_core::runtime::spec("codex").unwrap(),
            &roots,
            "agentdocker",
        );
        assert_eq!(check[0].status, health::Status::ExecutableMissing);
    }

    #[test]
    fn codex_override_and_explicit_mcp_commands_determine_wiring() {
        let (_tmp, mut roots) = machine();
        let spec = agentdocker_core::runtime::spec("codex").unwrap();
        let alternate = roots.home.join("alternate-codex");
        std::fs::create_dir(&alternate).unwrap();
        roots.codex_home = Some(alternate.clone());
        let path = mcp_config_path(spec, &roots).unwrap();
        assert_eq!(path, alternate.join("config.toml"));
        for (command, args, enabled, expected) in [
            ("/opt/agentdocker", "[\"mcp\"]", true, Wiring::Wired),
            ("cat", "[\"agentdocker-notes\"]", true, Wiring::Unverified),
            ("/opt/agentdocker", "[\"mcp\"]", false, Wiring::Unverified),
            ("/opt/agentdocker", "[\"ps\"]", true, Wiring::Unverified),
            (
                "/opt/agentdocker",
                "[42, \"mcp\"]",
                true,
                Wiring::Unverified,
            ),
        ] {
            let config = format!(
                "[mcp_servers.agentdocker]\ncommand = {command:?}\nargs = {args}\nenabled = {enabled}\n"
            );
            std::fs::write(&path, config).unwrap();
            assert_eq!(mcp_wiring(spec, &roots, "agentdocker"), expected);
        }
    }

    #[test]
    fn claude_channel_registration_is_recognized_without_broadening_other_commands() {
        let (_tmp, roots) = machine();
        let spec = agentdocker_core::runtime::spec("claude-code").unwrap();
        let path = mcp_config_path(spec, &roots).unwrap();
        let channel = ["mcp", "--runtime", "claude-code", "--claude-channel"];
        for (args, enabled, expected) in [
            (channel.to_vec(), true, Wiring::Wired),
            (vec!["mcp", "--runtime", "claude-code"], true, Wiring::Wired),
            (channel.to_vec(), false, Wiring::Unverified),
            (
                vec!["mcp", "--runtime", "codex", "--claude-channel"],
                true,
                Wiring::Unverified,
            ),
            (
                vec![
                    "mcp",
                    "--runtime",
                    "claude-code",
                    "--claude-channel",
                    "extra",
                ],
                true,
                Wiring::Unverified,
            ),
        ] {
            let raw = serde_json::json!({"mcpServers":{"agentdocker":{
                "command":"agentdocker", "args":args, "enabled":enabled
            }}})
            .to_string();
            std::fs::write(&path, &raw).unwrap();
            assert_eq!(mcp_wiring(spec, &roots, "agentdocker"), expected, "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        assert!(!mcp_command_matches(
            Some("agentdocker"),
            &channel,
            "agentdocker",
            "codex"
        ));
        assert!(!mcp_command_matches(
            Some("wrapper"),
            &channel,
            "agentdocker",
            "claude-code"
        ));
    }

    #[test]
    fn inventory_preserves_reserved_errors_across_json_and_toml() {
        let (_tmp, roots) = machine();
        for name in ["gemini-cli", "codex"] {
            let spec = agentdocker_core::runtime::spec(name).unwrap();
            let path = mcp_config_path(spec, &roots).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            assert_eq!(mcp_wiring(spec, &roots, "agentdocker").symbol(), "no");
            let good =
                serde_json::json!({"command":"agentdocker", "args":["mcp", "--runtime", name]});
            let cases = [
                (serde_json::json!({}), "no"),
                (
                    serde_json::json!({"other":{"command":"cat", "args":["notes"]}}),
                    "no",
                ),
                (serde_json::json!({"alias":good}), "yes"),
                (serde_json::json!({"agentdocker":good}), "yes"),
                (
                    serde_json::json!({"agentdocker":{"command":"agentdocker", "args":["mcp", "--runtime", "wrong-runtime"]}, "alias":good}),
                    "unverified",
                ),
                (
                    serde_json::json!({"agentdocker":{"command":"agentdocker", "args":["mcp"], "disabled":true}, "alias":good}),
                    "unverified",
                ),
                (
                    serde_json::json!({"agentdocker":{"command":"agentdocker", "args":["mcp"], "enabled":false}}),
                    "unverified",
                ),
                (
                    serde_json::json!({"agentdocker":{"command":"agentdocker", "args":[42,"mcp"]}}),
                    "unverified",
                ),
                (serde_json::json!({"agentdocker":"malformed"}), "unverified"),
            ];
            for (servers, expected) in cases {
                let value = serde_json::json!({if name == "codex" {"mcp_servers"} else {"mcpServers"}: servers});
                let raw = if name == "codex" {
                    toml::to_string(&value).unwrap()
                } else {
                    value.to_string()
                };
                std::fs::write(&path, &raw).unwrap();
                let result = mcp_wiring(spec, &roots, "agentdocker");
                assert_eq!(result.symbol(), expected, "{name}: {raw}");
                assert_eq!(
                    result.needs_review(),
                    matches!(expected, "no" | "unverified")
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
            }
            std::fs::write(&path, "invalid configuration").unwrap();
            assert_eq!(
                mcp_wiring(spec, &roots, "agentdocker").symbol(),
                "unverified"
            );
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            assert_eq!(
                mcp_wiring(spec, &roots, "agentdocker").symbol(),
                "unverified"
            );
        }
        let state = Wiring::Unverified;
        assert_eq!(serde_json::to_string(&state).unwrap(), "\"unverified\"");
        assert_eq!(
            serde_json::from_str::<Wiring>("\"unverified\"").unwrap(),
            state
        );
    }

    #[test]
    fn versions_come_from_the_cli_when_asked() {
        let (_tmp, mut roots) = machine();
        roots.versions = true;
        let claude = inventory(&roots, "agentdocker")
            .unwrap()
            .into_iter()
            .find(|r| r.name == "claude-code")
            .unwrap();
        assert_eq!(claude.version.as_deref(), Some("9.9.9"));
    }

    /// agy's own settings are read, never written: none is no settings,
    /// and anything not a JSON object is said, not guessed at.
    #[test]
    fn the_persons_antigravity_settings_are_read_as_they_are() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        assert_eq!(antigravity_person_settings(home.path()).unwrap(), json!({}));
        let folder = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("settings.json");
        std::fs::write(&file, "  \n").unwrap();
        assert_eq!(antigravity_person_settings(home.path()).unwrap(), json!({}));
        std::fs::write(&file, r#"{"model":"m"}"#).unwrap();
        assert_eq!(
            antigravity_person_settings(home.path()).unwrap(),
            json!({"model": "m"})
        );
        for bad in ["not json", "[1]", "\"text\""] {
            std::fs::write(&file, bad).unwrap();
            assert!(antigravity_person_settings(home.path()).is_err(), "{bad}");
        }
    }

    /// agy trusts exact folders: one listed, by whatever path reaches it,
    /// and not one inside it.
    #[cfg(unix)]
    #[test]
    fn agy_trusts_a_listed_folder_by_any_path_to_it() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let inside = project.join("worktree");
        std::fs::create_dir_all(&inside).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let settings = json!({"trustedWorkspaces": [link.to_string_lossy()]});
        assert!(antigravity_trusts(&settings, &project));
        assert!(antigravity_trusts(&settings, &link));
        assert!(
            !antigravity_trusts(&settings, &inside),
            "exact folders only"
        );
        assert!(!antigravity_trusts(&json!({}), &project));
        assert!(!antigravity_trusts(
            &json!({"trustedWorkspaces": "x"}),
            &project
        ));
    }

    /// The Antigravity CLI keeps a file of named hooks. Only the one
    /// AgentDocker names is its own to judge, put into the shape the
    /// other runtimes' files have: a plain handler as a group of one, a
    /// tool event's group as it is, the entry's switch as the whole set's.
    #[test]
    fn the_antigravity_hooks_file_is_judged_by_its_one_named_hook() {
        use serde_json::json;
        let command = "/opt/agentdocker/bin/agentdocker hook antigravity || true";
        let handler = json!({"type": "command", "command": command, "timeout": 10});
        // The turn's end has room for a standby.
        let stop = json!({"type": "command", "command": command, "timeout": 3600});
        let ours = json!({
            "SessionStart": [handler],
            "PreInvocation": [handler],
            "PreToolUse": [{"matcher": "*", "hooks": [handler]}],
            "PostToolUse": [{"matcher": "*", "hooks": [handler]}],
            "Stop": [stop],
        });
        let file = json!({
            "lint-checker": {"PostToolUse": [{"matcher": "run_command", "hooks": [
                {"type": "command", "command": "./scripts/lint.sh"}]}]},
            "agentdocker": ours,
        });
        assert!(hooks_run("antigravity", &file, "agentdocker"));
        let common = hooks_document("antigravity", file.clone());
        assert_eq!(common["hooks"]["Stop"], json!([{"hooks": [stop]}]));
        // An entry from before standbys, its turn end at ten seconds, is
        // not set up: the standby would be killed at ten.
        let mut older = file.clone();
        older["agentdocker"]["Stop"] = json!([handler]);
        assert!(!hooks_run("antigravity", &older, "agentdocker"));
        assert_eq!(
            missing_hook_events(
                &hooks_document("antigravity", older),
                "agentdocker",
                "antigravity"
            ),
            ["Stop"]
        );
        assert_eq!(
            common["hooks"]["PreToolUse"],
            json!([{"matcher": "*", "hooks": [handler]}])
        );
        assert!(common.get("lint-checker").is_none(), "nobody else's hooks");
        assert!(missing_hook_events(&common, "agentdocker", "antigravity").is_empty());
        // The bare command, without the shell's fail-open, is the same adapter.
        assert!(hook_command_matches_for(
            "/opt/agentdocker/bin/agentdocker hook antigravity",
            "agentdocker",
            "antigravity"
        ));
        assert!(hook_command_matches_for(
            command,
            "agentdocker",
            "antigravity"
        ));
        assert_eq!(
            fail_open("agentdocker hook antigravity"),
            "agentdocker hook antigravity || true"
        );
        for other in [
            "/opt/agentdocker/bin/agentdocker hook antigravity || false",
            "/opt/agentdocker/bin/agentdocker hook antigravity ; rm -rf x",
            "/opt/agentdocker/bin/agentdocker hook codex || true",
            "/opt/other/bin/tool hook antigravity || true",
        ] {
            assert!(
                !hook_command_matches_for(other, "agentdocker", "antigravity"),
                "{other}"
            );
        }

        // No entry of ours: never set up, every event missing.
        let without = json!({"lint-checker": file["lint-checker"]});
        assert!(!hooks_run("antigravity", &without, "agentdocker"));
        assert_eq!(
            missing_hook_events(
                &hooks_document("antigravity", without),
                "agentdocker",
                "antigravity"
            )
            .len(),
            5
        );
        assert!(!hooks_run("antigravity", &json!({}), "agentdocker"));
        // One event short, or a tool event that is not asked about every tool.
        let mut short = file.clone();
        short["agentdocker"].as_object_mut().unwrap().remove("Stop");
        assert_eq!(
            missing_hook_events(
                &hooks_document("antigravity", short),
                "agentdocker",
                "antigravity"
            ),
            vec!["Stop"]
        );
        let mut narrow = file.clone();
        narrow["agentdocker"]["PreToolUse"][0]["matcher"] = json!("edit_file");
        assert_eq!(
            missing_hook_events(
                &hooks_document("antigravity", narrow),
                "agentdocker",
                "antigravity"
            ),
            vec!["PreToolUse"]
        );
        // Switched off: it runs nothing.
        let mut off = file.clone();
        off["agentdocker"]["enabled"] = json!(false);
        assert!(!hooks_run("antigravity", &off, "agentdocker"));
        assert_eq!(
            hooks_document("antigravity", off)["disableAllHooks"],
            json!(true)
        );
        // Malformed is unknown, not missing: no event is named.
        for malformed in [
            json!({"agentdocker": "x"}),
            json!({"agentdocker": {"Stop": "x"}}),
            json!({"agentdocker": {"enabled": "no", "Stop": [handler]}}),
        ] {
            let common = hooks_document("antigravity", malformed.clone());
            assert!(!hook_configuration_shape_valid(&common), "{malformed}");
            assert!(missing_hook_events(&common, "agentdocker", "antigravity").is_empty());
            assert!(!hooks_run("antigravity", &malformed, "agentdocker"));
        }
        // Another runtime's document is its own shape already.
        let claude = json!({"hooks": {"Stop": [{"hooks": [handler]}]}});
        assert_eq!(hooks_document("claude-code", claude.clone()), claude);
        // And a runtime without an adapter has no events to install.
        assert!(hook_events("gemini-cli").is_empty() && hook_events("opencode").is_empty());
        assert_eq!(hook_events("antigravity").len(), 5);
        // On Windows that CLI's hooks are not installed at all, and no
        // other runtime's are affected.
        let spec = |name| agentdocker_core::runtime::spec(name).unwrap();
        assert!(hooks_supported_on(spec("antigravity"), false));
        assert!(!hooks_supported_on(spec("antigravity"), true));
        for name in ["claude-code", "codex"] {
            assert!(hooks_supported_on(spec(name), true) && hooks_supported_on(spec(name), false));
        }
        assert!(!hooks_supported_on(spec("gemini-cli"), false));
    }

    /// A project's hooks file that runs our adapter beside the provider's
    /// own file that runs it too is a copy: each event of a session there
    /// runs the adapter once from each. One of our commands is enough to
    /// count; hooks switched off, another tool's command, a missing file
    /// and the provider's own file reached through the home folder are not.
    #[test]
    fn a_projects_hooks_file_beside_the_providers_own_is_a_copy() {
        use serde_json::json;
        let spec = |name| agentdocker_core::runtime::spec(name).unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        let project = temporary.path().join("project");
        let roots = Roots::bare(&home);
        let write = |file: &Path, document: &serde_json::Value| {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, document.to_string()).unwrap();
        };
        let claude = spec("claude-code");
        let command = claude_hook_command(Path::new("/opt/agentdocker")).unwrap();
        let one_event =
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": command}]}]}});
        let provider = hook_config_path(claude, &roots);
        let shared = project.join(".claude/settings.json");
        let local = project.join(".claude/settings.local.json");
        let folders = [project.clone(), project.clone()];

        // Nothing at the provider's: a project's own file is no copy.
        write(&shared, &one_event);
        assert!(hooks_file_runs_adapter(
            "claude-code",
            &shared,
            "agentdocker"
        ));
        assert!(duplicate_hook_files(claude, &roots, &folders, "agentdocker").is_empty());
        assert_eq!(
            project_hook_files_running(claude, &roots, &folders, "agentdocker"),
            std::slice::from_ref(&shared),
            "a folder named twice is read once"
        );

        write(&provider, &one_event);
        assert_eq!(
            duplicate_hook_files(claude, &roots, &folders, "agentdocker"),
            std::slice::from_ref(&shared)
        );
        write(&local, &one_event);
        assert_eq!(
            duplicate_hook_files(claude, &roots, &folders, "agentdocker"),
            [shared.clone(), local.clone()],
            "Claude Code's local settings run hooks too"
        );
        assert_eq!(
            project_copy_removal("claude-code", &shared),
            "`agentdocker hook uninstall claude-code` in its folder"
        );
        assert_eq!(
            project_copy_removal("claude-code", &local),
            "taking AgentDocker's entries out of it by hand"
        );
        std::fs::remove_file(&local).unwrap();

        // Switched off, or somebody else's command, runs none of ours.
        let mut off = one_event.clone();
        off["disableAllHooks"] = true.into();
        write(&shared, &off);
        assert!(!hooks_file_runs_adapter(
            "claude-code",
            &shared,
            "agentdocker"
        ));
        write(
            &shared,
            &json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "./lint.sh"}]}]}}),
        );
        assert!(duplicate_hook_files(claude, &roots, &folders, "agentdocker").is_empty());
        std::fs::write(&shared, "not json").unwrap();
        assert!(!hooks_file_runs_adapter(
            "claude-code",
            &shared,
            "agentdocker"
        ));
        assert!(!hooks_file_runs_adapter(
            "claude-code",
            &project.join("absent.json"),
            "agentdocker"
        ));

        // Claude Code started in the home folder reads the provider's own
        // file as the project's: it is not a copy of itself.
        assert!(
            duplicate_hook_files(claude, &roots, std::slice::from_ref(&home), "agentdocker")
                .is_empty()
        );

        // The Antigravity CLI's file names its hooks; ours counts.
        let antigravity = spec("antigravity");
        if hooks_supported(antigravity) {
            let named = json!({"agentdocker": {"Stop": [{"type": "command",
                "command": "/opt/agentdocker hook antigravity || true", "timeout": 3600}]}});
            let workspace = project.join(".agents/hooks.json");
            write(&workspace, &named);
            assert!(duplicate_hook_files(antigravity, &roots, &folders, "agentdocker").is_empty());
            write(&hook_config_path(antigravity, &roots), &named);
            assert_eq!(
                duplicate_hook_files(antigravity, &roots, &folders, "agentdocker"),
                std::slice::from_ref(&workspace)
            );
            let check = health::duplicated(antigravity, &roots, &folders, "agentdocker").unwrap();
            assert_eq!(check.status, health::Status::Duplicated);
            assert_eq!(
                check.configuration.as_deref(),
                Some(hook_config_path(antigravity, &roots).as_path())
            );
            assert!(
                check.detail.contains(&workspace.display().to_string()),
                "{}",
                check.detail
            );
            assert!(
                check
                    .detail
                    .contains("agentdocker hook uninstall antigravity"),
                "{}",
                check.detail
            );
            let mut off = named.clone();
            off["agentdocker"]["enabled"] = false.into();
            write(&workspace, &off);
            assert!(health::duplicated(antigravity, &roots, &folders, "agentdocker").is_none());
        }
    }
}
