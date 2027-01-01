//! The agent runtimes AgentDocker knows how to find on a machine and wire
//! itself into: which command each one is, which desktop app, where it
//! keeps its configuration, and how it takes an MCP server or hooks.
//!
//! This is the table behind `agentdocker runtimes` and `agentdocker
//! setup`. It is data, not I/O: the host crate does the looking.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The complete Claude Code hook adapter, shared by installation and inventory.
pub const CLAUDE_CODE_EDIT_MATCHER: &str = "Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Glob";

/// Events required for complete observation and lifecycle coverage.
pub const CLAUDE_CODE_HOOKS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some(CLAUDE_CODE_EDIT_MATCHER)),
    ("PostToolUse", None),
    ("Stop", None),
    ("StopFailure", None),
    ("SessionEnd", None),
    // A permission prompt or question dialog: the session waits for the person.
    ("Notification", None),
    // The permission dialog as it opens, with the tool it is for: observed,
    // never answered.
    ("PermissionRequest", None),
    // A subagent of the session starting and finishing: the session's own
    // activity, never an agent of its own.
    ("SubagentStart", None),
    ("SubagentStop", None),
    // The session's shell changed directory: its branch is read again.
    ("CwdChanged", None),
];

/// The Claude Code events whose hooks run asynchronously: their output and
/// exit status are ignored, so they never answer for the session and never
/// delay it. Everything they do is report.
pub const CLAUDE_CODE_ASYNC_HOOKS: &[&str] = &[
    "StopFailure",
    "PermissionRequest",
    "SubagentStart",
    "SubagentStop",
    "CwdChanged",
];

/// Activity observations plus prompt/tool/Stop inbox delivery. MCP also
/// provides explicit reads and the remaining coordination tools.
pub const CODEX_ACTIVITY_HOOKS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", None),
    ("PostToolUse", None),
    ("PreCompact", None),
    ("PostCompact", None),
    ("Stop", None),
    ("Interrupt", None),
    // The conversation ending: a plain terminal session leaves with it.
    ("SessionEnd", None),
    // A subagent of the conversation starting and finishing: the
    // conversation's own activity, never an agent of its own.
    ("SubagentStart", None),
    ("SubagentStop", None),
];

/// The name AgentDocker's hooks carry in the Antigravity CLI's
/// `hooks.json`, where every hook is a named entry: the one key setup
/// writes and removal deletes, with whatever else the file names left as
/// it is.
pub const ANTIGRAVITY_HOOK_NAME: &str = "agentdocker";

/// Every tool, in the Antigravity CLI's matcher syntax. Its tools are
/// named by the CLI and the list is not published, so the adapter is
/// asked about each and looks at what the call names: a file it reads, a
/// file it writes, or neither.
pub const ANTIGRAVITY_TOOL_MATCHER: &str = "*";

/// The Antigravity CLI's events: its session's start, each call to the
/// model (the first of a turn is the person's prompt, the later ones are
/// between tools), each tool before and after, and the turn's end. It
/// has no event for a session ending; its process going is that.
pub const ANTIGRAVITY_HOOKS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("PreInvocation", None),
    ("PreToolUse", Some(ANTIGRAVITY_TOOL_MATCHER)),
    ("PostToolUse", Some(ANTIGRAVITY_TOOL_MATCHER)),
    ("Stop", None),
];

/// Seconds the Antigravity CLI gives AgentDocker's turn-end hook: room
/// for a standby ([`crate::agent::Standby`]). An unarmed turn's end
/// answers in a second whatever this says.
pub const ANTIGRAVITY_STOP_TIMEOUT_SECONDS: u64 = 3600;

/// The least timeout an installed hook of `runtime` must have for `event`
/// to count as set up: the Antigravity CLI's turn end, which a standby
/// waits in. Every other event has none.
pub fn hook_timeout_floor(runtime: &str, event: &str) -> Option<u64> {
    (runtime == "antigravity" && event == "Stop").then_some(ANTIGRAVITY_STOP_TIMEOUT_SECONDS)
}

/// The rule that lets AgentDocker's own MCP tools run in an Antigravity CLI
/// session without asking: agy's own form, for the server setup names.
pub const ANTIGRAVITY_TOOLS_RULE: &str = "mcp(agentdocker/*)";

/// The Antigravity CLI's session-only settings (`--settings`) for a launch,
/// from the person's own `settings.json` (`person`, read only): agy replaces
/// each top-level key `--settings` names, so a key is given whole, the
/// person's values kept. `worktree` is added to their trusted workspaces;
/// `allow_tools` adds [`ANTIGRAVITY_TOOLS_RULE`] to their `permissions.allow`,
/// their deny and ask rules kept. `None` when there is nothing to say.
pub fn antigravity_settings(
    person: &serde_json::Value,
    worktree: Option<&str>,
    allow_tools: bool,
) -> Option<serde_json::Value> {
    use serde_json::{Value, json};
    let mut settings = serde_json::Map::new();
    if let Some(worktree) = worktree {
        let mut trusted: Vec<Value> = person
            .get("trustedWorkspaces")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !trusted.iter().any(|path| path.as_str() == Some(worktree)) {
            trusted.push(json!(worktree));
        }
        settings.insert("trustedWorkspaces".into(), Value::Array(trusted));
    }
    if allow_tools {
        let mut permissions = person
            .get("permissions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut allow: Vec<Value> = permissions
            .get("allow")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !allow
            .iter()
            .any(|rule| rule.as_str() == Some(ANTIGRAVITY_TOOLS_RULE))
        {
            allow.push(json!(ANTIGRAVITY_TOOLS_RULE));
        }
        permissions.insert("allow".into(), Value::Array(allow));
        settings.insert("permissions".into(), Value::Object(permissions));
    }
    (!settings.is_empty()).then_some(Value::Object(settings))
}

/// An Antigravity CLI launch command relaunched for the session it ran:
/// its first prompt (`-i`/`--prompt-interactive`) is not given again, and
/// it resumes `conversation` (`--conversation`) instead of starting
/// another. Any earlier choice of conversation (`--conversation`, `-r`,
/// `--resume`, `-c`, `--continue`) is replaced.
pub fn antigravity_relaunch(command: &[String], conversation: &str) -> Vec<String> {
    let mut kept = Vec::new();
    let mut words = command.iter();
    if let Some(program) = words.next() {
        kept.push(program.clone());
    }
    let valued = [
        "-i",
        "--prompt-interactive",
        "--conversation",
        "-r",
        "--resume",
    ];
    let switches = ["-c", "--continue"];
    let mut tail = Vec::new();
    while let Some(word) = words.next() {
        if word == "--" {
            tail.push(word.clone());
            tail.extend(words.cloned());
            break;
        }
        if valued.contains(&word.as_str()) {
            words.next();
            continue;
        }
        if valued
            .iter()
            .any(|flag| word.starts_with(&format!("{flag}=")))
        {
            continue;
        }
        if switches.contains(&word.as_str())
            || switches
                .iter()
                .any(|flag| word.starts_with(&format!("{flag}=")))
        {
            continue;
        }
        kept.push(word.clone());
    }
    kept.extend(["--conversation".to_owned(), conversation.to_owned()]);
    kept.extend(tail);
    kept
}

/// The hook events AgentDocker's adapter expects a runtime to have
/// installed, with the matcher each needs; empty for a runtime without
/// one.
pub fn hook_events(runtime: &str) -> &'static [(&'static str, Option<&'static str>)] {
    match runtime {
        "codex" => CODEX_ACTIVITY_HOOKS,
        "claude-code" => CLAUDE_CODE_HOOKS,
        "antigravity" => ANTIGRAVITY_HOOKS,
        _ => &[],
    }
}

/// How a runtime registers MCP servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpWiring {
    /// An `mcpServers` object in a JSON file, relative to the home
    /// directory.
    JsonServers { file: &'static str },
    /// `[mcp_servers.<name>]` tables in a TOML file, relative to the home
    /// directory.
    TomlServers { file: &'static str },
    /// OpenCode's `mcp` object in a JSON file, relative to the home
    /// directory: each server is `{"type": "local", "command": [executable,
    /// args…], "enabled": true}`, the command one array with its arguments.
    OpencodeJson { file: &'static str },
    /// Declared in each agent's own configuration file rather than in one
    /// of the runtime's: Docker Agent reads its MCP servers from the
    /// `toolsets` of the YAML that describes the agent. There is no file
    /// for setup to register in once; `setup docker-agent --agent <file>`
    /// edits the agent file the person names ([`crate::docker_agent`]).
    AgentConfig,
    /// Not known to take one.
    None,
}

pub use crate::docker_agent::docker_agent_toolset;

/// A vendor's browser extension: an agent that works inside the browser.
/// Its sessions run there and on the vendor's side, so nothing on this
/// machine speaks for them. AgentDocker can find the extension and say
/// so; it cannot list, message or lease for what the extension is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserExtension {
    /// The Web Store item id: the directory the extension is unpacked
    /// into under a Chromium-family profile's `Extensions`.
    pub id: &'static str,
    pub label: &'static str,
}

/// One capability in the conformance list every runtime is held to.
///
/// A runtime is [`SupportTier::Supported`] only when it passes every
/// capability in [`Self::ALL`] on this platform; one with a partial
/// integration is [`SupportTier::Partial`] and names the exact
/// capabilities it lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// CLI, desktop app, or browser extension detected on the machine, and
    /// running sessions recognised in the process table where the runtime
    /// runs as a local CLI session.
    Discovery,
    /// `agentdocker setup <runtime>` wires the runtime and
    /// `setup --remove <runtime>` restores user files byte-for-byte.
    SetupAndRemoval,
    /// A session registers itself on start without manual `register`.
    SelfRegistration,
    /// A session reports its active model (`reported_model`).
    ModelReport,
    /// A session holds project roles, respects role tool limits, and
    /// participates in `role:<name>` rooms.
    Roles,
    /// File edits acquire path leases beforehand and refuse paths held by
    /// another agent.
    EditLeases,
    /// Queued messages reach a running session between tool calls or model
    /// turns without waiting for the person's next prompt.
    MidTurnMessages,
    /// An idle session is woken by an arriving message with no typed line
    /// and no time or wake-count limit a person must mind.
    IdleWake,
    /// AgentDocker launches the runtime (`task start`, crews, `Agentfile`)
    /// carrying its initial prompt.
    ManagedLaunch,
    /// `ps` and the desktop app's Tools and Agents views distinguish live,
    /// listening, waiting-for-prompt, and unconfigured states truthfully.
    TruthfulStatus,
    /// Resuming an ended conversation returns to the same agent record, keeping
    /// its id, name, role, cards, and leases.
    ResumeOwnRecord,
}

impl Capability {
    /// Every capability a runtime must pass to be [`SupportTier::Supported`],
    /// in canonical display order.
    pub const ALL: &'static [Self] = &[
        Self::Discovery,
        Self::SetupAndRemoval,
        Self::SelfRegistration,
        Self::ModelReport,
        Self::Roles,
        Self::EditLeases,
        Self::MidTurnMessages,
        Self::IdleWake,
        Self::ManagedLaunch,
        Self::TruthfulStatus,
        Self::ResumeOwnRecord,
    ];

    /// Short human-readable name for tables, chips, and prose.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Discovery => "discovery",
            Self::SetupAndRemoval => "setup and removal",
            Self::SelfRegistration => "self-registration",
            Self::ModelReport => "model report",
            Self::Roles => "roles",
            Self::EditLeases => "edit leases",
            Self::MidTurnMessages => "mid-turn messages",
            Self::IdleWake => "idle wake",
            Self::ManagedLaunch => "managed launch",
            Self::TruthfulStatus => "truthful status",
            Self::ResumeOwnRecord => "resume own record",
        }
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Where AgentDocker's integration for a runtime stands on a platform,
/// derived from [`RuntimeSpec::capabilities_on`] against [`Capability::ALL`].
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SupportTier {
    /// Passes every capability in [`Capability::ALL`].
    Supported,
    /// Has a local integration beyond discovery and lacks one or more
    /// capabilities in [`Capability::ALL`].
    Partial,
    /// Inventoried on the machine when present; no local integration
    /// beyond discovery is claimed.
    #[default]
    InventoryOnly,
}

const DISCOVERY_ONLY: &[Capability] = &[Capability::Discovery];

const MCP_ONLY_CAPABILITIES: &[Capability] = &[
    Capability::Discovery,
    Capability::SetupAndRemoval,
    Capability::SelfRegistration,
    Capability::Roles,
    Capability::TruthfulStatus,
];

const MCP_ONLY_NO_DISCOVERY: &[Capability] = &[
    Capability::SetupAndRemoval,
    Capability::SelfRegistration,
    Capability::Roles,
    Capability::TruthfulStatus,
];

pub mod opencode;

const OPENCODE_CAPABILITIES: &[Capability] = &[
    Capability::Discovery,
    Capability::SetupAndRemoval,
    Capability::SelfRegistration,
    Capability::ModelReport,
    Capability::Roles,
    Capability::EditLeases,
    Capability::TruthfulStatus,
    Capability::ResumeOwnRecord,
];

/// How a runtime's command line asks to resume an earlier session.
///
/// A parsed request is only what the process asked for; the runtime's hooks or
/// plugin still vouch for which session actually started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeSyntax {
    /// Option flags anywhere before `--`.
    Flags {
        /// Flags that take an optional session or conversation id
        /// (`--flag id`, `--flag=id`, or bare `--flag` for a picker).
        session_flags: &'static [&'static str],
        /// Flags that resume without naming a session id (for example
        /// `--continue`, `-c`, or `--from-pr`).
        continue_flags: &'static [&'static str],
        /// Boolean flags that branch into a fresh conversation instead of
        /// reopening the named session (for example Claude's `--fork-session`).
        fork_flags: &'static [&'static str],
        /// Flags that unconditionally consume the next argument as their value,
        /// so a value matching a resume flag is skipped.
        value_flags: &'static [&'static str],
    },
    /// A dedicated subcommand (`<runtime> [options] <name> [options] [session]`).
    Subcommand {
        /// Subcommand word (for example `"resume"`).
        name: &'static str,
        /// Boolean flags after `name` that select the latest session without an id.
        last_flags: &'static [&'static str],
        /// Known flags that take the next word (unless followed by `=`).
        value_flags: &'static [&'static str],
        /// Known boolean flags (without `=`).
        bool_flags: &'static [&'static str],
        /// When true, any unrecognised option rejects the command line instead
        /// of guessing whether it consumed the next word.
        strict: bool,
    },
}

const CLAUDE_CODE_RESUME: ResumeSyntax = ResumeSyntax::Flags {
    session_flags: &["--resume", "-r"],
    continue_flags: &["--continue", "-c", "--from-pr"],
    fork_flags: &["--fork-session"],
    value_flags: &[
        "--add-dir",
        "--agent",
        "--agents",
        "--allowed-tools",
        "--allowedTools",
        "--append-system-prompt",
        "--append-system-prompt-file",
        "--autocompact",
        "--betas",
        "--channels",
        "--debug-file",
        "--disallowed-tools",
        "--disallowedTools",
        "--effort",
        "--environment",
        "--fallback-model",
        "--file",
        "--input-format",
        "--json-schema",
        "--max-budget-usd",
        "--max-turns",
        "--mcp-config",
        "--model",
        "-n",
        "--name",
        "--output-format",
        "--permission-mode",
        "--permission-prompts",
        "--plugin-dir",
        "--plugin-url",
        "--remote-control-session-name-prefix",
        "--session-id",
        "--setting-sources",
        "--settings",
        "--system-prompt",
        "--system-prompt-file",
        "--system-prompt-snapshot",
        "--tools",
    ],
};

// `--yolo` is the bypass flag's hidden spelling.
const CODEX_RESUME: ResumeSyntax = ResumeSyntax::Subcommand {
    name: "resume",
    last_flags: &["--last"],
    value_flags: &[
        "-c",
        "--config",
        "--enable",
        "--disable",
        "--remote",
        "--remote-auth-token-env",
        "-m",
        "--model",
        "--local-provider",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-C",
        "--cd",
        "--add-dir",
        "-a",
        "--ask-for-approval",
    ],
    bool_flags: &[
        "--strict-config",
        "--oss",
        "--approve-for-me",
        "--dangerously-bypass-approvals-and-sandbox",
        "--yolo",
        "--full-auto",
        "--dangerously-bypass-hook-trust",
        "--worktree",
        "--search",
        "--no-alt-screen",
        "--no-daemon",
        "--all",
        "--include-non-interactive",
    ],
    strict: true,
};

const ANTIGRAVITY_RESUME: ResumeSyntax = ResumeSyntax::Flags {
    session_flags: &["--conversation", "--resume", "-r"],
    continue_flags: &["--continue", "-c"],
    fork_flags: &[],
    value_flags: &[
        "--add-dir",
        "--agent",
        "--effort",
        "-i",
        "--prompt-interactive",
        "--input-format",
        "--json-schema",
        "--log-file",
        "--mode",
        "--model",
        "--output-format",
        "-p",
        "--print",
        "--prompt",
        "--print-timeout",
        "--project",
        "--remote-agent",
        "--settings",
    ],
};

const OPENCODE_RESUME: ResumeSyntax = ResumeSyntax::Flags {
    session_flags: &["--session", "-s"],
    continue_flags: &["--continue", "-c"],
    fork_flags: &[],
    value_flags: &[
        "--agent",
        "--attach",
        "--command",
        "-f",
        "--file",
        "--format",
        "--hostname",
        "--log-level",
        "-m",
        "--model",
        "--port",
        "--prompt",
        "--title",
        "--variant",
    ],
};

/// How AgentDocker binds a pre-launch role/standby grant when a person starts
/// an interactive terminal session through `agentdocker start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchBinding {
    /// `agentdocker start` registers a `(pid, born)` pre-launch grant via
    /// `prepare_launch` and starts the runtime (`exec` or owned-PTY child)
    /// whose hooks register under that `(pid, born)`.
    ExecPid,
    /// AgentDocker's own launcher runs in the person's process tree, registers
    /// the child session, and calls `role_assign` right after `register`.
    OwnedLauncher,
}

/// One runtime AgentDocker can recognise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeSpec {
    /// The runtime name agents register with: `claude-code`, `codex`, ...
    pub name: &'static str,
    pub vendor: &'static str,
    pub label: &'static str,
    /// Executable names to look for on `PATH`, in order of preference.
    pub clis: &'static [&'static str],
    /// Desktop apps of the same vendor, as (bundle file name, label).
    pub apps: &'static [(&'static str, &'static str)],
    /// Known Linux desktop-entry IDs and their labels. Presence is inventory only.
    pub linux_apps: &'static [(&'static str, &'static str)],
    /// Browser extensions of the same vendor. Presence is inventory only:
    /// their sessions are not observable from this machine.
    pub extensions: &'static [BrowserExtension],
    /// The configuration directory, relative to the home directory.
    pub config_dir: Option<&'static str>,
    pub mcp: McpWiring,
    /// AgentDocker ships a hooks adapter for it.
    pub hooks: bool,
    /// Its hooks or plugin adapter supplies a trusted provider `session_id`
    /// that can vouch for session identity on resume and offline repair.
    pub vouches_session_identity: bool,
    /// Whether this runtime runs one conversation per live OS process so
    /// resuming a conversation already live on another process must be refused
    /// (`live_session` conflict) rather than creating a second agent record.
    /// Enabled for `claude-code` and `antigravity`; `codex` (shared app-server
    /// hosting many threads) and `opencode` (multi-session server/plugin) stay
    /// disabled until their per-conversation live guards are designed.
    pub refuses_live_duplicate_session: bool,
    /// Command-line syntax this runtime uses to resume an earlier session.
    pub resume: Option<ResumeSyntax>,
    /// Its turn-end hook can stand by for messages (with an idle-wake standby
    /// fallback option in `agentdocker start` and `agentdocker standby`).
    pub standby: bool,
    /// How `agentdocker start` binds a person's pre-launch role grant to a
    /// session it launches; `None` for runtimes without guided terminal launch.
    pub launch_binding: Option<LaunchBinding>,
    /// Conformance capabilities this runtime passes on macOS (and on other
    /// platforms unless [`Self::linux_capabilities`] or
    /// [`Self::windows_capabilities`] overrides them).
    pub capabilities: &'static [Capability],
    pub linux_capabilities: Option<&'static [Capability]>,
    pub windows_capabilities: Option<&'static [Capability]>,
}

/// Every runtime the table knows, in display order.
pub const RUNTIMES: &[RuntimeSpec] = &[
    RuntimeSpec {
        name: "claude-code",
        vendor: "Anthropic",
        label: "Claude Code",
        clis: &["claude"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".claude"),
        mcp: McpWiring::JsonServers {
            file: ".claude.json",
        },
        hooks: true,
        vouches_session_identity: true,
        refuses_live_duplicate_session: true,
        resume: Some(CLAUDE_CODE_RESUME),
        standby: false,
        launch_binding: Some(LaunchBinding::ExecPid),
        capabilities: Capability::ALL,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "claude-desktop",
        vendor: "Anthropic",
        label: "Claude Desktop",
        clis: &[],
        apps: &[("Claude.app", "Claude Desktop")],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some("Library/Application Support/Claude"),
        mcp: if cfg!(target_os = "macos") {
            McpWiring::JsonServers {
                file: "Library/Application Support/Claude/claude_desktop_config.json",
            }
        } else {
            McpWiring::None
        },
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: MCP_ONLY_CAPABILITIES,
        linux_capabilities: Some(&[]),
        windows_capabilities: Some(&[]),
    },
    RuntimeSpec {
        name: "claude-browser",
        vendor: "Anthropic",
        label: "Claude (browser extension)",
        clis: &[],
        apps: &[],
        linux_apps: &[],
        extensions: &[BrowserExtension {
            id: "fcoeoabgfenejglbffodgkkbkcdhcgfn",
            label: "Claude",
        }],
        config_dir: None,
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "codex",
        vendor: "OpenAI",
        label: "Codex",
        clis: &["codex"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".codex"),
        mcp: McpWiring::TomlServers {
            file: ".codex/config.toml",
        },
        hooks: true,
        vouches_session_identity: true,
        refuses_live_duplicate_session: false,
        resume: Some(CODEX_RESUME),
        standby: false,
        launch_binding: Some(LaunchBinding::OwnedLauncher),
        capabilities: Capability::ALL,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "codex-desktop",
        vendor: "OpenAI",
        label: "Codex desktop",
        clis: &[],
        apps: &[("Codex.app", "Codex")],
        linux_apps: &[],
        extensions: &[],
        config_dir: None,
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: Some(&[]),
        windows_capabilities: Some(&[]),
    },
    RuntimeSpec {
        name: "chatgpt",
        vendor: "OpenAI",
        label: "ChatGPT",
        clis: &[],
        apps: &[("ChatGPT.app", "ChatGPT")],
        linux_apps: &[],
        extensions: &[],
        config_dir: None,
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: Some(&[]),
        windows_capabilities: Some(&[]),
    },
    RuntimeSpec {
        name: "chatgpt-browser",
        vendor: "OpenAI",
        label: "ChatGPT (browser extension)",
        clis: &[],
        apps: &[],
        linux_apps: &[],
        extensions: &[BrowserExtension {
            id: "hehggadaopoacecdllhhajmbjkdcmajg",
            label: "ChatGPT",
        }],
        config_dir: None,
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "gemini-cli",
        vendor: "Google",
        label: "Gemini CLI",
        clis: &["gemini"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".gemini"),
        mcp: McpWiring::JsonServers {
            file: ".gemini/settings.json",
        },
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: MCP_ONLY_CAPABILITIES,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    // Google's terminal agent beside the Gemini CLI: its own binary
    // (`agy`, running as `antigravity`), its own session state under
    // `.gemini/antigravity-cli`, and the MCP servers and hooks it shares
    // with the other Antigravity surfaces under `.gemini/config`.
    RuntimeSpec {
        name: "antigravity",
        vendor: "Google",
        label: "Antigravity CLI",
        clis: &["agy"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".gemini/antigravity-cli"),
        mcp: McpWiring::JsonServers {
            file: ".gemini/config/mcp_config.json",
        },
        hooks: true,
        vouches_session_identity: true,
        refuses_live_duplicate_session: true,
        resume: Some(ANTIGRAVITY_RESUME),
        standby: true,
        launch_binding: Some(LaunchBinding::ExecPid),
        capabilities: Capability::ALL,
        linux_capabilities: None,
        windows_capabilities: Some(MCP_ONLY_CAPABILITIES),
    },
    RuntimeSpec {
        name: "cursor",
        vendor: "Cursor",
        label: "Cursor",
        clis: &["cursor-agent"],
        apps: &[("Cursor.app", "Cursor")],
        linux_apps: &[("cursor.desktop", "Cursor")],
        extensions: &[],
        config_dir: Some(".cursor"),
        mcp: McpWiring::JsonServers {
            file: ".cursor/mcp.json",
        },
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: MCP_ONLY_CAPABILITIES,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "windsurf",
        vendor: "Codeium",
        label: "Windsurf",
        clis: &[],
        apps: &[("Windsurf.app", "Windsurf")],
        linux_apps: &[("windsurf.desktop", "Windsurf")],
        extensions: &[],
        config_dir: Some(".codeium/windsurf"),
        mcp: McpWiring::JsonServers {
            file: ".codeium/windsurf/mcp_config.json",
        },
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: MCP_ONLY_CAPABILITIES,
        linux_capabilities: None,
        windows_capabilities: Some(MCP_ONLY_NO_DISCOVERY),
    },
    RuntimeSpec {
        name: "copilot",
        vendor: "GitHub",
        label: "Copilot CLI",
        clis: &["copilot"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".copilot"),
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "vscode",
        vendor: "Microsoft",
        label: "VS Code (editor)",
        clis: &[],
        apps: &[("Visual Studio Code.app", "VS Code")],
        linux_apps: &[
            ("code.desktop", "VS Code"),
            ("code-insiders.desktop", "VS Code Insiders"),
            ("com.visualstudio.code.desktop", "VS Code"),
        ],
        extensions: &[],
        config_dir: Some(".vscode"),
        // An editor bundle does not prove an agent extension is installed.
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: Some(&[]),
    },
    RuntimeSpec {
        name: "aider",
        vendor: "Aider",
        label: "Aider",
        clis: &["aider"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: None,
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "goose",
        vendor: "Block",
        label: "Goose",
        clis: &["goose"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".config/goose"),
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "amp",
        vendor: "Sourcegraph",
        label: "Amp",
        clis: &["amp"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".config/amp"),
        mcp: McpWiring::None,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: DISCOVERY_ONLY,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    RuntimeSpec {
        name: "opencode",
        vendor: "OpenCode",
        label: "OpenCode",
        clis: &["opencode"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".config/opencode"),
        mcp: McpWiring::OpencodeJson {
            file: ".config/opencode/opencode.json",
        },
        hooks: false,
        vouches_session_identity: true,
        refuses_live_duplicate_session: false,
        resume: Some(OPENCODE_RESUME),
        standby: false,
        launch_binding: None,
        capabilities: OPENCODE_CAPABILITIES,
        linux_capabilities: None,
        windows_capabilities: None,
    },
    // Docker's agent runtime (formerly cagent): it runs the model loop
    // itself from a YAML file per agent, and ships both standalone and as
    // the Docker CLI plugin behind `docker agent`. Its earlier name still
    // works as a command, and its configuration directory kept that name
    // (`--config-dir` defaults to `~/.config/cagent`).
    RuntimeSpec {
        name: "docker-agent",
        vendor: "Docker",
        label: "Docker Agent",
        clis: &["docker-agent", "cagent"],
        apps: &[],
        linux_apps: &[],
        extensions: &[],
        config_dir: Some(".config/cagent"),
        mcp: McpWiring::AgentConfig,
        hooks: false,
        vouches_session_identity: false,
        refuses_live_duplicate_session: false,
        resume: None,
        standby: false,
        launch_binding: None,
        capabilities: MCP_ONLY_CAPABILITIES,
        linux_capabilities: None,
        windows_capabilities: None,
    },
];

/// What every listing says under a runtime that works inside the browser,
/// so that nobody waits for a session that cannot appear.
pub const IN_BROWSER: &str = "Sessions in the browser run there and on the vendor's side; nothing on this machine speaks for them, so AgentDocker cannot list, message or lease for them — unless one joins through the remote connector (`agentdocker connector`), which gives it the messaging tools and nothing that touches a checkout. A bridge the browser launches for a command-line tool is that tool's helper, not a session, and adopting it is refused.";

/// The table row for a runtime name.
pub fn spec(name: &str) -> Option<&'static RuntimeSpec> {
    RUNTIMES.iter().find(|r| r.name == name)
}

/// Whether `runtime` ships a hook or plugin adapter whose `session_id` vouches
/// for the provider session on resume and offline identity repair.
pub fn vouches_session_identity(runtime: &str) -> bool {
    spec(runtime).is_some_and(|spec| spec.vouches_session_identity)
}

/// Whether `runtime` refuses registering a second live process for a provider
/// conversation already held by another live process in the same project.
pub fn refuses_live_duplicate_session(runtime: &str) -> bool {
    spec(runtime).is_some_and(|spec| spec.refuses_live_duplicate_session)
}

/// Whether AgentDocker is wired into one of a runtime's channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wiring {
    /// The runtime has no such channel, or AgentDocker has no adapter for
    /// it yet.
    #[default]
    Unsupported,
    Missing,
    /// Configuration exists but is invalid, disabled or conflicts with the adapter.
    Unverified,
    Wired,
}

impl Wiring {
    /// A supported channel that needs inspection before use.
    pub fn needs_review(self) -> bool {
        matches!(self, Self::Missing | Self::Unverified)
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Unsupported => "-",
            Self::Missing => "no",
            Self::Unverified => "unverified",
            Self::Wired => "yes",
        }
    }
}

/// A desktop app found on the machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledApp {
    pub label: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// A vendor's browser extension found in a browser profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledExtension {
    pub label: String,
    /// The browser it is installed in: `Chrome`, `Brave`, ...
    pub browser: String,
    /// The profile within that browser, when it is not the only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The native messaging host the browser launches for it: a vendor's
    /// bridge from the extension to a program on this machine. The bridge
    /// is that program's helper, not a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge: Option<PathBuf>,
}

/// The support tier and missing capabilities for a named runtime on this
/// platform (`std::env::consts::OS`). Unknown runtime names read as
/// [`SupportTier::InventoryOnly`] lacking every capability.
pub fn support_of(name: &str) -> (SupportTier, Vec<Capability>) {
    match spec(name) {
        Some(spec) => (spec.support_tier(), spec.missing_capabilities()),
        None => (SupportTier::InventoryOnly, Capability::ALL.to_vec()),
    }
}

/// Deserialize `RuntimeInfoWire.unfinished_setup` leniently so a future
/// `Phase` word or extended wire shape degrades this optional field to `None`
/// instead of failing the entire `runtimes` response parse.
fn deserialize_lenient_unfinished<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<crate::setup::UnfinishedSetup>, D::Error> {
    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

#[derive(Deserialize)]
struct RuntimeInfoWire {
    name: String,
    vendor: String,
    label: String,
    #[serde(default)]
    cli: Option<PathBuf>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    apps: Vec<InstalledApp>,
    #[serde(default)]
    extensions: Vec<InstalledExtension>,
    #[serde(default)]
    incomplete: Vec<String>,
    #[serde(default)]
    config_dir: Option<PathBuf>,
    mcp: Wiring,
    hooks: Wiring,
    #[serde(default)]
    shell: Wiring,
    #[serde(default)]
    hooks_missing: Vec<String>,
    #[serde(default)]
    running: usize,
    #[serde(default)]
    support_tier: Option<SupportTier>,
    #[serde(default)]
    missing_capabilities: Option<Vec<Capability>>,
    #[serde(default, deserialize_with = "deserialize_lenient_unfinished")]
    unfinished_setup: Option<crate::setup::UnfinishedSetup>,
}

impl From<RuntimeInfoWire> for RuntimeInfo {
    fn from(wire: RuntimeInfoWire) -> Self {
        let (fallback_tier, fallback_missing) = support_of(&wire.name);
        Self {
            name: wire.name,
            vendor: wire.vendor,
            label: wire.label,
            cli: wire.cli,
            version: wire.version,
            apps: wire.apps,
            extensions: wire.extensions,
            incomplete: wire.incomplete,
            config_dir: wire.config_dir,
            mcp: wire.mcp,
            hooks: wire.hooks,
            shell: wire.shell,
            hooks_missing: wire.hooks_missing,
            running: wire.running,
            support_tier: wire.support_tier.unwrap_or(fallback_tier),
            missing_capabilities: wire.missing_capabilities.unwrap_or(fallback_missing),
            unfinished_setup: wire.unfinished_setup,
        }
    }
}

/// What `agentdocker runtimes` reports for one runtime.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RuntimeInfoWire")]
pub struct RuntimeInfo {
    pub name: String,
    pub vendor: String,
    pub label: String,
    /// The CLI on PATH or in a standard installation directory, when found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub apps: Vec<InstalledApp>,
    /// The vendor's browser extension, once per browser profile it is
    /// installed in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<InstalledExtension>,
    /// What the inventory could not read within its bounds — a special,
    /// oversized or unreadable file, a directory with too many entries —
    /// each named with the reason. An empty list means the inventory is
    /// whole; a capped scan is never reported as absence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
    /// The configuration directory, when it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<PathBuf>,
    pub mcp: Wiring,
    pub hooks: Wiring,
    /// Whether the person's shell starts this runtime with what lets
    /// AgentDocker wake an idle session — for Claude Code, the channel
    /// flag on every terminal `claude` (`setup --shell`). Unsupported for
    /// every other runtime, and for a shell we do not know.
    #[serde(default)]
    pub shell: Wiring,
    /// The hook events our command is not wired for, when `hooks` is
    /// `Missing`: what setup would add. A release that requires a new
    /// event turns a wired machine into a missing one, and this is what
    /// says so rather than "needs setup" alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks_missing: Vec<String>,
    /// Processes of this runtime seen by the daemon's last scan that no
    /// registered agent claims.
    #[serde(default)]
    pub running: usize,
    /// Where AgentDocker's integration for this runtime stands on this
    /// platform, separate from whether the tool is installed or wired here.
    pub support_tier: SupportTier,
    /// Capabilities in [`Capability::ALL`] this runtime lacks on this
    /// platform; empty iff [`Self::support_tier`] is
    /// [`SupportTier::Supported`].
    pub missing_capabilities: Vec<Capability>,
    /// The latest unfinished setup attempt that still applies to this runtime,
    /// when one exists in `<home>/setup/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfinished_setup: Option<crate::setup::UnfinishedSetup>,
}

impl RuntimeInfo {
    /// Something of this runtime is on the machine.
    pub fn installed(&self) -> bool {
        self.cli.is_some() || !self.apps.is_empty() || !self.extensions.is_empty()
    }

    /// The runtime works inside a browser: it has no command and no
    /// application of its own, only an extension, so its sessions are not
    /// observable from this machine.
    pub fn in_browser(&self) -> bool {
        spec(&self.name).is_some_and(RuntimeSpec::in_browser)
    }

    /// The hooks were installed, but by an earlier version: our command is
    /// wired for some of the events this version expects and not for the
    /// rest (`hooks_missing`). Running setup for the runtime again adds
    /// them. Missing every event is not outdated — that is hooks never set
    /// up, or disabled.
    pub fn hooks_outdated(&self) -> bool {
        self.hooks == Wiring::Missing
            && !self.hooks_missing.is_empty()
            && self.hooks_missing.len() < hook_events(&self.name).len()
    }

    /// What fixes outdated hooks: setup for this runtime again.
    pub fn hooks_fix(&self) -> String {
        format!("agentdocker setup {}", self.name)
    }

    fn partial_details(&self) -> String {
        let mut detail = self.missing_capabilities_words();
        if self.name == "opencode" {
            detail.push_str(", guided start, reconnect, verified listener authentication");
            if let Some(note) = opencode::version_note(self.version.as_deref()) {
                detail.push_str(". ");
                detail.push_str(&note);
            }
        }
        detail
    }

    /// Comma-separated labels of [`Self::missing_capabilities`].
    pub fn missing_capabilities_words(&self) -> String {
        self.missing_capabilities
            .iter()
            .map(|cap| cap.label())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The `SUPPORT` column in `agentdocker runtimes`: strictly the tier
    /// and what is missing, separate from wiring and machine state.
    pub fn support_column(&self) -> String {
        match self.support_tier {
            SupportTier::Supported => "supported".to_owned(),
            SupportTier::Partial if self.missing_capabilities.is_empty() => "partial".to_owned(),
            SupportTier::Partial => {
                format!("partial: lacks {}", self.partial_details())
            }
            SupportTier::InventoryOnly => "none".to_owned(),
        }
    }

    /// Sentence-cased tier label for the desktop app's Tools page.
    pub fn support_label(&self) -> String {
        match self.support_tier {
            SupportTier::Supported => "Supported".to_owned(),
            SupportTier::Partial if self.missing_capabilities.is_empty() => "Partial".to_owned(),
            SupportTier::Partial => {
                format!("Partial · lacks {}", self.partial_details())
            }
            SupportTier::InventoryOnly => "None".to_owned(),
        }
    }
}

impl RuntimeSpec {
    /// See [`RuntimeInfo::in_browser`].
    pub fn in_browser(&self) -> bool {
        !self.extensions.is_empty() && self.clis.is_empty() && self.apps.is_empty()
    }

    /// Conformance capabilities this runtime passes on this platform.
    pub fn capabilities(&self) -> &'static [Capability] {
        self.capabilities_on(std::env::consts::OS)
    }

    /// Conformance capabilities this runtime passes on `os` (`"macos"`,
    /// `"linux"`, `"windows"`).
    pub fn capabilities_on(&self, os: &str) -> &'static [Capability] {
        match os {
            "linux" => self.linux_capabilities.unwrap_or(self.capabilities),
            "windows" => self.windows_capabilities.unwrap_or(self.capabilities),
            _ => self.capabilities,
        }
    }

    /// Capabilities in [`Capability::ALL`] this runtime lacks on this
    /// platform.
    pub fn missing_capabilities(&self) -> Vec<Capability> {
        self.missing_capabilities_on(std::env::consts::OS)
    }

    /// Capabilities in [`Capability::ALL`] this runtime lacks on `os`.
    pub fn missing_capabilities_on(&self, os: &str) -> Vec<Capability> {
        let declared = self.capabilities_on(os);
        Capability::ALL
            .iter()
            .copied()
            .filter(|cap| !declared.contains(cap))
            .collect()
    }

    /// Support tier on this platform.
    pub fn support_tier(&self) -> SupportTier {
        self.support_tier_on(std::env::consts::OS)
    }

    /// Support tier on `os`: [`SupportTier::Supported`] iff every
    /// capability in [`Capability::ALL`] is passed,
    /// [`SupportTier::Partial`] when at least one integration capability
    /// beyond [`Capability::Discovery`] is passed, and
    /// [`SupportTier::InventoryOnly`] otherwise.
    pub fn support_tier_on(&self, os: &str) -> SupportTier {
        let declared = self.capabilities_on(os);
        if Capability::ALL.iter().all(|cap| declared.contains(cap)) {
            SupportTier::Supported
        } else if declared.iter().any(|cap| *cap != Capability::Discovery) {
            SupportTier::Partial
        } else {
            SupportTier::InventoryOnly
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's settings keep the person's own values whole, since agy
    /// replaces each key it is given, and add only the worktree and the
    /// rule for AgentDocker's own tools.
    #[test]
    fn a_sessions_settings_keep_the_persons_own_and_add_only_ours() {
        use serde_json::json;
        let person = json!({
            "model": "m",
            "trustedWorkspaces": ["/work/app"],
            "permissions": {"allow": ["command(git)"], "deny": ["mcp(other/*)"]},
        });
        assert_eq!(
            antigravity_settings(&person, None, false),
            None,
            "nothing to say"
        );
        let both = antigravity_settings(
            &person,
            Some("/work/app/.agentdocker/worktrees/card-1"),
            true,
        )
        .unwrap();
        assert_eq!(
            both["trustedWorkspaces"],
            json!(["/work/app", "/work/app/.agentdocker/worktrees/card-1"])
        );
        assert_eq!(
            both["permissions"],
            json!({"allow": ["command(git)", ANTIGRAVITY_TOOLS_RULE], "deny": ["mcp(other/*)"]})
        );
        assert!(
            both.get("model").is_none(),
            "a key not named stays the person's"
        );
        let again = antigravity_settings(&both, Some("/work/app"), true).unwrap();
        assert_eq!(
            again["trustedWorkspaces"], both["trustedWorkspaces"],
            "never twice"
        );
        assert_eq!(again["permissions"], both["permissions"]);
        let bare = antigravity_settings(&json!({}), None, true).unwrap();
        assert_eq!(
            bare,
            json!({"permissions": {"allow": [ANTIGRAVITY_TOOLS_RULE]}})
        );
        assert_eq!(ANTIGRAVITY_TOOLS_RULE, "mcp(agentdocker/*)");
    }

    /// A relaunch resumes the conversation and never gives the first
    /// prompt again; another choice of conversation gives way to it.
    #[test]
    fn a_relaunch_resumes_its_conversation_without_its_first_prompt() {
        let words = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            antigravity_relaunch(
                &words(&[
                    "/bin/agy",
                    "--settings",
                    "{}",
                    "-i",
                    "Work on card AD-1",
                    "--model",
                    "m"
                ]),
                "c-2"
            ),
            words(&[
                "/bin/agy",
                "--settings",
                "{}",
                "--model",
                "m",
                "--conversation",
                "c-2"
            ])
        );
        assert_eq!(
            antigravity_relaunch(
                &words(&[
                    "/bin/agy",
                    "--prompt-interactive",
                    "x",
                    "--conversation",
                    "c-1",
                    "-r",
                    "c-0",
                    "-r=c-8",
                    "-i=first",
                    "--resume=c-9",
                    "--continue",
                    "-c",
                    "--continue=true",
                    "--model",
                    "m"
                ]),
                "c-2"
            ),
            words(&["/bin/agy", "--model", "m", "--conversation", "c-2"])
        );
        assert_eq!(
            antigravity_relaunch(&words(&["/bin/agy"]), "c-2"),
            words(&["/bin/agy", "--conversation", "c-2"])
        );
    }

    #[test]
    fn the_table_is_consistent() {
        let mut names: Vec<&str> = RUNTIMES.iter().map(|r| r.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), RUNTIMES.len(), "runtime names are unique");
        for r in RUNTIMES {
            assert!(
                !r.clis.is_empty() || !r.apps.is_empty() || !r.extensions.is_empty(),
                "{} is findable",
                r.name
            );
            for extension in r.extensions {
                assert!(
                    extension.id.len() == 32
                        && extension.id.bytes().all(|b| b.is_ascii_lowercase()),
                    "{} has a Web Store id",
                    r.name
                );
            }
            if r.in_browser() {
                assert!(
                    !r.hooks && r.mcp == McpWiring::None,
                    "{} runs in the browser and takes no adapter",
                    r.name
                );
            }
            assert!(!r.vendor.is_empty() && !r.label.is_empty());
            if r.hooks {
                assert!(matches!(r.name, "claude-code" | "codex" | "antigravity"));
                assert!(
                    !hook_events(r.name).is_empty(),
                    "{} has an adapter, so events to install",
                    r.name
                );
            } else {
                assert!(hook_events(r.name).is_empty(), "{}", r.name);
            }
            for os in ["macos", "linux", "windows"] {
                let caps = r.capabilities_on(os);
                let mut sorted = caps.to_vec();
                sorted.sort_unstable();
                sorted.dedup();
                assert_eq!(
                    caps,
                    sorted.as_slice(),
                    "{} capabilities on {os} must follow Capability::ALL order with no duplicates",
                    r.name
                );
                let tier = r.support_tier_on(os);
                let missing = r.missing_capabilities_on(os);
                assert_eq!(
                    tier == SupportTier::Supported,
                    missing.is_empty(),
                    "{} on {os}: Supported iff zero capabilities are missing",
                    r.name
                );
                if r.in_browser() {
                    assert_eq!(tier, SupportTier::InventoryOnly, "{} on {os}", r.name);
                }
            }
        }
        for os in ["macos", "linux"] {
            for supported in ["claude-code", "codex", "antigravity"] {
                let s = spec(supported).unwrap();
                assert_eq!(s.support_tier_on(os), SupportTier::Supported);
                assert!(s.missing_capabilities_on(os).is_empty());
            }
            let oc = spec("opencode").unwrap();
            assert_eq!(oc.support_tier_on(os), SupportTier::Partial);
            assert_eq!(
                oc.missing_capabilities_on(os),
                vec![
                    Capability::MidTurnMessages,
                    Capability::IdleWake,
                    Capability::ManagedLaunch
                ]
            );
        }
        for r in RUNTIMES {
            let resumes = r.capabilities.contains(&Capability::ResumeOwnRecord);
            assert_eq!(
                r.vouches_session_identity, resumes,
                "{}: vouches_session_identity must match ResumeOwnRecord capability",
                r.name
            );
            assert_eq!(
                r.resume.is_some(),
                resumes,
                "{}: resume syntax must be declared iff ResumeOwnRecord is supported",
                r.name
            );
            assert_eq!(vouches_session_identity(r.name), r.vouches_session_identity);
            if r.capabilities == MCP_ONLY_CAPABILITIES || r.capabilities == MCP_ONLY_NO_DISCOVERY {
                assert!(
                    r.missing_capabilities_on("macos")
                        .contains(&Capability::ResumeOwnRecord),
                    "{} lacks ResumeOwnRecord",
                    r.name
                );
            }
        }
        assert!(!vouches_session_identity("nope"));
        assert_eq!(
            spec("antigravity").unwrap().support_tier_on("windows"),
            SupportTier::Partial
        );
        assert_eq!(
            spec("claude-desktop").unwrap().support_tier_on("macos"),
            SupportTier::Partial
        );
        assert_eq!(
            spec("claude-desktop").unwrap().support_tier_on("linux"),
            SupportTier::InventoryOnly
        );
        assert_eq!(spec("codex").map(|r| r.vendor), Some("OpenAI"));
        assert!(spec("nope").is_none());
        // Docker Agent is found under either of its names and takes its
        // MCP servers per agent file, so no file of its own is wired.
        let docker = spec("docker-agent").unwrap();
        assert!(docker.clis.contains(&"docker-agent") && docker.clis.contains(&"cagent"));
        assert_eq!(docker.mcp, McpWiring::AgentConfig);
        assert!(!docker.hooks);
        assert_eq!(
            RUNTIMES
                .iter()
                .filter(|r| r.mcp == McpWiring::AgentConfig)
                .count(),
            1,
            "one runtime declares MCP servers per agent file"
        );
        let ids: Vec<&str> = RUNTIMES
            .iter()
            .flat_map(|r| r.extensions.iter().map(|e| e.id))
            .collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "extension ids are unique");
        assert!(spec("claude-browser").unwrap().in_browser());
        assert!(spec("chatgpt-browser").unwrap().in_browser());
        assert!(!spec("claude-code").unwrap().in_browser());
    }

    /// Hooks an earlier version installed lack only the events this one
    /// added: that is outdated, fixed by setup for the runtime. None of
    /// them is hooks never set up, and all of them wired is current.
    #[test]
    fn a_partly_wired_hook_set_is_outdated() {
        let (support_tier, missing_capabilities) = support_of("claude-code");
        let mut runtime = RuntimeInfo {
            name: "claude-code".into(),
            vendor: "Anthropic".into(),
            label: "Claude Code".into(),
            cli: None,
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Missing,
            shell: Wiring::Unsupported,
            hooks_missing: vec!["PermissionRequest".into(), "CwdChanged".into()],
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        assert_eq!(runtime.support_column(), "supported");
        assert_eq!(runtime.support_label(), "Supported");
        assert!(runtime.hooks_outdated());
        assert_eq!(runtime.hooks_fix(), "agentdocker setup claude-code");
        runtime.hooks_missing = hook_events("claude-code")
            .iter()
            .map(|(event, _)| (*event).to_owned())
            .collect();
        assert!(!runtime.hooks_outdated(), "never set up");
        runtime.hooks_missing.clear();
        assert!(!runtime.hooks_outdated());
        runtime.hooks = Wiring::Wired;
        assert!(!runtime.hooks_outdated());
        runtime.name = "codex".into();
        runtime.hooks = Wiring::Missing;
        runtime.hooks_missing = vec!["SessionEnd".into()];
        assert!(runtime.hooks_outdated());
        assert_eq!(runtime.hooks_fix(), "agentdocker setup codex");
        // Every event the adapter answers is one it installs, and the
        // asynchronous ones are among them.
        for event in CLAUDE_CODE_ASYNC_HOOKS {
            assert!(CLAUDE_CODE_HOOKS.iter().any(|(e, _)| e == event), "{event}");
        }
        assert!(hook_events("opencode").is_empty());
        // The Antigravity CLI: its two tool events are asked about every
        // tool, and it has no event for a session ending.
        let antigravity = hook_events("antigravity");
        for (event, matcher) in antigravity {
            assert_eq!(
                matcher.is_some(),
                matches!(*event, "PreToolUse" | "PostToolUse"),
                "{event}"
            );
        }
        assert!(antigravity.iter().all(|(event, _)| *event != "SessionEnd"));
        let spec = spec("antigravity").unwrap();
        assert_eq!((spec.vendor, spec.clis), ("Google", &["agy"][..]));
        assert_eq!(spec.launch_binding, Some(LaunchBinding::ExecPid));
        assert!(spec.standby);
        assert!(!crate::runtime::spec("claude-code").unwrap().standby);
        assert!(!crate::runtime::spec("codex").unwrap().standby);
        assert_eq!(
            crate::runtime::spec("claude-code").unwrap().launch_binding,
            Some(LaunchBinding::ExecPid)
        );
        assert_eq!(
            crate::runtime::spec("codex").unwrap().launch_binding,
            Some(LaunchBinding::OwnedLauncher)
        );
        for rt in RUNTIMES {
            if rt.support_tier_on("macos") == SupportTier::Supported {
                assert!(
                    rt.launch_binding.is_some(),
                    "supported runtime {} must declare launch_binding",
                    rt.name
                );
            }
        }
    }

    #[test]
    fn runtime_info_unfinished_setup_round_trips_and_defaults_to_none() {
        let legacy = serde_json::json!({
            "name": "codex",
            "vendor": "OpenAI",
            "label": "Codex",
            "mcp": "missing",
            "hooks": "missing",
        });
        let decoded: RuntimeInfo = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.unfinished_setup, None);
        let serialized = serde_json::to_value(&decoded).unwrap();
        assert!(
            serialized.get("unfinished_setup").is_none(),
            "absent unfinished_setup is omitted on the wire"
        );

        let mut with_unfinished = decoded;
        with_unfinished.unfinished_setup = Some(crate::setup::UnfinishedSetup {
            id: "11111111-1111-4111-8111-111111111111".into(),
            phase: crate::setup::Phase::Refused,
            write_state: crate::setup::WriteState::NeverWritten,
            reason: Some("Claude Code CLI is needed".into()),
            next_command: Some("agentdocker setup claude-code --preview".into()),
        });
        let round_trip: RuntimeInfo =
            serde_json::from_value(serde_json::to_value(&with_unfinished).unwrap()).unwrap();
        assert_eq!(
            round_trip.unfinished_setup,
            with_unfinished.unfinished_setup
        );

        // A future write_state word decodes to WriteState::Unknown without failing RuntimeInfo.
        let future_write_state: RuntimeInfo = serde_json::from_value(serde_json::json!({
            "name": "codex",
            "vendor": "OpenAI",
            "label": "Codex",
            "mcp": "missing",
            "hooks": "missing",
            "unfinished_setup": {
                "id": "11111111-1111-4111-8111-111111111111",
                "phase": "applying",
                "write_state": "migrating",
                "reason": "future daemon state"
            }
        }))
        .unwrap();
        assert_eq!(
            future_write_state
                .unfinished_setup
                .as_ref()
                .map(|u| u.write_state),
            Some(crate::setup::WriteState::Unknown)
        );

        // A future phase word in unfinished_setup degrades leniently to None rather than failing `runtimes`.
        let future_phase: RuntimeInfo = serde_json::from_value(serde_json::json!({
            "name": "codex",
            "vendor": "OpenAI",
            "label": "Codex",
            "mcp": "missing",
            "hooks": "missing",
            "unfinished_setup": {
                "id": "11111111-1111-4111-8111-111111111111",
                "phase": "future_phase",
                "write_state": "never_written"
            }
        }))
        .unwrap();
        assert_eq!(future_phase.name, "codex");
        assert_eq!(future_phase.unfinished_setup, None);
    }
}
