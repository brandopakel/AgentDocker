//! Saved setup plans contain private before/after snapshots, never printed.
//! Each file is replaced atomically. A multi-file plan can be resumed after
//! interruption; it never claims a filesystem-wide transaction.
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentdocker_core::runtime::{McpWiring, RUNTIMES, RuntimeInfo, RuntimeSpec, Wiring};
use agentdocker_core::setup::{Files, Phase, Refusal, RefusalKind, Step};
use agentdocker_core::{Request, Response};
use agentdocker_host::{
    dirs, project,
    runtimes::{self, Roots},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::Client;

mod shell;
pub(crate) use shell::shell_status;

const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct Change {
    runtime: String,
    channel: String,
    path: PathBuf,
    target: PathBuf,
    before: Option<String>,
    /// The file as the plan leaves it; `None` deletes it (a removal).
    after: Option<String>,
    /// A change that takes AgentDocker's wiring out, rather than adding it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removal: bool,
    /// A file that must be executable once written (a git hook): the
    /// owner's execute bit is set after the write, since a hook git
    /// cannot run is one it silently skips.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    executable: bool,
    /// The permission bits the file had before the plan, for a change
    /// that sets them: what undo puts back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<u32>,
    /// The permission bits a removal leaves the file with, where a receipt
    /// recorded them: a hook that comes back as the person had it comes
    /// back with the mode it had, not with the execute bit setup added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored_mode: Option<u32>,
    /// The folders AgentDocker made for this file, deepest first: one that
    /// was not there when the plan first wrote the file, or one that is
    /// AgentDocker's own by its name. Each goes, while it is empty,
    /// whenever the plan leaves the file absent; nothing in one is touched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    made: Vec<PathBuf>,
}

/// A registration only the provider's own tool can safely make.
///
/// Claude Code keeps its MCP servers in `~/.claude.json`, which is also
/// where it keeps its live application state — every project it has
/// opened, the account it is signed in as, what it has already told you
/// — and it rewrites that file throughout a session. Planning a
/// byte-for-byte replacement of it would mean a preflight that fails
/// whenever Claude Code has written since the preview, which is nearly
/// always, and because preflight covers every file before any edit it
/// would take the hooks change down with it.
///
/// So the plan carries the command instead of the bytes: `claude mcp
/// add` makes the entry and `claude mcp remove` takes it away, and
/// Claude Code stays the only writer of its own file. It is still
/// previewable and still undoable; what it is not is transactional with
/// the file edits, and a note in the plan says so.
#[derive(Debug, Serialize, Deserialize)]
struct Delegated {
    runtime: String,
    channel: String,
    /// The file the provider will write. Shown, never rewritten by us.
    path: PathBuf,
    /// Argv that makes the registration, and argv that removes it.
    add: Vec<String>,
    remove: Vec<String>,
    /// Whether apply durably recorded its intent to create this entry.
    /// Undo also requires exact ownership evidence in `expected`; intent
    /// alone cannot distinguish our add from another writer's add.
    #[serde(default)]
    created: bool,
    /// Exact planned entry, including a per-plan ownership nonce. Old
    /// receipts lack this evidence and cannot remove a present entry.
    #[serde(default)]
    expected: Option<Value>,
    /// Provider profile selected at preview; None deliberately removes any
    /// inherited override when resuming a plan for the default profile.
    #[serde(default)]
    config_dir: Option<PathBuf>,
    /// A removal: `add` takes the entry out and `remove` puts back exactly
    /// `expected`, the entry as the plan found it; `created` records that
    /// the plan took it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removal: bool,
}

/// Structured refusal returned by [`prepare_install_for`] so plain
/// `agentdocker setup` can record a `refused` receipt with its kind-derived
/// next command without scraping error text.
#[derive(Clone, Copy, Debug)]
struct InstallRefusal {
    kind: RefusalKind,
    message: &'static str,
}

impl std::fmt::Display for InstallRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for InstallRefusal {}

#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    format: u32,
    id: String,
    /// Where the plan stands, stored as its word. A receipt whose word
    /// names no phase does not load.
    phase: Phase,
    /// The stable executable planned for registrations; absent on a
    /// `refused` receipt that stopped before resolving one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<PathBuf>,
    /// Normalized runtime names passed on the command line; empty means all
    /// installed tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    targets: Vec<String>,
    changes: Vec<Change>,
    /// Absent from receipts written before delegated steps existed.
    #[serde(default)]
    delegated: Vec<Delegated>,
    notes: Vec<String>,
    /// What a removal found of AgentDocker's, or under its name, and did
    /// not take: a file the person edited, an entry that runs something
    /// else, one only the provider's own tool can take out. Each says
    /// what to do about it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kept: Vec<String>,
    /// Structured classification for a `refused` receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal_kind: Option<RefusalKind>,
    /// Redacted top-level reason this run stopped before completing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The command that continues from where this run stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_command: Option<String>,
}

impl Plan {
    /// Deliberately separate from serialization of the private snapshots.
    fn view(&self) -> Value {
        let changes = self
            .changes
            .iter()
            .map(|change| {
                json!({
                    "runtime":change.runtime, "channel":change.channel, "path":change.path,
                    "action": match (change.removal, change.before.is_some(), change.after.is_some()) {
                        (true, _, false) if change.channel == "backup" => "delete the backup AgentDocker left",
                        (true, _, false) => "delete the file AgentDocker installed",
                        (true, _, true) => "remove AgentDocker's entries",
                        (false, true, _) if change.channel == "agentfile" => "upgrade Agentfile",
                        (false, true, _) => "add to existing configuration",
                        (false, false, _) => "create configuration",
                    }
                })
            })
            // Listed among the file changes because they are the same
            // thing to the reader — one more registration this plan
            // makes and can take back — and because a window that only
            // counted file changes would grey out Apply on a plan whose
            // one remaining step is this.
            .chain(self.delegated.iter().map(|step| {
                json!({
                    "runtime":step.runtime, "channel":step.channel, "path":step.path,
                    "action": if step.removal {
                        format!("remove through `{}`", shown(&step.add))
                    } else {
                        format!("register through `{}`", shown(&step.add))
                    }
                })
            }))
            .collect::<Vec<_>>();
        let notes: Vec<&String> = self.kept.iter().chain(&self.notes).collect();
        let mut map = serde_json::Map::new();
        map.insert("id".into(), json!(self.id));
        map.insert("phase".into(), json!(self.phase));
        if let Some(executable) = &self.executable {
            map.insert("executable".into(), json!(executable));
        }
        if !self.targets.is_empty() {
            map.insert("targets".into(), json!(self.targets));
        }
        map.insert("changes".into(), json!(changes));
        map.insert("kept".into(), json!(self.kept));
        map.insert("notes".into(), json!(notes));
        if let Some(refusal_kind) = self.refusal_kind {
            map.insert("refusal_kind".into(), json!(refusal_kind));
        }
        if let Some(reason) = &self.reason {
            map.insert("reason".into(), json!(reason));
        }
        if let Some(next_command) = &self.next_command {
            map.insert("next_command".into(), json!(next_command));
        }
        Value::Object(map)
    }
}

fn normalized_targets(names: &[String]) -> Vec<String> {
    let mut out = names.to_vec();
    out.sort();
    out.dedup();
    out
}

/// Validate target runtime names and `--agent` before creating `<home>/setup`
/// or acquiring `setup.lock`, so invalid arguments never leave a receipt.
fn validate_targets(names: &[String], agent: Option<&Path>) -> Result<()> {
    if agent.is_some() {
        super::ensure_agent_names_docker_agent(names)?;
    }
    for name in names {
        ensure!(
            agentdocker_core::runtime::spec(name).is_some(),
            "unknown runtime `{name}`"
        );
    }
    Ok(())
}

/// Whether `plan` only touches auxiliary non-tool configuration (`agentfile`,
/// `git` pre-commit hook, or `shell`-only startup block).
fn is_auxiliary(plan: &Plan) -> bool {
    agentdocker_core::setup::is_auxiliary(
        plan.changes
            .iter()
            .map(|c| (c.runtime.as_str(), c.channel.as_str())),
        !plan.delegated.is_empty(),
        plan.notes.iter().map(String::as_str),
    )
}

/// Redact an error for a public receipt summary: keep only the top-level
/// message (never `{error:#}` parser chains or config excerpts), replace bare
/// parser errors with fixed diagnostics, and flatten to one bounded line.
fn sanitize_reason(error: &anyhow::Error) -> String {
    if error.is::<toml::de::Error>() {
        return "configuration is not valid TOML".to_owned();
    }
    if error.is::<serde_json::Error>() {
        return "configuration is not valid JSON".to_owned();
    }
    let single_line = error
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    const MAX_CHARS: usize = 240;
    if single_line.chars().count() <= MAX_CHARS {
        single_line
    } else {
        let mut out: String = single_line.chars().take(MAX_CHARS - 1).collect();
        out.push('…');
        out
    }
}

fn classify_refusal(error: &anyhow::Error, targets: &[String]) -> (RefusalKind, String, String) {
    if let Some(inactive) = error.downcast_ref::<crate::desktop::InactiveExecutable>() {
        let kind = RefusalKind::InactiveExecutable;
        return (kind, inactive.to_string(), kind.next_command(targets));
    }
    if let Some(refusal) = error.downcast_ref::<InstallRefusal>() {
        return (
            refusal.kind,
            refusal.message.to_owned(),
            refusal.kind.next_command(targets),
        );
    }
    let kind = RefusalKind::Other;
    (kind, sanitize_reason(error), kind.next_command(targets))
}

/// Remove a receipt file inside `directory` without following symlinks.
fn unlink_receipt(directory: &Path, id: &str) {
    let Ok(path) = receipt(directory, id) else {
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return;
    };
    if !meta.file_type().is_symlink() && meta.is_file() {
        let _ = std::fs::remove_file(&path);
    }
}

/// Replace any earlier `refused` receipt with the same normalized `targets`,
/// keeping `<home>/setup/` bounded when a failing setup command is retried.
/// Caller must hold `setup.lock`.
fn prune_superseded_refusals(directory: &Path, keep_id: &str, targets: &[String]) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if stem == keep_id {
            continue;
        }
        let Ok(other) = load(directory, stem) else {
            continue;
        };
        if other.phase == Phase::Refused && normalized_targets(&other.targets) == targets {
            unlink_receipt(directory, &other.id);
        }
    }
}

/// Remove earlier `refused` receipts superseded by a non-auxiliary `applied`
/// plan (all `refused` receipts when `plan.targets` is empty, else those whose
/// non-empty `targets` are covered by `plan.targets`). Caller must hold
/// `setup.lock`.
fn prune_refusals_after_apply(directory: &Path, plan: &Plan) {
    if is_auxiliary(plan) || plan.phase != Phase::Applied {
        return;
    }
    let applied_targets = normalized_targets(&plan.targets);
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if stem == plan.id {
            continue;
        }
        let Ok(other) = load(directory, stem) else {
            continue;
        };
        if other.phase != Phase::Refused {
            continue;
        }
        let covered = if applied_targets.is_empty() {
            true
        } else {
            !other.targets.is_empty()
                && other
                    .targets
                    .iter()
                    .all(|target| applied_targets.iter().any(|applied| applied == target))
        };
        if covered {
            unlink_receipt(directory, &other.id);
        }
    }
}

/// Save a `refused` receipt and replace any earlier `refused` receipt with the
/// same normalized targets. Caller must hold `setup.lock`.
fn record_refusal(
    directory: &Path,
    executable: Option<PathBuf>,
    targets: &[String],
    error: &anyhow::Error,
) -> Option<Plan> {
    let (kind, reason, next_command) = classify_refusal(error, targets);
    let plan = Plan {
        format: 2,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Refused,
        executable,
        targets: targets.to_vec(),
        changes: Vec::new(),
        delegated: Vec::new(),
        notes: vec![format!("Next: `{next_command}`")],
        kept: Vec::new(),
        refusal_kind: Some(kind),
        reason: Some(reason),
        next_command: Some(next_command),
    };
    if save(directory, &plan).is_err() {
        return None;
    }
    prune_superseded_refusals(directory, &plan.id, &plan.targets);
    Some(plan)
}

fn refusal_error(error: anyhow::Error, saved: Option<&Plan>) -> anyhow::Error {
    match saved {
        Some(plan) => anyhow::anyhow!(
            "{error:#}; refusal recorded as setup receipt {} (`agentdocker setup --show {}`)",
            plan.id,
            plan.id
        ),
        None => error,
    }
}

/// Prepare an ordinary `agentdocker setup` plan, saving a `refused` receipt
/// whenever resolving the active executable or preparing the plan fails.
/// Caller must validate target names first and hold `setup.lock`.
fn prepare_install_or_refuse(
    directory: &Path,
    roots: &Roots,
    names: &[String],
    agent: Option<&Path>,
    resolve_executable: impl FnOnce() -> Result<PathBuf>,
) -> Result<Plan> {
    let targets = normalized_targets(names);
    let executable = match resolve_executable() {
        Ok(executable) => executable,
        Err(error) => {
            let saved = record_refusal(directory, None, &targets, &error);
            return Err(refusal_error(error, saved.as_ref()));
        }
    };
    match prepare_install_for(roots, names, &executable, agent) {
        Ok(mut plan) => {
            plan.targets = targets;
            Ok(plan)
        }
        Err(error) => {
            let saved = record_refusal(directory, Some(executable), &targets, &error);
            Err(refusal_error(error, saved.as_ref()))
        }
    }
}

/// Record why a `prepared`, `applying`, or `undoing` plan stopped during
/// `apply()` so `setup --list`, `setup --health`, and `runtimes` explain what
/// happened without modifying already-settled (`refused`/`applied`/`undone`)
/// receipts.
fn stamp_apply_failure(directory: &Path, plan: &mut Plan, undo: bool, error: &anyhow::Error) {
    if super::mutation::is_contended(error) {
        return;
    }
    match plan.phase {
        Phase::Applying => {
            plan.reason = Some(sanitize_reason(error));
            plan.next_command = Some(format!("agentdocker setup --apply {}", plan.id));
            let _ = save(directory, plan);
        }
        Phase::Undoing => {
            plan.reason = Some(sanitize_reason(error));
            plan.next_command = Some(format!("agentdocker setup --undo {}", plan.id));
            let _ = save(directory, plan);
        }
        Phase::Prepared => {
            plan.reason = Some(sanitize_reason(error));
            plan.next_command = Some(if undo {
                format!("agentdocker setup --undo {}", plan.id)
            } else {
                RefusalKind::Other.next_command(&plan.targets)
            });
            let _ = save(directory, plan);
        }
        Phase::Applied | Phase::Undone | Phase::Refused => {}
    }
}

/// Read bounded UTF-8 configuration without hanging on a special file.
pub(crate) fn read_config(path: &Path) -> Result<Option<String>> {
    // A configuration file may be a symlink the person keeps (a dotfiles
    // checkout), so the link is followed; what must not happen is a block
    // on a special file, which O_NONBLOCK prevents on Unix and the kind
    // check below refuses everywhere.
    let opened = {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        options.open(path)
    };
    let mut file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a regular configuration file",
        path.display()
    );
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CONFIG_BYTES,
        "configuration exceeds 8 MiB"
    );
    Ok(Some(
        String::from_utf8(bytes).context("configuration is not UTF-8")?,
    ))
}

fn selected_inventory(roots: &Roots, names: &[String]) -> Result<Vec<RuntimeInfo>> {
    if names.is_empty() {
        return Ok(runtimes::inventory(roots, "agentdocker")?);
    }
    names
        .iter()
        .map(|name| {
            let spec = agentdocker_core::runtime::spec(name)
                .with_context(|| format!("unknown runtime `{name}`"))?;
            Ok(runtimes::inspect(spec, roots, "agentdocker")?)
        })
        .collect()
}

/// How long one delegated registration may take.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(30);

/// The MCP registration a runtime has to make for itself, if any.
///
/// Only Claude Code, for the reason [`Delegated`] gives, and only when
/// there is something to do and something to do it with:
///
/// - no `claude` on the machine and there is nobody to delegate to, so
///   the ordinary file edit stands;
/// - already wired and there is nothing to add;
/// - anything other than a plain absence — a registration under our name
///   that runs something else, or a file we could not parse — is for a
///   person to look at, not for `claude mcp add` to walk into.
fn delegated_mcp(
    spec: &RuntimeSpec,
    runtime: &RuntimeInfo,
    roots: &Roots,
    executable: &Path,
) -> Result<Option<Delegated>> {
    if spec.name != "claude-code" || runtime.mcp != Wiring::Missing {
        return Ok(None);
    }
    let Some(cli) = runtime.cli.as_deref() else {
        return Ok(None);
    };
    let config_dir = roots
        .claude_config_dir
        .as_deref()
        .map(project::try_canonical)
        .transpose()?;
    let path = runtimes::mcp_config_path(spec, roots)
        .context("Claude Code has no MCP configuration path")?;
    // Pin the directory, but keep the provider's file name. The provider
    // owns how its configuration file is atomically replaced or symlinked.
    let path = project::try_canonical(
        path.parent()
            .context("provider configuration has no directory")?,
    )?
    .join(
        path.file_name()
            .context("provider configuration has no file name")?,
    );
    ensure!(
        path.is_absolute(),
        "cannot resolve the provider profile location"
    );
    let cli = cli
        .to_str()
        .context("the Claude Code CLI path is not UTF-8")?
        .to_owned();
    let executable = executable
        .to_str()
        .context("the agentdocker path is not UTF-8")?
        .to_owned();
    let ownership = uuid::Uuid::new_v4().to_string();
    let expected = json!({
        "type": "stdio", "command": executable,
        "args": super::mcp_args("claude-code"),
        "env": {"AGENTDOCKER_SETUP_RECEIPT": ownership},
    });
    let mut add: Vec<String> = vec![cli.clone()];
    add.extend(["mcp", "add", "--scope", "user", "agentdocker", "--env"].map(str::to_owned));
    add.push(format!("AGENTDOCKER_SETUP_RECEIPT={ownership}"));
    add.push("--".into());
    add.push(executable);
    add.extend(
        super::mcp_args("claude-code")
            .into_iter()
            .map(str::to_owned),
    );
    let mut remove: Vec<String> = vec![cli];
    remove.extend(["mcp", "remove", "--scope", "user", "agentdocker"].map(str::to_owned));
    Ok(Some(Delegated {
        runtime: runtime.name.clone(),
        channel: "mcp".into(),
        path,
        add,
        remove,
        created: false,
        expected: Some(expected),
        config_dir,
        removal: false,
    }))
}

/// Read only the provider's server entry; unrelated live application state
/// is never snapshotted or rewritten. Invalid JSON/shapes are not absence.
fn present(step: &Delegated) -> Result<Option<Value>> {
    let Some(raw) = read_config(&step.path)? else {
        return Ok(None);
    };
    let config: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid provider JSON in {}", step.path.display()))?;
    let object = config
        .as_object()
        .context("provider configuration must be an object")?;
    let Some(servers) = object.get("mcpServers") else {
        return Ok(None);
    };
    let servers = servers
        .as_object()
        .context("mcpServers must be an object")?;
    Ok(servers.get("agentdocker").cloned())
}

fn registers_us(step: &Delegated) -> Result<bool> {
    Ok(present(step)?.is_some_and(|entry| super::runs_agentdocker(&entry, &step.runtime)))
}

fn require_owned(step: &Delegated, entry: &Value) -> Result<()> {
    ensure!(
        step.expected.as_ref() == Some(entry),
        "the agentdocker entry in {} differs from this plan's exact registration, or its \
         receipt lacks ownership evidence; it is left unchanged",
        step.path.display()
    );
    Ok(())
}

/// Validate delegated state before any file changes and again at the command.
fn check_delegated(step: &Delegated, undo: bool) -> Result<()> {
    // A removal touches only the entry it found: present, it must be that
    // one; gone, there is nothing left to take or it is to be put back.
    if step.removal {
        return match present(step)? {
            Some(entry) => require_owned(step, &entry),
            None => Ok(()),
        };
    }
    match present(step)? {
        Some(entry) if step.created => require_owned(step, &entry),
        Some(entry) if !undo => {
            ensure!(
                super::runs_agentdocker(&entry, &step.runtime),
                "the agentdocker entry in {} belongs to another configuration; left unchanged",
                step.path.display()
            );
            Ok(())
        }
        None if !undo => {
            ensure!(
                step.expected.is_some(),
                "this older setup plan lacks registration ownership evidence; create a fresh preview"
            );
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `argv` as it may be shown: each `--env` value, which may be a secret,
/// masked.
fn shown(argv: &[String]) -> String {
    let mut env = false;
    argv.iter()
        .map(|word| {
            let masked = match word.split_once('=') {
                Some((key, _)) if env => format!("{key}=…"),
                _ => word.clone(),
            };
            env = word == "--env";
            masked
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a provider printed, as it may be shown: without any `--env` value
/// of `argv`, which it may repeat. Every place any value occurs, as given
/// or without the space around it, is found in the output as printed and
/// hidden together, so neither a short value nor trimming can break up a
/// longer one before it is found; the result is trimmed after.
fn masked(output: &str, argv: &[String]) -> String {
    let values: Vec<&str> = argv
        .windows(2)
        .filter(|pair| pair[0] == "--env")
        .filter_map(|pair| pair[1].split_once('=').map(|(_, value)| value))
        .flat_map(|value| [value, value.trim()])
        .filter(|value| !value.is_empty())
        .collect();
    let mut hidden = vec![false; output.len()];
    for (at, _) in output.char_indices() {
        for value in &values {
            if output[at..].starts_with(value) {
                hidden[at..at + value.len()].fill(true);
            }
        }
    }
    let mut shown = String::with_capacity(output.len());
    let mut hiding = false;
    for (at, c) in output.char_indices() {
        if !hidden[at] {
            shown.push(c);
        } else if !hiding {
            shown.push('…');
        }
        hiding = hidden[at];
    }
    shown.trim().to_owned()
}

fn run_step(step: &Delegated, argv: &[String]) -> Result<agentdocker_host::command::Output> {
    agentdocker_host::command::run_with_env(
        &std::env::current_dir()?,
        argv,
        REGISTER_TIMEOUT,
        &[(
            "CLAUDE_CONFIG_DIR",
            step.config_dir.as_deref().map(Path::as_os_str),
        )],
    )
    .with_context(|| format!("cannot run {}", argv.first().map_or("", String::as_str)))
}

/// Make the registration the plan asked for.
///
/// `claude mcp add` can exit non-zero and still have left the
/// configuration the way the plan wanted it, so the file — not the exit
/// status — says whether the step arrived. The complete planned entry,
/// including its nonce, must match; a runtime-name match is insufficient.
fn register(step: &Delegated) -> Result<()> {
    let expected = step
        .expected
        .as_ref()
        .context("setup plan lacks registration ownership evidence")?;
    if let Some(entry) = present(step)? {
        return require_owned(step, &entry);
    }
    let output = run_step(step, &step.add)?;
    ensure!(
        present(step)?.as_ref() == Some(expected),
        "`{}` failed and {} still does not register the AgentDocker MCP server: {}",
        shown(&step.add),
        step.path.display(),
        masked(&output.text, &step.add)
    );
    Ok(())
}

/// Take back a registration this plan made — and only if it is still the
/// one this plan made.
///
/// A person can edit the entry after the apply through their provider's
/// own supported flows, and an undo that removed whatever now stands
/// under our name would be throwing away that edit: exactly what the
/// file steps refuse to do when a file has changed under them. An entry
/// that has already gone is not a failure — the undo wanted it gone —
/// but an entry that is no longer ours is left where it is and said so.
fn deregister(step: &Delegated) -> Result<()> {
    match present(step)? {
        None => return Ok(()),
        Some(entry) => require_owned(step, &entry)?,
    }
    let output = run_step(step, &step.remove)?;
    ensure!(
        present(step)?.is_none(),
        "`{}` failed and {} still has an agentdocker entry: {}",
        shown(&step.remove),
        step.path.display(),
        masked(&output.text, &step.remove)
    );
    Ok(())
}

/// Take out the entry a removal found, and only that one.
fn unregister(step: &Delegated) -> Result<()> {
    match present(step)? {
        None => return Ok(()),
        Some(entry) => require_owned(step, &entry)?,
    }
    let output = run_step(step, &step.add)?;
    ensure!(
        present(step)?.is_none(),
        "`{}` failed and {} still has an agentdocker entry: {}",
        shown(&step.add),
        step.path.display(),
        masked(&output.text, &step.add)
    );
    Ok(())
}

/// Put back the entry a removal took out, exactly as it was.
fn restore(step: &Delegated) -> Result<()> {
    let expected = step
        .expected
        .as_ref()
        .context("this removal lacks the entry it took out")?;
    if let Some(entry) = present(step)? {
        return require_owned(step, &entry);
    }
    let output = run_step(step, &step.remove)?;
    ensure!(
        present(step)?.as_ref() == Some(expected),
        "`{}` failed and {} does not hold the agentdocker entry again: {}",
        shown(&step.remove),
        step.path.display(),
        masked(&output.text, &step.remove)
    );
    Ok(())
}

/// The removal of Claude Code's MCP entry, through its own CLI, when the
/// entry runs us and `claude mcp add` can put it back exactly: it always
/// writes `type: "stdio"`, the command, string arguments and an `env`
/// object of strings (empty when none is given), and nothing else.
fn delegated_mcp_removal(
    spec: &RuntimeSpec,
    runtime: &RuntimeInfo,
    roots: &Roots,
    notes: &mut Vec<String>,
) -> Result<Option<Delegated>> {
    if spec.name != "claude-code" {
        return Ok(None);
    }
    let path = runtimes::mcp_config_path(spec, roots)
        .context("Claude Code has no MCP configuration path")?;
    let config_dir = roots
        .claude_config_dir
        .as_deref()
        .map(project::try_canonical)
        .transpose()?;
    let probe = Delegated {
        runtime: runtime.name.clone(),
        channel: "mcp".into(),
        path,
        add: Vec::new(),
        remove: Vec::new(),
        created: false,
        expected: None,
        config_dir,
        removal: true,
    };
    let Some(entry) = present(&probe)? else {
        return Ok(None);
    };
    if !super::runs_agentdocker(&entry, "claude-code") {
        notes.push(format!(
            "claude-code: the agentdocker entry in {} does not run AgentDocker; left unchanged",
            probe.path.display()
        ));
        return Ok(None);
    }
    let Some(cli) = runtime.cli.as_deref().and_then(Path::to_str) else {
        notes.push("claude-code: remove its MCP entry with `claude mcp remove --scope user agentdocker`; the Claude Code CLI was not found".into());
        return Ok(None);
    };
    let object = entry
        .as_object()
        .context("the agentdocker entry is not an object")?;
    let strings = |values: &Vec<Value>| -> Option<Vec<String>> {
        values
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect()
    };
    let env = object
        .get("env")
        .and_then(Value::as_object)
        .and_then(|env| {
            env.iter()
                .map(|(key, value)| value.as_str().map(|value| format!("{key}={value}")))
                .collect::<Option<Vec<String>>>()
        });
    let (4, Some("stdio"), Some(command), Some(args), Some(env)) = (
        object.len(),
        object.get("type").and_then(Value::as_str),
        object.get("command").and_then(Value::as_str),
        object
            .get("args")
            .and_then(Value::as_array)
            .and_then(strings),
        env,
    ) else {
        notes.push("claude-code: its agentdocker MCP entry is not one `claude mcp add` can put back as it is; remove it with `claude mcp remove --scope user agentdocker`".into());
        return Ok(None);
    };
    let mut remove: Vec<String> = vec![cli.to_owned()];
    remove.extend(["mcp", "add", "--scope", "user", "agentdocker"].map(str::to_owned));
    for pair in env {
        remove.extend(["--env".to_owned(), pair]);
    }
    remove.push("--".into());
    remove.push(command.to_owned());
    remove.extend(args);
    let mut add: Vec<String> = vec![cli.to_owned()];
    add.extend(["mcp", "remove", "--scope", "user", "agentdocker"].map(str::to_owned));
    Ok(Some(Delegated {
        add,
        remove,
        expected: Some(entry),
        ..probe
    }))
}

/// A change that takes our entries out of `path`'s JSON, when there are
/// any. `container` names the object our entry sat in, where it has one
/// of its own (`mcpServers`): emptied by the removal, it goes too when a
/// receipt shows the file did not have it before AgentDocker.
fn json_removal(
    plan: &mut Plan,
    history: &History,
    runtime: &str,
    channel: &str,
    path: PathBuf,
    container: Option<&str>,
    take: impl Fn(&mut Value) -> Result<bool>,
) -> Result<()> {
    let Some(before) = read_config(&path)? else {
        return Ok(());
    };
    // A file with nothing in it has nothing of ours in it.
    if before.trim().is_empty() {
        return Ok(());
    }
    let mut value: Value = serde_json::from_str(&before).with_context(|| {
        format!(
            "{} is not plain JSON; remove the agentdocker entries by hand",
            path.display()
        )
    })?;
    if !take(&mut value)? {
        return Ok(());
    }
    let target = project::try_canonical(&path)?;
    // The file without the container the removal emptied.
    let mut bare = value.clone();
    if let Some(key) = container
        && bare
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
        && let Some(root) = bare.as_object_mut()
    {
        root.remove(key);
    }
    let lacked = |recorded: &Option<String>| match (recorded, container) {
        (_, None) => false,
        (None, _) => true,
        (Some(text), Some(key)) => {
            text.trim().is_empty()
                || serde_json::from_str::<Value>(text).is_ok_and(|was| was.get(key).is_none())
        }
    };
    if history
        .of(&target)
        .any(|change| !change.removal && lacked(&change.before))
    {
        value = bare.clone();
    }
    let mut change = Change {
        runtime: runtime.into(),
        channel: channel.into(),
        target,
        path,
        // Our entries are cut out of the file's own text, which keeps its
        // key order and its formatting; text that cannot be cut (it is
        // not plain JSON to the letter) is written out as the value.
        after: Some(match super::json_text::reduced(&before, &value) {
            Some(cut) => cut,
            None => format!("{}\n", serde_json::to_string_pretty(&value)?),
        }),
        before: Some(before),
        removal: true,
        executable: false,
        mode: None,
        made: Vec::new(),
        restored_mode: None,
    };
    // Nothing is left when the file holds no key at all, or holds only
    // what setup itself put in a file it made (a schema line beside our
    // entry): the file a receipt wrote where there was none, less ours.
    let made_by_setup = |change: &Change| {
        let blank = change
            .before
            .as_deref()
            .is_none_or(|text| text.trim().is_empty());
        let wrote = change
            .after
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        match (blank && !change.removal, wrote) {
            (true, Some(mut wrote)) => {
                take(&mut wrote).is_ok() && {
                    // Less the container the removal empties, as `bare` is.
                    if let Some(key) = container
                        && wrote
                            .get(key)
                            .and_then(Value::as_object)
                            .is_some_and(serde_json::Map::is_empty)
                        && let Some(root) = wrote.as_object_mut()
                    {
                        root.remove(key);
                    }
                    wrote == bare
                }
            }
            _ => false,
        }
    };
    let nothing = bare.as_object().is_some_and(serde_json::Map::is_empty)
        || history.of(&change.target).any(made_by_setup);
    settle(
        &mut change,
        history,
        |text| serde_json::from_str::<Value>(text).is_ok_and(|was| was == value || was == bare),
        nothing,
    );
    plan.changes.push(change);
    Ok(())
}

/// A change that deletes a file AgentDocker installed, when it is still
/// exactly as installed (its stamp verifies); one the person edited stays.
fn file_removal(
    plan: &mut Plan,
    history: &History,
    runtime: &str,
    channel: &str,
    path: PathBuf,
    unmodified: impl FnOnce(&str) -> bool,
) -> Result<()> {
    let Some(before) = read_config(&path)? else {
        return Ok(());
    };
    if !unmodified(&before) {
        plan.kept.push(format!(
            "{runtime}: {} was edited after AgentDocker installed it; left in place",
            path.display()
        ));
        return Ok(());
    }
    let target = project::try_canonical(&path)?;
    plan.changes.push(Change {
        runtime: runtime.into(),
        channel: channel.into(),
        made: history.made(&target),
        restored_mode: None,
        target,
        path,
        before: Some(before),
        after: None,
        removal: true,
        executable: false,
        mode: None,
    });
    Ok(())
}

/// A change that takes `[mcp_servers.agentdocker]` out of a TOML file.
fn toml_removal(plan: &mut Plan, history: &History, runtime: &str, path: PathBuf) -> Result<()> {
    let Some(before) = read_config(&path)? else {
        return Ok(());
    };
    match super::remove::without_toml_server(&before, runtime) {
        Ok(Some(after)) => {
            let mut change = Change {
                runtime: runtime.into(),
                channel: "mcp".into(),
                target: project::try_canonical(&path)?,
                path,
                before: Some(before),
                after: Some(after),
                removal: true,
                executable: false,
                mode: None,
                made: Vec::new(),
                restored_mode: None,
            };
            settle_text(&mut change, history);
            plan.changes.push(change);
        }
        Ok(None) => {}
        Err(error) => plan.kept.push(format!("{runtime}: {error:#}")),
    }
    Ok(())
}

/// A change that takes the marked block out of a shell startup file.
fn shell_removal(plan: &mut Plan, history: &History, rc: PathBuf) -> Result<()> {
    if let Some(before) = read_config(&rc)?
        && let Some(after) = runtimes::shell::without_block(&before)
    {
        let mut change = Change {
            runtime: "claude-code".into(),
            channel: "shell".into(),
            target: project::try_canonical(&rc)?,
            path: rc,
            before: Some(before),
            after: Some(after),
            removal: true,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        };
        settle_text(&mut change, history);
        plan.changes.push(change);
    }
    Ok(())
}

/// A change that takes the marked block out of a `pre-commit` hook, or
/// deletes a hook that held nothing else. `asked` is a removal that named
/// this repository, which is told when its hook carries no block.
fn git_hook_removal(plan: &mut Plan, history: &History, path: PathBuf, asked: bool) -> Result<()> {
    let Some(before) = read_config(&path)? else {
        return Ok(());
    };
    if !crate::git_hook::has_block(&before) {
        if asked {
            plan.notes.push(format!(
                "git hook: {} carries no agentdocker block; left unchanged",
                path.display()
            ));
        }
        return Ok(());
    }
    let mut after = crate::git_hook::without(&before).flatten();
    let target = project::try_canonical(&path)?;
    // The hook as the person had it, when a receipt recorded it and its
    // own lines are still those: its bytes, a one-line hook of theirs
    // that would otherwise read as ours included, and the mode it had.
    let rest = crate::git_hook::rest(&before);
    let mut restored_mode = None;
    if let Some(found) = history
        .of(&target)
        .find(|change| !change.removal && change.before.is_some() && change.before == rest)
    {
        after = found.before.clone();
        restored_mode = found.mode;
    }
    // What undo puts back runs as it ran: the mode goes in the
    // receipt with the bytes.
    let mode = file_mode(&target)?;
    plan.changes.push(Change {
        runtime: "git".into(),
        channel: "pre-commit hook".into(),
        made: if after.is_none() {
            history.made(&target)
        } else {
            Vec::new()
        },
        restored_mode,
        target,
        path,
        before: Some(before),
        after,
        removal: true,
        executable: true,
        mode,
    });
    Ok(())
}

/// The removals of the backups an earlier AgentDocker left beside `path`.
/// The receipt keeps each one's bytes, as it keeps every file's, so undo
/// puts them back; one that cannot be read is said and stays.
fn backup_removals(plan: &mut Plan, runtime: &str, path: &Path) -> Result<()> {
    for backup in backups_of(path) {
        let target = project::try_canonical(&backup)?;
        if plan.changes.iter().any(|change| change.target == target) {
            continue;
        }
        match read_config(&backup) {
            Ok(Some(before)) => plan.changes.push(Change {
                runtime: runtime.into(),
                channel: "backup".into(),
                target,
                path: backup,
                before: Some(before),
                after: None,
                removal: true,
                executable: false,
                mode: None,
                made: Vec::new(),
                restored_mode: None,
            }),
            Ok(None) => {}
            Err(error) => plan.kept.push(format!(
                "{runtime}: the backup {} was not read ({error:#}); remove it by hand",
                backup.display()
            )),
        }
    }
    Ok(())
}

/// The removal of AgentDocker's part of one file, by the runtime and the
/// channel it was wired for: how a removal reaches a file a receipt names
/// and no inventory looks at, with the same care as one it does look at.
fn removal_at(
    plan: &mut Plan,
    history: &History,
    runtime: &str,
    channel: &str,
    path: PathBuf,
) -> Result<()> {
    match (runtime, channel) {
        ("git", _) => git_hook_removal(plan, history, path, false),
        (_, "shell") => shell_removal(plan, history, path),
        (_, "plugin") => file_removal(
            plan,
            history,
            runtime,
            "plugin",
            path,
            crate::opencode_plugin::unmodified_install,
        ),
        (_, "coordination skill" | "skill") => file_removal(
            plan,
            history,
            runtime,
            "skill",
            path,
            crate::skill::unmodified_install,
        ),
        ("antigravity", "hooks") => {
            json_removal(plan, history, runtime, "hooks", path, None, |value| {
                Ok(crate::hooks::without_antigravity_hook(value))
            })
        }
        ("claude-code" | "codex", "hooks" | "activity hooks") => {
            json_removal(plan, history, runtime, "hooks", path, None, |value| {
                Ok(super::remove::without_hooks(value, runtime)? > 0)
            })
        }
        // Claude Code's own file, which only its own tool writes.
        ("claude-code", "mcp") => Ok(()),
        (_, "mcp") => match agentdocker_core::runtime::spec(runtime) {
            Some(spec) => match spec.mcp {
                McpWiring::AgentConfig => agent_file_removal(plan, history, &path, false),
                McpWiring::TomlServers { .. } => toml_removal(plan, history, runtime, path),
                McpWiring::OpencodeJson { .. } => json_removal(
                    plan,
                    history,
                    runtime,
                    "mcp",
                    path,
                    Some("mcp"),
                    super::remove::without_opencode_server,
                ),
                McpWiring::JsonServers { .. } => {
                    let key = runtimes::servers_key(spec);
                    json_removal(plan, history, runtime, "mcp", path, Some(key), |value| {
                        super::remove::without_json_server(value, key, runtime)
                    })
                }
                McpWiring::None => Ok(()),
            },
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Plan taking AgentDocker's wiring out of the selected tools (every one
/// it knows when none is named): MCP entries, hooks, skills, the OpenCode
/// plugin and the shell block — only entries that run AgentDocker, and
/// only installed files still as installed. Previewed, applied and undone
/// like any setup plan, without needing the receipt that wired them.
#[cfg(test)]
fn prepare_remove(roots: &Roots, names: &[String]) -> Result<Plan> {
    prepare_remove_for(roots, names, None, None, &History::default())
}

/// `prepare_remove`, with the Docker Agent YAML file `--agent` named (the
/// one place its toolset can be taken out of), the checkout whose
/// `pre-commit` hook `--remove --git-hook` names, and what the receipts
/// say: with them a file comes back in the bytes it had, a file setup
/// made goes with the folders made for it, and a file wired where no
/// inventory looks (a project's hooks file, another repository's hook, an
/// agent file) is taken out with the rest. Old backups beside any of
/// these files go too.
fn prepare_remove_for(
    roots: &Roots,
    names: &[String],
    agent: Option<&Path>,
    git_hook: Option<&Path>,
    history: &History,
) -> Result<Plan> {
    if agent.is_some() {
        super::ensure_agent_names_docker_agent(names)?;
    }
    let mut plan = Plan {
        format: 2,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Prepared,
        executable: Some(std::env::current_exe()?),
        targets: if git_hook.is_some() {
            Vec::new()
        } else {
            normalized_targets(names)
        },
        changes: Vec::new(),
        delegated: Vec::new(),
        notes: Vec::new(),
        kept: Vec::new(),
        refusal_kind: None,
        reason: None,
        next_command: None,
    };
    let inventory = selected_inventory(roots, names)?;
    for name in names {
        ensure!(
            inventory.iter().any(|runtime| runtime.name == *name),
            "unknown runtime `{name}`"
        );
    }
    // `--remove --git-hook` is about one repository's hook, not the tools.
    let tools: Vec<&RuntimeInfo> = if git_hook.is_some() {
        Vec::new()
    } else {
        inventory
            .iter()
            .filter(|runtime| names.is_empty() || names.contains(&runtime.name))
            .collect()
    };
    // Every file looked at, for the backups beside it.
    let mut looked: Vec<(String, PathBuf)> = Vec::new();
    for runtime in tools {
        let Some(spec) = RUNTIMES.iter().find(|spec| spec.name == runtime.name) else {
            continue;
        };
        let name = runtime.name.as_str();
        if let Some(step) = delegated_mcp_removal(spec, runtime, roots, &mut plan.kept)? {
            plan.delegated.push(step);
        }
        if matches!(name, "claude-code" | "codex" | "antigravity") {
            let path = runtimes::hook_config_path(spec, roots);
            looked.push((name.to_owned(), path.clone()));
            removal_at(&mut plan, history, name, "hooks", path)?;
        }
        match name {
            "claude-code" => {}
            _ if spec.mcp == McpWiring::AgentConfig => match agent {
                Some(path) => {
                    looked.push((name.to_owned(), agent_file(path)?));
                    agent_file_removal(&mut plan, history, path, true)?;
                }
                None => plan.notes.push(format!(
                    "{}: its MCP toolset lives in each agent's YAML file; `agentdocker setup --remove {name} --agent <file>` takes it out of one, and a removal of everything takes it out of each file a setup receipt names",
                    runtime.label
                )),
            },
            _ => {
                if let Some(path) = runtimes::mcp_config_path(spec, roots) {
                    looked.push((name.to_owned(), path.clone()));
                    removal_at(&mut plan, history, name, "mcp", path)?;
                }
            }
        }
        if name == "opencode" {
            let path = crate::opencode_plugin::path(roots);
            looked.push((name.to_owned(), path.clone()));
            removal_at(&mut plan, history, name, "plugin", path)?;
        }
        if let Some(path) = crate::skill::path(name, roots) {
            looked.push((name.to_owned(), path.clone()));
            removal_at(&mut plan, history, name, "skill", path)?;
        }
    }
    if git_hook.is_none()
        && (names.is_empty() || names.iter().any(|name| name == "claude-code"))
        && let Some(shell) = runtimes::shell::shell(roots)
    {
        looked.push(("claude-code".to_owned(), shell.rc.clone()));
        shell_removal(&mut plan, history, shell.rc)?;
    }
    if let Some(repo) = git_hook
        && let Some(path) = crate::git_hook::hook_path(repo)
    {
        looked.push(("git".to_owned(), path.clone()));
        git_hook_removal(&mut plan, history, path, true)?;
    }
    // What the receipts name and no inventory looks at. A removal that
    // names one repository's hook or one agent file is about that alone.
    if git_hook.is_none() && agent.is_none() {
        for (runtime, channel, path) in history.wired() {
            if !(names.is_empty() || names.iter().any(|name| name == runtime)) {
                continue;
            }
            let Ok(target) = project::try_canonical(path) else {
                continue;
            };
            looked.push((runtime.to_owned(), path.to_owned()));
            if plan.changes.iter().any(|change| change.target == target) {
                continue;
            }
            if let Err(error) = removal_at(&mut plan, history, runtime, channel, path.to_owned()) {
                plan.kept.push(format!(
                    "{runtime}: {} was not read ({error:#}); take AgentDocker's entries out of it by hand",
                    path.display()
                ));
            }
        }
    }
    for (runtime, path) in &looked {
        backup_removals(&mut plan, runtime, path)?;
    }
    plan.notes.push("Removal takes out only entries that run AgentDocker and files still as it installed them; everything else in those files stays. A file comes back in the bytes a setup receipt recorded for it when it says what it said then, and a file setup made goes, with the folders made for it while they are empty. `agentdocker setup --undo <id>` puts back what this removed, while the files are unchanged since.".into());
    Ok(plan)
}

/// The daemon's `[usage]` section as it stands, for the telemetry note;
/// none when there is no file or it does not read.
fn daemon_usage_config() -> Option<agentdocker_core::config::UsageConfig> {
    let path = dirs::home().join(agentdocker_core::config::FILE_NAME);
    // The same bounded read as every other configuration file here: a
    // special file in its place does not hold the preview.
    let text = read_config(&path).ok().flatten()?;
    toml::from_str::<agentdocker_core::config::DaemonConfig>(&text)
        .ok()
        .map(|config| config.usage)
}

/// The environment Claude Code needs to send its cost and token events
/// to the daemon, shown for the person to add themselves: setup writes
/// neither their shell nor their Claude settings for it. When the daemon
/// has no receiver configured, the note says what to set first.
fn telemetry_note(usage: Option<&agentdocker_core::config::UsageConfig>) -> String {
    match usage.and_then(|usage| usage.otlp_listen().ok().flatten()) {
        Some(address) => format!(
            "claude-code: to count each response's provider-reported estimated cost and its tokens \
             per card, lease and role, turn Claude Code's telemetry towards the daemon's receiver \
             at {address}. Add to the \
             `env` object of ~/.claude/settings.json, or export in your shell: \
             CLAUDE_CODE_ENABLE_TELEMETRY=1 OTEL_LOGS_EXPORTER=otlp \
             OTEL_EXPORTER_OTLP_PROTOCOL=http/json OTEL_EXPORTER_OTLP_ENDPOINT=http://{address}. \
             Setup does not write these for you; new sessions pick them up."
        ),
        None => "claude-code: the daemon takes Claude Code's telemetry (each response's \
                 provider-reported estimated cost and its tokens) once agentd.toml sets `[usage] otlp_listen = \"127.0.0.1:4318\"`; run \
                 `agentdocker setup claude-code --preview` again afterwards for the environment \
                 lines to add."
            .to_owned(),
    }
}

/// Plan guided start for all three terminal tools. Only applying the plan writes the file.
fn prepare_shell(plan: &mut Plan, roots: &Roots) -> Result<()> {
    let Some(shell) = runtimes::shell::shell(roots) else {
        plan.notes.push(format!(
            "shell: {} is not a shell setup knows (zsh, bash, fish); to wake terminal sessions, make `claude` run `claude {}` yourself",
            roots.shell.as_deref().unwrap_or("$SHELL is unset"),
            runtimes::shell::CLAUDE_CHANNEL_FLAG
        ));
        return Ok(());
    };
    match runtimes::shell::state(roots) {
        runtimes::shell::ShellState::Current => {
            plan.notes.push(format!(
                "shell: {} already wires `claude`, `codex`, and `agy` for guided terminal start",
                shell.rc.display()
            ));
            return Ok(());
        }
        runtimes::shell::ShellState::Legacy | runtimes::shell::ShellState::BeforeMarker => plan.notes.push(format!(
            "shell: {} holds an earlier agentdocker shell block. This plan upgrades it in place for `claude`, `codex`, and `agy`",
            shell.rc.display()
        )),
        runtimes::shell::ShellState::Unverified => plan.notes.push(format!(
            "shell: {} holds an older or modified agentdocker block; this plan replaces it",
            shell.rc.display()
        )),
        runtimes::shell::ShellState::Missing | runtimes::shell::ShellState::Unsupported => {}
    }
    let before = read_config(&shell.rc)?;
    let after = runtimes::shell::with_block(before.as_deref(), shell.name);
    let target = project::try_canonical(&shell.rc)?;
    plan.changes.push(Change {
        runtime: "claude-code".into(),
        channel: "shell".into(),
        path: shell.rc,
        target,
        before,
        after: Some(after),
        removal: false,
        executable: false,
        mode: None,
        made: Vec::new(),
        restored_mode: None,
    });
    plan.notes.push(
        "shell: functions for `claude`, `codex`, and `agy` that open guided start when `agentdocker` is on PATH and fall straight back to `command <tool>` otherwise; takes effect in new terminals, and `agentdocker setup --undo` takes it back"
            .into(),
    );
    Ok(())
}

/// What `--git-hook` asks for: the repository's `pre-commit` hook refusing
/// a commit over paths other agents hold, through a marked block that
/// pipes the staged paths to `agentdocker hook pre-commit`. A hook the
/// person already has keeps its lines and gains the block; a block an
/// earlier executable planned is replaced in place.
fn prepare_git_hook(plan: &mut Plan, repo: &Path, executable: &Path) -> Result<()> {
    let Some(path) = crate::git_hook::hook_path(repo) else {
        plan.notes.push(format!(
            "git hook: {} is not inside a git repository; run `agentdocker setup --git-hook` from the checkout to protect",
            repo.display()
        ));
        return Ok(());
    };
    let wiring = crate::git_hook::wiring(&path, executable);
    if wiring == Wiring::Wired {
        plan.notes.push(format!(
            "git hook: {} already refuses commits over held paths",
            path.display()
        ));
        return Ok(());
    }
    let before = read_config(&path)?;
    let after = match crate::git_hook::with_block(before.as_deref(), executable) {
        Ok(after) => after,
        Err(interpreter) => {
            plan.notes.push(format!(
                "git hook: {} is not a shell script (`{interpreter}`), so the block cannot go into it; have it run `git diff --cached --name-only -z --no-renames | agentdocker hook pre-commit` and fail when that does",
                path.display()
            ));
            return Ok(());
        }
    };
    // Our block, but not this one: an earlier executable's. The same bytes
    // in a hook git cannot run need only the execute bit, said below.
    if wiring == Wiring::Unverified && before.as_deref() != Some(after.as_str()) {
        plan.notes.push(format!(
            "git hook: {} holds an older agentdocker block; this plan replaces it",
            path.display()
        ));
    }
    let target = project::try_canonical(&path)?;
    let mode = file_mode(&target)?;
    if mode.is_some_and(|mode| mode & 0o111 == 0) {
        plan.notes.push(format!(
            "git hook: {} is not executable, so git has been skipping it; applying makes it executable, and the lines already in it will run with every commit too",
            path.display()
        ));
    }
    // `core.hooksPath` can send a repository's hooks anywhere: a shared
    // directory every repository uses, or one in the working tree that is
    // committed with it.
    if let Some((_, common)) = agentdocker_host::vcs::git_dirs(repo)
        && let Some(dir) = target.parent()
        && !dir.starts_with(project::canonical(&common))
    {
        plan.notes.push(format!(
            "git hook: core.hooksPath puts this repository's hooks in {}, outside its git directory: the block applies wherever that directory is used, and a hooks directory inside the working tree is a file you may commit",
            dir.display()
        ));
    }
    plan.changes.push(Change {
        runtime: "git".into(),
        channel: "pre-commit hook".into(),
        path,
        target,
        before,
        after: Some(after),
        removal: false,
        executable: true,
        mode,
        made: Vec::new(),
        restored_mode: None,
    });
    plan.notes.push(
        "git hook: a commit touching a path another live agent holds exclusively is refused with the holder's name and note; your own leases pass. A daemon that cannot be reached lets the commit through and says so: the backstop never blocks you when the daemon is down. `git commit --no-verify` skips it; `agentdocker setup --undo` takes it back."
            .into(),
    );
    Ok(())
}

/// A note, when the repository at `repo` has a `pre-commit` hook without
/// the backstop (or none), that `--git-hook` offers it.
fn offer_git_hook(plan: &mut Plan, repo: &Path) {
    let Some(path) = crate::git_hook::hook_path(repo) else {
        return;
    };
    if read_config(&path)
        .ok()
        .flatten()
        .is_some_and(|text| crate::git_hook::has_block(&text))
    {
        return;
    }
    plan.notes.push("git hook: commits in this repository are not checked against leases; `agentdocker setup --git-hook` here plans a pre-commit hook that refuses a commit over a path another agent holds, for agents and people with no hooks adapter".into());
}

/// Plan edits from injectable provider roots, without changing their files.
#[cfg(test)]
fn prepare(roots: &Roots, names: &[String], executable: &Path, shell: bool) -> Result<Plan> {
    prepare_for(roots, names, executable, shell, None, None)
}

/// `prepare`, with the Docker Agent YAML file `--agent` named, when it
/// did, and `git_hook` naming the checkout whose `pre-commit` hook
/// `--git-hook` plans, instead of any tool's wiring.
fn prepare_for(
    roots: &Roots,
    names: &[String],
    executable: &Path,
    shell: bool,
    agent: Option<&Path>,
    git_hook: Option<&Path>,
) -> Result<Plan> {
    if agent.is_some() {
        super::ensure_agent_names_docker_agent(names)?;
    }
    if shell || git_hook.is_some() {
        let mut plan = Plan {
            format: 1,
            id: uuid::Uuid::new_v4().to_string(),
            phase: Phase::Prepared,
            executable: Some(executable.to_owned()),
            targets: Vec::new(),
            changes: Vec::new(),
            delegated: Vec::new(),
            notes: Vec::new(),
            kept: Vec::new(),
            refusal_kind: None,
            reason: None,
            next_command: None,
        };
        if shell {
            prepare_shell(&mut plan, roots)?;
        }
        if let Some(repo) = git_hook {
            prepare_git_hook(&mut plan, repo, executable)?;
        }
        return Ok(plan);
    }
    let inventory = selected_inventory(roots, names)?;
    let targets: Vec<&RuntimeInfo> = if names.is_empty() {
        inventory
            .iter()
            .filter(|runtime| runtime.installed())
            .collect()
    } else {
        names
            .iter()
            .map(|name| {
                inventory
                    .iter()
                    .find(|runtime| runtime.name == *name)
                    .with_context(|| format!("unknown runtime `{name}`"))
            })
            .collect::<Result<_>>()?
    };
    let mut plan = Plan {
        format: 1,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Prepared,
        executable: Some(executable.to_owned()),
        targets: normalized_targets(names),
        changes: Vec::new(),
        delegated: Vec::new(),
        notes: Vec::new(),
        kept: Vec::new(),
        refusal_kind: None,
        reason: None,
        next_command: None,
    };
    let mut skip_opencode = false;
    for runtime in targets {
        if runtime.name == "opencode" {
            // Setup normally omits version probes. Probe only the selected
            // tool here, before queuing any change to its plug-in.
            use agentdocker_core::runtime::opencode;
            let version = runtime.version.clone().or_else(|| {
                runtime
                    .cli
                    .as_deref()
                    .and_then(|cli| runtimes::version_of(cli, &roots.home))
            });
            plan.notes
                .extend(opencode::version_note(version.as_deref()));
            skip_opencode = opencode::other_major(version.as_deref());
        }
        let spec = RUNTIMES
            .iter()
            .find(|spec| spec.name == runtime.name)
            .context("missing runtime specification")?;
        // An earlier version's hooks are said to be outdated, with what
        // this plan adds to them, rather than as hooks never set up.
        if runtime.hooks_outdated() {
            plan.notes.push(format!(
                "{}: hooks outdated, installed by an earlier version without {}; this plan adds them",
                runtime.label,
                runtime.hooks_missing.join(", ")
            ));
        }
        if let Some(step) = delegated_mcp(spec, runtime, roots, executable)? {
            plan.delegated.push(step);
        }
        // Hooks cover the Claude Code lifecycle without rewriting its mutable
        // .claude.json application state; delegated_mcp registers that server.
        let (path, channel) = if spec.name == "claude-code" {
            (runtimes::hook_config_path(spec, roots), "hooks")
        } else if let Some(path) = runtimes::mcp_config_path(spec, roots) {
            (path, "mcp")
        } else if spec.mcp == McpWiring::AgentConfig {
            docker_agent_change(&mut plan, runtime, executable, agent)?;
            continue;
        } else {
            plan.notes.push(format!(
                "{}: no supported setup adapter; discovery alone does not enable coordination",
                runtime.label
            ));
            continue;
        };
        if plan.changes.iter().any(|change| change.path == path) {
            continue;
        }
        let before = read_config(&path)?;
        let after = if spec.name == "claude-code" {
            let mut settings: Value = match before.as_deref() {
                Some(raw) => {
                    serde_json::from_str(raw).context("invalid Claude Code settings JSON")?
                }
                None => json!({}),
            };
            let command = runtimes::claude_hook_command(executable)?;
            if crate::hooks::merge_claude_code_hooks(&mut settings, &command)? == 0 {
                None
            } else {
                Some(format!("{}\n", serde_json::to_string_pretty(&settings)?))
            }
        } else {
            match spec.mcp {
                McpWiring::JsonServers { .. } => {
                    super::json_edit(&path, before.as_deref(), executable, spec.name)?
                }
                McpWiring::TomlServers { .. } => {
                    super::toml_edit(&path, before.as_deref(), executable, spec.name)?
                }
                McpWiring::OpencodeJson { .. } => {
                    super::opencode_edit(&path, before.as_deref(), executable)?
                }
                McpWiring::AgentConfig | McpWiring::None => unreachable!(),
            }
        };
        if let Some(after) = after {
            let target = project::try_canonical(&path)?;
            plan.changes.push(Change {
                runtime: runtime.name.clone(),
                channel: channel.into(),
                path,
                target,
                before,
                after: Some(after),
                removal: false,
                executable: false,
                mode: None,
                made: Vec::new(),
                restored_mode: None,
            });
        } else {
            plan.notes.push(format!(
                "{}: {channel} already configured; connection is not yet verified",
                runtime.label
            ));
        }
        if spec.name == "codex" {
            prepare_codex_activity(&mut plan, roots, executable)?;
        }
        if spec.name == "antigravity" {
            if runtimes::hooks_supported(spec) {
                prepare_antigravity_hooks(&mut plan, roots, executable)?;
            } else {
                plan.notes.push("Antigravity CLI: its hooks are not installed on Windows, where that CLI runs a hook through cmd and blocks a tool whose hook fails; a session here joins through its MCP server, and reads its queue with the tools that gives it.".into());
            }
        }
        if spec.name == "claude-code" {
            plan.notes
                .push(telemetry_note(daemon_usage_config().as_ref()));
        }
    }
    // Skills use the same private preview, mutation locks and undo snapshots
    // as MCP/hooks. Append after those steps to preserve old receipt ordering.
    for runtime in &inventory {
        if (names.is_empty() && !runtime.installed())
            || (!names.is_empty() && !names.contains(&runtime.name))
        {
            continue;
        }
        let Some(path) = crate::skill::path(&runtime.name, roots) else {
            continue;
        };
        let before = read_config(&path)?;
        let after = crate::skill::installed_document();
        if before.as_deref() == Some(after.as_str()) {
            continue;
        }
        // An identically named user-authored skill is not our configuration.
        // Never replace it silently or make it ours merely because of its name.
        if before
            .as_deref()
            .is_some_and(|text| !crate::skill::unmodified_install(text))
        {
            plan.notes.push(format!(
                "{}: existing coordination skill preserved at {}; use `agentdocker skill` to compare",
                runtime.label, path.display()
            ));
            continue;
        }
        plan.changes.push(Change {
            runtime: runtime.name.clone(),
            channel: "coordination skill".into(),
            target: project::try_canonical(&path)?,
            path,
            before,
            after: Some(after),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        });
    }
    // OpenCode's hooks are a plugin module in its global plugin directory,
    // written and undone like a skill: never over a copy someone edited.
    for runtime in &inventory {
        if runtime.name != "opencode"
            || skip_opencode
            || (names.is_empty() && !runtime.installed())
            || (!names.is_empty() && !names.contains(&runtime.name))
        {
            continue;
        }
        let path = crate::opencode_plugin::path(roots);
        let before = read_config(&path)?;
        let after = crate::opencode_plugin::document(executable);
        if before.as_deref() == Some(after.as_str()) {
            continue;
        }
        if before
            .as_deref()
            .is_some_and(|text| !crate::opencode_plugin::unmodified_install(text))
        {
            plan.notes.push(format!(
                "{}: an edited AgentDocker plugin is preserved at {}",
                runtime.label,
                path.display()
            ));
            continue;
        }
        plan.changes.push(Change {
            runtime: runtime.name.clone(),
            channel: "plugin".into(),
            target: project::try_canonical(&path)?,
            path,
            before,
            after: Some(after),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        });
    }
    for step in &plan.delegated {
        plan.notes.push(format!(
            "{}: the {} registration is made by the provider's own tool, because {} is its live \
             application state and only it should write there. That step runs after the file \
             changes and is undone by the matching remove, not by restoring bytes.",
            step.runtime,
            step.channel,
            step.path.display()
        ));
    }
    plan.notes.push("Restart the selected provider session after applying. Existing sessions are not reconfigured.".into());
    plan.notes.push("Your provider may ask you to approve MCP tools. Setup preserves provider approval settings.".into());
    Ok(plan)
}

/// Ordinary setup must not report success after silently omitting Claude MCP.
/// An explicit preview can still offer hooks for a partially configured tool.
/// The agent file `--agent` names, made absolute as the plan saves it, so
/// that `--apply` and `--undo` find it from any directory.
fn agent_file(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .with_context(|| format!("cannot resolve the agent file {}", path.display()))
}

/// The one change Docker Agent takes: our MCP toolset in the default
/// agent (`root`, else the first) of the YAML file named with `--agent`,
/// read and rewritten like any other configuration file. Without a file
/// there is nothing to plan, and the note says what to pass.
fn docker_agent_change(
    plan: &mut Plan,
    runtime: &RuntimeInfo,
    executable: &Path,
    agent: Option<&Path>,
) -> Result<()> {
    let Some(path) = agent else {
        plan.notes.push(format!(
            "{}: MCP servers are declared in each agent's YAML file, not in a file of its own; `agentdocker setup {} --agent <file>` adds the toolset to that file's default agent (`root`, else the first), and `agentdocker setup {} --dry-run` prints the entry to add by hand",
            runtime.label, runtime.name, runtime.name
        ));
        return Ok(());
    };
    let path = &agent_file(path)?;
    let before =
        read_config(path)?.with_context(|| format!("no agent file at {}", path.display()))?;
    let (after, target) = super::docker_agent_edit(path, &before, executable)?;
    if target.harness {
        plan.notes.push(format!(
            "{}: agent `{}` runs a harness (an external coding CLI), and {} ignores the toolsets of such an agent; the harness's own session joins through that tool's adapter",
            runtime.label, target.agent, runtime.label
        ));
    }
    match after {
        Some(after) => plan.changes.push(Change {
            runtime: runtime.name.clone(),
            channel: "mcp".into(),
            target: project::try_canonical(path)?,
            path: path.to_owned(),
            before: Some(before),
            after: Some(after),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        }),
        None => plan.notes.push(format!(
            "{}: agent `{}` in {} already lists the toolset; connection is not yet verified",
            runtime.label,
            target.agent,
            path.display()
        )),
    }
    Ok(())
}

/// The removal of our toolset from the default agent of a Docker Agent
/// YAML file. `asked` is a removal that named the file: one that is not
/// there is refused then, as setup refuses it, and one that lists no
/// toolset of ours says so, so that a mistyped path never reads as a
/// removal done. A file a receipt names is looked at quietly.
fn agent_file_removal(plan: &mut Plan, history: &History, path: &Path, asked: bool) -> Result<()> {
    let path = &agent_file(path)?;
    let Some(before) = read_config(path)? else {
        ensure!(!asked, "no agent file at {}", path.display());
        return Ok(());
    };
    match super::docker_agent_removal(path, &before)? {
        Some(after) => {
            let mut change = Change {
                runtime: agentdocker_core::docker_agent::RUNTIME.into(),
                channel: "mcp".into(),
                target: project::try_canonical(path)?,
                path: path.to_owned(),
                before: Some(before),
                after: Some(after),
                removal: true,
                executable: false,
                mode: None,
                made: Vec::new(),
                restored_mode: None,
            };
            settle_text(&mut change, history);
            plan.changes.push(change);
        }
        None if asked => plan.notes.push(format!(
            "Docker Agent: the default agent in {} lists no AgentDocker toolset; there is nothing to take out",
            path.display()
        )),
        None => {}
    }
    Ok(())
}

#[cfg(test)]
fn prepare_install(roots: &Roots, names: &[String], executable: &Path) -> Result<Plan> {
    prepare_install_for(roots, names, executable, None)
}

/// `prepare_install`, with the Docker Agent YAML file `--agent` named.
fn prepare_install_for(
    roots: &Roots,
    names: &[String],
    executable: &Path,
    agent: Option<&Path>,
) -> Result<Plan> {
    for runtime in selected_inventory(roots, names)? {
        let selected = if names.is_empty() {
            runtime.installed()
        } else {
            names.contains(&runtime.name)
        };
        if !selected || runtime.name != "claude-code" {
            continue;
        }
        if runtime.mcp == Wiring::Unverified {
            return Err(InstallRefusal {
                kind: RefusalKind::ClaudeMcpNeedsReview,
                message: "Claude Code MCP configuration needs review; nothing changed. Run `agentdocker setup claude-code --health` and review its configuration before setup",
            }
            .into());
        }
        if runtime.mcp == Wiring::Missing && runtime.cli.is_none() {
            return Err(InstallRefusal {
                kind: RefusalKind::ClaudeCliNeeded,
                message: "Claude Code CLI is needed to register MCP; nothing changed. Install Claude Code first, or use `agentdocker setup claude-code --preview` to review the available hooks-only changes",
            }
            .into());
        }
    }
    prepare_for(roots, names, executable, false, agent, None)
}

/// The Antigravity CLI's hooks: AgentDocker's named entry in the hooks
/// file every Antigravity surface on the machine reads, beside whatever
/// else that file names.
fn prepare_antigravity_hooks(plan: &mut Plan, roots: &Roots, executable: &Path) -> Result<()> {
    let spec = agentdocker_core::runtime::spec("antigravity").expect("Antigravity runtime");
    let path = runtimes::hook_config_path(spec, roots);
    let before = read_config(&path)?;
    let mut value = match before.as_deref().filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => serde_json::from_str(raw).context("invalid Antigravity hooks JSON")?,
        None => json!({}),
    };
    let command = crate::hooks::installed_command(executable, "antigravity")?;
    if crate::hooks::merge_antigravity_hook(&mut value, &command)? > 0 {
        plan.changes.push(Change {
            runtime: "antigravity".into(),
            channel: "hooks".into(),
            target: project::try_canonical(&path)?,
            path,
            before,
            after: Some(format!("{}\n", serde_json::to_string_pretty(&value)?)),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        });
    }
    plan.notes.push("Antigravity CLI: its hooks register each session, hand it waiting messages at its start, at each prompt, between tools and when a turn ends, lease its edits, and report its model. The hooks file is read by every Antigravity surface on this machine; the adapter answers only for the CLI and does nothing under the others. Sessions already open load it when they start again. A session started with `agentdocker agy` or `agentdocker start`, or launched by AgentDocker, is woken while idle on macOS and Linux through its live terminal channel, with turn-end standby as the fallback. A plain `agy` started outside AgentDocker reads its queue at its next prompt unless `agentdocker standby` is armed for it.".into());
    Ok(())
}

fn prepare_codex_activity(plan: &mut Plan, roots: &Roots, executable: &Path) -> Result<()> {
    let spec = agentdocker_core::runtime::spec("codex").expect("Codex runtime");
    let path = runtimes::hook_config_path(spec, roots);
    let before = read_config(&path)?;
    let mut value = match &before {
        Some(raw) => serde_json::from_str(raw).context("invalid Codex hooks JSON")?,
        None => json!({}),
    };
    let command = runtimes::hook_command(executable, "codex")?;
    let trusted = ours(&value, "codex");
    if crate::hooks::merge_hooks(&mut value, &command, "codex")? > 0 {
        // Codex keys the person's trust on each hook's definition: one of
        // ours that this plan changes stops running until it is trusted
        // again. One left as it was keeps its trust.
        let after = ours(&value, "codex");
        let changed = trusted.iter().filter(|hook| !after.contains(hook)).count();
        if changed > 0 {
            plan.notes.push(format!(
                "Codex: this plan changes {changed} AgentDocker hook{} you may have trusted; Codex runs {} only once you trust {} again in /hooks",
                if changed == 1 { "" } else { "s" },
                if changed == 1 { "it" } else { "them" },
                if changed == 1 { "it" } else { "them" },
            ));
        }
        plan.changes.push(Change {
            runtime: "codex".into(),
            channel: "activity hooks".into(),
            target: project::try_canonical(&path)?,
            path,
            before,
            after: Some(format!("{}\n", serde_json::to_string_pretty(&value)?)),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        });
    }
    plan.notes.push("Codex: SessionStart starts the native input receiver when supported. Other hooks report activity and deliver queued messages after prompts/tools, with one Stop continuation. They require lifecycle-hook support and review/trust in /hooks. MCP supplies explicit inbox reads and coordination tools. Setup does not grant hook trust or prove model receipt.".into());
    Ok(())
}

/// AgentDocker's own hook definitions in a hooks file, each with its event
/// and matcher: what Codex keys a person's trust on.
fn ours(value: &Value, runtime: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for (event, entries) in value["hooks"].as_object().into_iter().flatten() {
        for entry in entries.as_array().into_iter().flatten() {
            for hook in entry["hooks"].as_array().into_iter().flatten() {
                let mine = hook["type"] == "command"
                    && hook["command"].as_str().is_some_and(|command| {
                        runtimes::hook_command_matches_for(command, "agentdocker", runtime)
                    });
                if mine {
                    found.push(
                        json!({"event": event, "matcher": entry.get("matcher"), "hook": hook}),
                    );
                }
            }
        }
    }
    found
}

/// What the receipts in AgentDocker's home say of the files it has
/// written: every plan that still reads and was more than previewed,
/// newest first. It is what lets a
/// removal that has no receipt of its own put a file back as it was, find
/// a file wired somewhere no inventory looks (a project's hooks file, a
/// repository's `pre-commit` hook, an agent file) and take away a folder
/// that was made for one. A receipt that does not read says nothing, and
/// what a removal does without it is the careful thing: our entries out,
/// the rest of the file left as it is.
#[derive(Default)]
struct History {
    plans: Vec<Plan>,
}

impl History {
    /// The receipts under `directory`, or none where there is no such
    /// folder yet.
    fn read(directory: &Path) -> Self {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Self::default();
        };
        let mut found: Vec<(Option<std::time::SystemTime>, Plan)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().is_none_or(|extension| extension != "json") {
                    return None;
                }
                let plan = load(directory, path.file_stem()?.to_str()?).ok()?;
                // A plan only previewed or refused wrote nothing: what it saw
                // of a file is no part of the file's history.
                if matches!(plan.phase, Phase::Prepared | Phase::Refused) {
                    return None;
                }
                let written = entry.metadata().and_then(|data| data.modified()).ok();
                Some((written, plan))
            })
            .collect();
        found.sort_by_key(|(written, _)| std::cmp::Reverse(*written));
        Self {
            plans: found.into_iter().map(|(_, plan)| plan).collect(),
        }
    }

    /// Every change any receipt recorded for the file at `target`.
    fn ever<'a>(&'a self, target: &'a Path) -> impl Iterator<Item = &'a Change> {
        self.plans
            .iter()
            .flat_map(|plan| &plan.changes)
            .filter(move |change| change.target == target)
    }

    /// The changes the file at `target` descends from: the setups since
    /// it was last without AgentDocker, newest first. A removal ends what
    /// came before it: a file wired again after one starts from what
    /// that setup found, which the tool or the person may have made in
    /// between, and an older setup's record of it says nothing of it.
    fn of<'a>(&'a self, target: &'a Path) -> impl Iterator<Item = &'a Change> {
        let mut wired = false;
        self.ever(target).take_while(move |change| {
            if change.removal {
                !wired
            } else {
                wired = true;
                true
            }
        })
    }

    /// The states `target` was in without AgentDocker's part in it, as
    /// its receipts recorded them, `None` being no file: what each plan
    /// that wired it found, then what each removal left.
    fn without_us<'a>(&'a self, target: &'a Path) -> impl Iterator<Item = Option<&'a str>> {
        self.of(target)
            .filter(|change| !change.removal)
            .map(|change| change.before.as_deref())
            .chain(
                self.of(target)
                    .filter(|change| change.removal)
                    .map(|change| change.after.as_deref()),
            )
    }

    /// The folders made for `target`, deepest first, with the one that is
    /// AgentDocker's by name whoever made it: a skill's own folder.
    fn made(&self, target: &Path) -> Vec<PathBuf> {
        // Whichever setup made a folder, it is one AgentDocker made.
        let mut made: Vec<PathBuf> = self
            .ever(target)
            .flat_map(|change| change.made.iter().cloned())
            .collect();
        if let Some(folder) = target.parent()
            && folder.file_name().is_some_and(|name| name == "agentdocker")
            && folder
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "skills")
        {
            made.push(folder.to_owned());
        }
        deepest_first(&mut made);
        made
    }

    /// Every file a plan wired, with the runtime and the channel it was
    /// wired for: where a removal looks beyond the inventory's own paths.
    /// An `agentfile upgrade` receipt is the person's own edit, never wiring
    /// for `setup --remove` or `setup --leftovers` to take out.
    fn wired(&self) -> Vec<(&str, &str, &Path)> {
        let mut seen = std::collections::BTreeSet::new();
        self.plans
            .iter()
            .flat_map(|plan| &plan.changes)
            .filter(|change| {
                !change.removal
                    && !(change.runtime == "agentfile" && change.channel == "agentfile")
                    && seen.insert(change.target.clone())
            })
            .map(|change| {
                (
                    change.runtime.as_str(),
                    change.channel.as_str(),
                    change.path.as_path(),
                )
            })
            .collect()
    }
}

/// Order folders so that one inside another comes before it, each once.
fn deepest_first(folders: &mut Vec<PathBuf>) {
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.components().count()));
    folders.dedup();
}

/// The folders above `target` that are not there yet, deepest first: what
/// writing it is about to make.
fn missing_folders(target: &Path) -> Vec<PathBuf> {
    target
        .ancestors()
        .skip(1)
        .take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists())
        .map(Path::to_owned)
        .collect()
}

/// Take away the folders made for files that are gone, while each is
/// empty. `remove_dir` removes nothing that holds anything, so a folder
/// the tool or the person has used since stays, with everything in it.
fn prune(changes: &[Change]) {
    let mut folders: Vec<PathBuf> = changes
        .iter()
        .filter(|change| !change.target.exists())
        .flat_map(|change| change.made.iter().cloned())
        .collect();
    deepest_first(&mut folders);
    for folder in folders {
        let _ = std::fs::remove_dir(folder);
    }
}

/// Give a removal the bytes the file had when it last said what the
/// removal leaves it saying: a receipt's own record of the file before
/// AgentDocker was in it. `same` says whether a recorded text says that;
/// `nothing` says the removal leaves no content at all, which matches a
/// record of no file and has the removal delete the one setup made, and
/// the folders made for it. With no such record the removal stands as
/// planned.
fn settle(change: &mut Change, history: &History, same: impl Fn(&str) -> bool, nothing: bool) {
    for recorded in history.without_us(&change.target) {
        match recorded {
            // A file with nothing in it says what no content says.
            Some(text) if same(text) || (nothing && text.trim().is_empty()) => {
                change.after = Some(text.to_owned());
                return;
            }
            None if nothing => {
                change.after = None;
                change.made = history.made(&change.target);
                return;
            }
            _ => {}
        }
    }
}

/// [`settle`] for a file removal edits as text (TOML, a shell startup
/// file, an agent file): the same bytes, or nothing but white space.
fn settle_text(change: &mut Change, history: &History) {
    let Some(after) = change.after.clone() else {
        return;
    };
    settle(
        change,
        history,
        |text| text == after,
        after.trim().is_empty(),
    );
}

/// The backups an earlier AgentDocker left beside `path` when it changed
/// it (`<name>.agentdocker-backup`, then `.1`, `.2`, …). The receipts hold
/// what each change replaced, so none is made any more; a removal takes
/// the old ones away, into its own receipt.
fn backups_of(path: &Path) -> Vec<PathBuf> {
    let backup = path.with_extension("agentdocker-backup");
    let (Some(folder), Some(name)) = (backup.parent(), backup.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|candidate| {
                candidate.strip_prefix(name).is_some_and(|rest| {
                    rest.is_empty()
                        || rest.strip_prefix('.').is_some_and(|index| {
                            !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
                        })
                })
            })
        })
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// Prepare private receipt storage beneath the selected AgentDocker home.
fn directory(home: &Path) -> Result<PathBuf> {
    dirs::secure_state_dir(home)?;
    let directory = home.join(agentdocker_core::paths::SETUP_DIR);
    dirs::secure_state_dir(&directory)?;
    Ok(directory)
}

/// Restrict receipt selection to canonical UUID filenames.
fn receipt(directory: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id),
        "invalid setup plan id"
    );
    Ok(directory.join(format!("{id}.json")))
}

/// Atomically sync the complete recovery receipt before configuration writes.
fn save(directory: &Path, plan: &Plan) -> Result<()> {
    let path = receipt(directory, &plan.id)?;
    if path.symlink_metadata().is_ok() {
        dirs::private_file(&path, false, false)?;
    }
    let mut temporary = tempfile::Builder::new().make_in(directory, dirs::create_private_file)?;
    let contents = serde_json::to_vec_pretty(plan)?;
    ensure!(
        contents.len() <= 64 * 1024 * 1024,
        "setup receipt exceeds 64 MiB"
    );
    temporary.write_all(&contents)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    // Close the staged handle before the platform-specific publication. Windows
    // uses a write-through move; opening a directory as a File fails there.
    agentdocker_host::files::publish_staged(&temporary.into_temp_path(), &path)?;
    Ok(())
}

/// Load a private receipt with explicit format and size validation.
fn load(directory: &Path, id: &str) -> Result<Plan> {
    let file = dirs::private_file(&receipt(directory, id)?, false, false)?;
    parse_plan(file, id)
}

fn parse_plan(file: std::fs::File, id: &str) -> Result<Plan> {
    ensure!(
        file.metadata()?.len() <= 64 * 1024 * 1024,
        "setup receipt exceeds 64 MiB"
    );
    let plan: Plan = serde_json::from_reader(file.take(64 * 1024 * 1024))?;
    // Format 2 adds removals and refusal receipts: changes that may delete a
    // file, steps that take a registration out, and `refused` receipts with no
    // changes or delegated steps. A format 1 receipt holds none of these.
    let removals = plan.changes.iter().any(|change| change.removal)
        || plan.delegated.iter().any(|step| step.removal);
    let refused_valid = plan.phase != Phase::Refused
        || (plan.format == 2 && plan.changes.is_empty() && plan.delegated.is_empty());
    let executable_valid = plan.phase == Phase::Refused || plan.executable.is_some();
    ensure!(
        plan.id == id
            && (plan.format == 2 || (plan.format == 1 && !removals))
            && refused_valid
            && executable_valid
            && plan
                .changes
                .iter()
                .all(|change| change.after.is_some() || change.removal),
        "unsupported or mismatched setup receipt"
    );
    Ok(plan)
}

/// Accept only the original physical target and its recorded before/after bytes.
fn check(change: &Change) -> Result<Option<String>> {
    ensure!(
        project::try_canonical(&change.path)? == change.target,
        "{} now points to a different file; configuration left unchanged",
        change.path.display()
    );
    let current = read_config(&change.path)?;
    ensure!(
        current == change.before || current == change.after,
        "{} changed since preview/apply; preserve the user's edits and create a fresh plan",
        change.path.display()
    );
    Ok(current)
}

/// A file's permission bits, or none where it does not exist or the
/// platform has none to keep.
fn file_mode(path: &Path) -> Result<Option<u32>> {
    #[cfg(unix)]
    {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(metadata.permissions().mode() & 0o7777)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// The mode a change that must run leaves its file with: on apply, a new
/// file `0755` (it arrives private) and an existing one its own mode plus
/// the execute bits it lacked, while a removal keeps the mode it finds; on
/// undo, the mode it had before the plan — so a hook a removal deleted
/// comes back runnable, not as a private file git skips.
#[cfg(unix)]
fn settle_mode(change: &Change, undo: bool) -> Result<()> {
    let mode = std::fs::metadata(&change.target)?.permissions().mode() & 0o7777;
    let wanted = match (undo, change.mode) {
        (true, Some(before)) => before & 0o7777,
        (true, None) => return Ok(()),
        // Taking the block out keeps whatever mode the hook has, unless
        // a receipt says what it had before the block.
        (false, _) if change.removal => match change.restored_mode {
            Some(recorded) => recorded & 0o7777,
            None => return Ok(()),
        },
        (false, _) if change.before.is_none() => 0o755,
        (false, _) => mode | 0o111,
    };
    if mode != wanted {
        std::fs::set_permissions(&change.target, std::fs::Permissions::from_mode(wanted))?;
    }
    Ok(())
}

/// Why a plan in its phase is not applied, and what to do instead.
fn refused(refusal: Refusal, plan: &Plan) -> String {
    let id = &plan.id;
    match refusal {
        Refusal::Undone => "this plan was undone; create a fresh preview to apply again".to_owned(),
        Refusal::UndoUnfinished => format!(
            "this plan's undo was interrupted and is not finished; finish it with \
             `agentdocker setup --undo {id}`, then create a fresh preview to apply again"
        ),
        Refusal::Refused => {
            let why = plan
                .reason
                .as_deref()
                .unwrap_or("setup stopped before a plan could be saved");
            match plan.next_command.as_deref() {
                Some(next) => format!(
                    "this setup run was refused and wrote nothing ({why}); run `{next}` instead"
                ),
                None => format!(
                    "this setup run was refused and wrote nothing ({why}); create a fresh preview to apply"
                ),
            }
        }
    }
}

/// Diagnostics use the same executable and stale-file checks as apply,
/// without taking mutation locks or altering a receipt.
fn check_executable(plan: &Plan) -> Result<()> {
    let executable_path = plan
        .executable
        .as_deref()
        .context("the previewed agentdocker executable is no longer available")?;
    let executable = std::fs::metadata(executable_path)
        .context("the previewed agentdocker executable is no longer available")?;
    #[cfg(unix)]
    ensure!(
        executable.is_file() && executable.permissions().mode() & 0o111 != 0,
        "the previewed agentdocker path is not executable"
    );
    #[cfg(windows)]
    ensure!(
        executable.is_file(),
        "the previewed agentdocker path is not a file"
    );
    Ok(())
}

fn check_file(change: &Change, phase: Phase) -> Result<()> {
    let current = check(change)?;
    let expected = match phase.files() {
        Files::Before => Some(change.before.as_deref()),
        Files::After => Some(change.after.as_deref()),
        Files::Either => None,
    };
    if let Some(expected) = expected {
        ensure!(
            current.as_deref() == expected,
            "{} changed after the last setup step",
            change.path.display()
        );
    }
    Ok(())
}

/// Apply or undo a saved plan, allowing mixed states only during recovery.
/// What the move does from the plan's phase is [`Phase::next`]'s to say.
fn apply(directory: &Path, plan: &mut Plan, undo: bool) -> Result<()> {
    let mutation = super::mutation::Guard::acquire(
        plan.changes
            .iter()
            .map(|change| change.path.clone())
            .chain(plan.delegated.iter().map(|step| step.path.clone())),
    )?;
    let step = match plan.phase.next(undo) {
        Ok(step) => step,
        Err(refusal) => bail!(refused(refusal, plan)),
    };
    if !undo {
        check_executable(plan)?;
    }
    // Prepared/applied/completed receipts have one exact expected state.
    // Only a durable in-progress receipt can explain a mix of before/after.
    for change in &plan.changes {
        mutation.covers(&change.path)?;
        check_file(change, plan.phase)?;
    }
    for step in &plan.delegated {
        mutation.covers(&step.path)?;
        check_delegated(step, undo)?;
    }
    let (through, to) = match step {
        Step::Stay => return Ok(()),
        Step::Record(to) => {
            plan.phase = to;
            plan.reason = None;
            plan.next_command = None;
            return save(directory, plan);
        }
        Step::Work { through, to } => (through, to),
    };
    plan.phase = through;
    save(directory, plan)?; // durable recovery/undo snapshots precede configuration writes
    for index in 0..plan.changes.len() {
        mutation.covers(&plan.changes[index].path)?;
        let current = check(&plan.changes[index])?;
        let desired = if undo {
            plan.changes[index].before.clone()
        } else {
            plan.changes[index].after.clone()
        };
        if current != desired {
            if let Some(contents) = &desired {
                // The folders this write makes are recorded before it makes
                // them, so that taking the file away again can take them too.
                let missing = missing_folders(&plan.changes[index].target);
                if missing
                    .iter()
                    .any(|folder| !plan.changes[index].made.contains(folder))
                {
                    plan.changes[index].made.extend(missing);
                    deepest_first(&mut plan.changes[index].made);
                    save(directory, plan)?;
                }
                super::write_config(&plan.changes[index].path, current.as_deref(), contents)?;
            } else {
                // Remove only the file this receipt created, or the one a removal
                // takes out. Its folders go after every file has, in `prune`.
                check(&plan.changes[index])?;
                std::fs::remove_file(&plan.changes[index].target)?;
            }
            #[cfg(unix)]
            if let Some(parent) = plan.changes[index].target.parent() {
                std::fs::File::open(parent)?.sync_all()?;
            }
        }
        // Settled even when the bytes already were, so an apply or undo
        // resumed after an interruption ends with the mode it should.
        #[cfg(unix)]
        if plan.changes[index].executable && desired.is_some() {
            settle_mode(&plan.changes[index], undo)?;
        }
    }
    prune(&plan.changes);
    // After the file changes, so a plan that cannot pass its own
    // preflight never reaches the provider's tool. Undo takes back only
    // what the apply recorded itself as having made: a registration that
    // was already there when we ran is somebody else's.
    for index in 0..plan.delegated.len() {
        mutation.covers(&plan.delegated[index].path)?;
        if plan.delegated[index].removal {
            if undo {
                if plan.delegated[index].created {
                    restore(&plan.delegated[index])?;
                    plan.delegated[index].created = false;
                }
                continue;
            }
            check_delegated(&plan.delegated[index], false)?;
            if !plan.delegated[index].created {
                if present(&plan.delegated[index])?.is_none() {
                    continue; // already gone; nothing of it to put back
                }
                plan.delegated[index].created = true;
                save(directory, plan)?;
            }
            unregister(&plan.delegated[index])?;
            continue;
        }
        if undo {
            if plan.delegated[index].created {
                deregister(&plan.delegated[index])?;
                plan.delegated[index].created = false;
            }
            continue;
        }
        check_delegated(&plan.delegated[index], false)?;
        if !plan.delegated[index].created {
            if registers_us(&plan.delegated[index])? {
                continue; // pre-existing registration; never ours to undo
            }
            // Persist intent before invoking the provider. Only the exact
            // entry containing this receipt's nonce can satisfy recovery
            // or undo; a later foreign add cannot acquire our ownership.
            plan.delegated[index].created = true;
            save(directory, plan)?;
        }
        register(&plan.delegated[index])?;
    }
    plan.phase = to;
    plan.reason = None;
    plan.next_command = None;
    save(directory, plan)?;
    if plan.phase == Phase::Applied {
        prune_refusals_after_apply(directory, plan);
    }
    Ok(())
}

/// List healthy receipts even when an interrupted write, manual edit or
/// incompatible receipt makes another entry unreadable. Never remove evidence.
fn list_plans(directory: &Path) -> Result<Value> {
    let mut skipped = 0usize;
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        match entry {
            Ok(entry) => paths.push(entry),
            Err(_) => skipped += 1,
        }
    }
    paths.sort_by_key(|entry| {
        std::cmp::Reverse(
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok(),
        )
    });
    let mut plans = Vec::new();
    for entry in paths {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let loaded = path
            .file_stem()
            .and_then(|name| name.to_str())
            .context("invalid setup receipt filename")
            .and_then(|id| load(directory, id));
        match loaded {
            Ok(plan) => {
                plans.push(plan.view());
                if plans.len() == 100 {
                    break;
                }
            }
            Err(_) => skipped += 1,
        }
    }
    Ok(json!({"plans":plans, "limit":100, "skipped_receipts":skipped}))
}

/// What a removal of AgentDocker's wiring (from every tool, or those
/// named) would still do, and what it would find and not take: the answer
/// to whether anything of AgentDocker's is left in the tools' files. It
/// is the removal's own plan, made and not saved, so the two cannot
/// disagree about what there is.
fn leftovers(roots: &Roots, names: &[String]) -> Result<Value> {
    let history = History::read(&dirs::home().join(agentdocker_core::paths::SETUP_DIR));
    let plan = prepare_remove_for(roots, names, None, None, &history)?;
    let view = plan.view();
    Ok(json!({"left": view["changes"], "kept": view["kept"]}))
}

/// Whether [`leftovers`] found nothing at all.
fn clean(left: &Value) -> bool {
    ["left", "kept"]
        .iter()
        .all(|part| left[part].as_array().is_none_or(Vec::is_empty))
}

/// [`leftovers`], in words.
fn said(left: &Value) -> String {
    if clean(left) {
        return "Nothing of AgentDocker's is left in the tools' files.".to_owned();
    }
    let mut lines = Vec::new();
    for change in left["left"].as_array().into_iter().flatten() {
        lines.push(format!(
            "left: {} {} in {}",
            change["runtime"].as_str().unwrap_or_default(),
            change["channel"].as_str().unwrap_or_default(),
            change["path"].as_str().unwrap_or_default()
        ));
    }
    for kept in left["kept"].as_array().into_iter().flatten() {
        lines.push(format!("kept: {}", kept.as_str().unwrap_or_default()));
    }
    if left["left"].as_array().is_some_and(|left| !left.is_empty()) {
        lines.push("`agentdocker setup --remove` takes out what is left.".to_owned());
    }
    lines.join("\n")
}

/// What an uninstall checks first: the wiring a removal would still
/// take out of the tools. Uninstalling over it leaves each tool running
/// hooks and an MCP server that are gone, with no AgentDocker left to
/// take them out, so it is refused unless the person says to keep them;
/// a preview says what it found and goes on. A check that cannot be made
/// (a tool's file that does not read) refuses the same way.
pub fn before_uninstall(preview: bool, keep: bool) -> Result<()> {
    let mut roots = Roots::from_env();
    roots.versions = false;
    let left = match leftovers(&roots, &[]) {
        Ok(left) => left,
        // A check that could not be made is not a check passed.
        Err(error) => {
            eprintln!("the tools' files could not be checked for AgentDocker's wiring: {error:#}");
            ensure!(
                preview || keep,
                "whether a tool is still wired to AgentDocker is not known: put right what the check stopped at and run `agentdocker setup --leftovers`, or pass `--keep-setup` to uninstall without the check"
            );
            return Ok(());
        }
    };
    if clean(&left) {
        return Ok(());
    }
    eprintln!("{}", said(&left));
    ensure!(
        preview || keep,
        "tools are still wired to AgentDocker: run `agentdocker setup --remove` first, or pass `--keep-setup` to uninstall and leave them wired"
    );
    Ok(())
}

/// The folders a session started here reads a project's hooks files from
/// ([`runtimes::project_hook_files`]): this one and its checkout's root.
/// None when the current folder is gone.
pub fn session_folders() -> Vec<PathBuf> {
    let Ok(here) = std::env::current_dir() else {
        return Vec::new();
    };
    let project = project::discover(&here);
    let checkout = project.worktree.unwrap_or(project.root);
    vec![here, checkout]
}

/// `agentdocker hook install` and `hook uninstall`: AgentDocker's hooks
/// in one hooks file, a project's own or the provider's, added or taken
/// out as a one-change plan with a receipt like any other, so that `setup
/// --undo` reverses it and a removal of everything finds the file.
pub fn hooks_file(runtime: &'static str, path: &Path, remove: bool) -> Result<()> {
    let path =
        std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    let directory = directory(&dirs::home())?;
    let lock_path = directory.join("setup.lock");
    dirs::private_file(&lock_path, true, false)?;
    let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
        .context("another setup operation is in progress")?;
    let executable = crate::desktop::setup_executable()
        .context("cannot locate the active agentdocker binary")?;
    let Some(plan) = hooks_plan(&directory, &executable, runtime, &path, remove)? else {
        if remove {
            eprintln!("{}: no AgentDocker hooks in it", path.display());
        } else {
            // Nothing to add, so the file is left byte for byte alone.
            eprintln!("{}: hooks already installed", path.display());
        }
        return Ok(());
    };
    if remove {
        eprintln!(
            "{}: AgentDocker's hooks taken out; `agentdocker setup --undo {}` puts them back",
            path.display(),
            plan.id
        );
    } else {
        if runtime == "codex" {
            eprintln!(
                "Codex hooks deliver queued messages and require review/trust in /hooks. MCP supplies coordination tools. Existing sessions may need to be resumed to load configuration."
            );
        }
        eprintln!(
            "{}: {}; `agentdocker hook uninstall` here, `agentdocker setup --undo {}` or a `setup --remove` takes them out",
            path.display(),
            plan.notes[0],
            plan.id
        );
    }
    Ok(())
}

/// The one-change plan [`hooks_file`] makes, saved under `directory` and
/// applied: `None` when the file already holds the hooks it would add, or
/// none it would take.
fn hooks_plan(
    directory: &Path,
    executable: &Path,
    runtime: &str,
    path: &Path,
    remove: bool,
) -> Result<Option<Plan>> {
    let mut plan = Plan {
        format: 2,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Prepared,
        executable: Some(executable.to_owned()),
        targets: vec![runtime.to_owned()],
        changes: Vec::new(),
        delegated: Vec::new(),
        notes: Vec::new(),
        kept: Vec::new(),
        refusal_kind: None,
        reason: None,
        next_command: None,
    };
    if remove {
        removal_at(
            &mut plan,
            &History::read(directory),
            runtime,
            "hooks",
            path.to_owned(),
        )?;
        backup_removals(&mut plan, runtime, path)?;
        if plan.changes.is_empty() {
            return Ok(None);
        }
    } else {
        ensure!(
            agentdocker_core::runtime::spec(runtime).is_some_and(runtimes::hooks_supported),
            "AgentDocker's hooks for {runtime} are not installed on this platform"
        );
        let before = read_config(path)?;
        let Some((after, added, command)) =
            crate::hooks::hooks_file_with(before.as_deref(), runtime, executable)
                .with_context(|| format!("cannot plan {}", path.display()))?
        else {
            return Ok(None);
        };
        plan.changes.push(Change {
            runtime: runtime.into(),
            channel: "hooks".into(),
            target: project::try_canonical(path)?,
            path: path.to_owned(),
            before,
            after: Some(after),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        });
        plan.notes
            .push(format!("{added} hook entries running `{command}`"));
    }
    save(directory, &plan)?;
    if let Err(error) = apply(directory, &mut plan, false) {
        stamp_apply_failure(directory, &mut plan, false, &error);
        bail!(
            "{error:#}; plan {} is retained for review/resume or undo",
            plan.id
        );
    }
    Ok(Some(plan))
}

/// Write an `agentfile upgrade` rewrite through a Format-2 setup receipt in
/// `<home>/setup/` (`runtime: "agentfile"`, `channel: "agentfile"`) so
/// `agentdocker setup --undo <id>` restores the version-1 bytes verbatim.
/// Returns the saved setup plan id.
pub fn record_agentfile_upgrade(
    path: &Path,
    before: String,
    after: String,
    note: String,
) -> Result<String> {
    let abs =
        std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    let directory = directory(&dirs::home())?;
    let lock_path = directory.join("setup.lock");
    dirs::private_file(&lock_path, true, false)?;
    let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
        .context("another setup operation is in progress")?;
    let executable = crate::desktop::setup_executable()
        .context("cannot locate the active agentdocker binary")?;
    let mut plan = Plan {
        format: 2,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Prepared,
        executable: Some(executable),
        targets: Vec::new(),
        changes: vec![Change {
            runtime: "agentfile".into(),
            channel: "agentfile".into(),
            target: project::try_canonical(&abs)?,
            path: abs,
            before: Some(before),
            after: Some(after),
            removal: false,
            executable: false,
            mode: None,
            made: Vec::new(),
            restored_mode: None,
        }],
        delegated: Vec::new(),
        notes: vec![note],
        kept: Vec::new(),
        refusal_kind: None,
        reason: None,
        next_command: None,
    };
    save(&directory, &plan)?;
    if let Err(error) = apply(&directory, &mut plan, false) {
        stamp_apply_failure(&directory, &mut plan, false, &error);
        bail!(
            "{error:#}; plan {} is retained for review/resume or undo",
            plan.id
        );
    }
    Ok(plan.id)
}

/// Build (without saving) a Format-2 setup removal plan covering all
/// repo-local setup entries inside `(project_root, common_git)`: the
/// repository's `pre-commit` backstop hook, repo-local hooks files
/// (`.claude/settings{,.local}.json`, `.codex/hooks.json`, `.agents/hooks.json`),
/// and any setup receipt targeting a file inside the repository or its common
/// git directory (such as a Docker Agent YAML file). `agentfile upgrade`
/// receipts are excluded because they are the person's own edits.
fn plan_repo_setup_removal(
    project_root: &Path,
    common_git: &Path,
    history: &History,
    executable: &Path,
) -> Result<Plan> {
    let canon_root = project::canonical(project_root);
    let canon_common = project::canonical(common_git);
    let mut plan = Plan {
        format: 2,
        id: uuid::Uuid::new_v4().to_string(),
        phase: Phase::Prepared,
        executable: Some(executable.to_owned()),
        targets: Vec::new(),
        changes: Vec::new(),
        delegated: Vec::new(),
        notes: Vec::new(),
        kept: Vec::new(),
        refusal_kind: None,
        reason: None,
        next_command: None,
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut looked: Vec<(String, PathBuf)> = Vec::new();

    if let Some(hook) = crate::git_hook::hook_path(&canon_root) {
        let target = project::try_canonical(&hook)?;
        if seen.insert(target) {
            looked.push(("git".to_owned(), hook.clone()));
            git_hook_removal(&mut plan, history, hook, false)?;
        }
    }

    for (runtime, rel) in ["claude-code", "codex", "antigravity"]
        .into_iter()
        .flat_map(|runtime| {
            runtimes::project_hook_files(runtime)
                .into_iter()
                .map(move |rel| (runtime, rel))
        })
    {
        let path = canon_root.join(rel);
        let Ok(target) = project::try_canonical(&path) else {
            continue;
        };
        if !seen.insert(target) {
            continue;
        }
        looked.push((runtime.to_owned(), path.clone()));
        if let Err(error) = removal_at(&mut plan, history, runtime, "hooks", path.clone()) {
            plan.kept.push(format!(
                "{runtime}: {} was not read ({error:#}); take AgentDocker's entries out of it by hand",
                path.display()
            ));
        }
    }

    for (runtime, channel, path) in history.wired() {
        let Ok(target) = project::try_canonical(path) else {
            continue;
        };
        if !target.starts_with(&canon_root) && !target.starts_with(&canon_common) {
            continue;
        }
        if !seen.insert(target) {
            continue;
        }
        looked.push((runtime.to_owned(), path.to_owned()));
        if let Err(error) = removal_at(&mut plan, history, runtime, channel, path.to_owned()) {
            plan.kept.push(format!(
                "{runtime}: {} was not read ({error:#}); take AgentDocker's entries out of it by hand",
                path.display()
            ));
        }
    }

    for (runtime, path) in &looked {
        backup_removals(&mut plan, runtime, path)?;
    }

    if !plan.changes.is_empty() {
        plan.notes.push(
            "Removal takes out only repo-local AgentDocker setup entries; `agentdocker setup --undo <id>` puts back what this removed, while the files are unchanged since."
                .into(),
        );
    }

    Ok(plan)
}

/// Inspect repo-local setup entries and active `agentfile upgrade` receipts
/// inside `(project_root, common_git)` without writing anything or creating
/// directories.
pub fn repo_setup_entries(
    project_root: &Path,
    common_git: &Path,
) -> Result<(Vec<agentdocker_core::repo::RepoSetupFootprint>, Vec<String>)> {
    use agentdocker_core::repo::{RepoSetupFootprint, SETUP_REMOVE_HINT};

    let canon_root = project::canonical(project_root);
    let canon_common = project::canonical(common_git);
    let history = History::read(&dirs::home().join(agentdocker_core::paths::SETUP_DIR));
    let plan = plan_repo_setup_removal(
        &canon_root,
        &canon_common,
        &history,
        &std::env::current_exe()?,
    )?;

    let mut entries: Vec<RepoSetupFootprint> = plan
        .changes
        .into_iter()
        .map(|change| RepoSetupFootprint {
            runtime: change.runtime,
            channel: change.channel,
            path: change.path,
            receipt_id: None,
            is_agentfile_upgrade: false,
            hint: SETUP_REMOVE_HINT.to_owned(),
        })
        .collect();

    // Surface the latest active `agentfile upgrade` receipt for any Agentfile
    // inside this repository so the person sees its `--undo` id; `has_leftovers`
    // never counts it as AgentDocker footprint.
    let mut seen_agentfiles = std::collections::BTreeSet::new();
    for receipt in &history.plans {
        for change in &receipt.changes {
            if change.runtime != "agentfile" || change.channel != "agentfile" {
                continue;
            }
            if !change.target.starts_with(&canon_root) && !change.target.starts_with(&canon_common)
            {
                continue;
            }
            if !seen_agentfiles.insert(change.target.clone()) {
                continue;
            }
            if receipt.phase != Phase::Undone && change.path.exists() {
                entries.push(RepoSetupFootprint {
                    runtime: "agentfile".into(),
                    channel: "agentfile".into(),
                    path: change.path.clone(),
                    receipt_id: Some(receipt.id.clone()),
                    is_agentfile_upgrade: true,
                    hint: format!("agentdocker setup --undo {}", receipt.id),
                });
            }
        }
    }

    Ok((entries, plan.kept))
}

/// Summary of removing repo-local setup entries through setup's own receipt
/// mechanism (`--include-setup` on `agentdocker repo clean`).
pub struct RepoSetupRemoval {
    pub plan_id: Option<String>,
    pub changes: usize,
    pub kept: Vec<String>,
}

/// Remove (or preview removing) repo-local setup entries by creating and
/// saving a Format-2 plan in `<home>/setup/` (preserving setup `History`) and,
/// when `!preview`, applying it via [`apply`].
pub fn remove_repo_setup(
    project_root: &Path,
    common_git: &Path,
    preview: bool,
) -> Result<Option<RepoSetupRemoval>> {
    let directory = directory(&dirs::home())?;
    let lock_path = directory.join("setup.lock");
    dirs::private_file(&lock_path, true, false)?;
    let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
        .context("another setup operation is in progress")?;
    let executable = crate::desktop::setup_executable()
        .context("cannot locate the active agentdocker binary")?;
    let history = History::read(&directory);
    let mut plan = plan_repo_setup_removal(project_root, common_git, &history, &executable)?;
    if plan.changes.is_empty() && plan.kept.is_empty() {
        return Ok(None);
    }
    if plan.changes.is_empty() {
        return Ok(Some(RepoSetupRemoval {
            plan_id: None,
            changes: 0,
            kept: plan.kept,
        }));
    }
    save(&directory, &plan)?;
    if !preview && let Err(error) = apply(&directory, &mut plan, false) {
        stamp_apply_failure(&directory, &mut plan, false, &error);
        bail!(
            "{error:#}; setup plan {} is retained for review/resume or undo",
            plan.id
        );
    }
    Ok(Some(RepoSetupRemoval {
        plan_id: Some(plan.id),
        changes: plan.changes.len(),
        kept: plan.kept,
    }))
}

/// Apply a previously prepared `<home>/setup/` plan referenced by a prepared
/// repository clean receipt (`agentdocker repo clean --apply <id>`).
pub fn apply_saved_setup_plan(plan_id: &str) -> Result<RepoSetupRemoval> {
    let directory = directory(&dirs::home())?;
    let lock_path = directory.join("setup.lock");
    dirs::private_file(&lock_path, true, false)?;
    let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
        .context("another setup operation is in progress")?;
    let mut plan = load(&directory, plan_id)?;
    if let Err(error) = apply(&directory, &mut plan, false) {
        stamp_apply_failure(&directory, &mut plan, false, &error);
        bail!(
            "{error:#}; setup plan {} is retained for review/resume or undo",
            plan.id
        );
    }
    Ok(RepoSetupRemoval {
        plan_id: Some(plan.id),
        changes: plan.changes.len(),
        kept: plan.kept,
    })
}

/// Preview the setup plan for a single runtime (used by `agentdocker start`'s
/// inline setup step without saving or writing any file). Returns
/// `(channel, action, path)` lines from the standard guided setup planner.
pub(crate) fn preview_runtime_setup(runtime: &str) -> Result<Vec<(String, String, String)>> {
    let mut roots = Roots::from_env();
    roots.versions = false;
    let names = vec![runtime.to_owned()];
    let plan = prepare_install_for(&roots, &names, &crate::desktop::setup_executable()?, None)?;
    let view = plan.view();
    let mut items = Vec::new();
    if let Some(changes) = view["changes"].as_array() {
        for change in changes {
            let channel = change["channel"].as_str().unwrap_or("config").to_owned();
            let action = change["action"].as_str().unwrap_or("update").to_owned();
            let path = change["path"].as_str().unwrap_or("").to_owned();
            items.push((channel, action, path));
        }
    }
    Ok(items)
}

/// Apply standard guided setup for a single runtime, saving its Format-2
/// receipt under `<home>/setup/` under `setup.lock`, and return the plan id.
pub(crate) fn apply_runtime_setup(runtime: &str) -> Result<String> {
    let names = vec![runtime.to_owned()];
    validate_targets(&names, None)?;
    let mut roots = Roots::from_env();
    roots.versions = false;
    let home = dirs::home();
    let directory = directory(&home)?;
    let lock_path = directory.join("setup.lock");
    dirs::private_file(&lock_path, true, false)?;
    let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
        .context("another setup operation is in progress")?;
    let mut plan = prepare_install_or_refuse(
        &directory,
        &roots,
        &names,
        None,
        crate::desktop::setup_executable,
    )?;
    save(&directory, &plan)?;
    if let Err(error) = apply(&directory, &mut plan, false) {
        if plan.phase.next(false).is_ok() {
            stamp_apply_failure(&directory, &mut plan, false, &error);
        }
        bail!(
            "{error:#}; plan {} is retained for review/resume or undo",
            plan.id
        );
    }
    Ok(plan.id)
}

/// One mutually exclusive guided setup operation.
pub enum Action<'a> {
    Preview,
    /// Ordinary CLI setup applies a newly saved plan with the same undo rules.
    Install,
    Apply(&'a str),
    Undo(&'a str),
    /// Take AgentDocker's wiring out of the selected tools, applied at once.
    Remove,
    /// The same removal, saved to review and `--apply` later.
    RemovePreview,
    /// What a removal of everything would still find: nothing changed,
    /// nothing saved.
    Leftovers,
    Health,
    List,
    Show(&'a str),
}

/// Build the `setup --health` report from injectable roots and receipt folder.
/// Reads `<home>/setup/` directly without requiring the daemon to be running.
fn health_report(
    roots: &Roots,
    names: &[String],
    setup_dir: &Path,
    folders: &[PathBuf],
    reachable: bool,
    diagnostic: String,
) -> Result<Value> {
    let inventory = selected_inventory(roots, names)?;
    for name in names {
        ensure!(
            inventory.iter().any(|runtime| runtime.name == *name),
            "unknown runtime `{name}`"
        );
    }
    let summaries = runtimes::setup_receipts::read_summaries(setup_dir);
    let runtimes = inventory
        .iter()
        .filter(|runtime| names.is_empty() || names.contains(&runtime.name))
        .map(|runtime| {
            let unfinished = agentdocker_core::setup::latest_unfinished(&summaries, runtime);
            let checks = agentdocker_core::runtime::RUNTIMES
                .iter()
                .find(|spec| spec.name == runtime.name)
                .map(|spec| {
                    let mut checks = runtimes::health::inspect(spec, roots, "agentdocker");
                    checks.extend(runtimes::health::duplicated(
                        spec,
                        roots,
                        folders,
                        "agentdocker",
                    ));
                    if let Some(ref unfinished) = unfinished {
                        checks.push(runtimes::health::Check {
                            channel: "setup",
                            configuration: None,
                            status: runtimes::health::Status::Incomplete,
                            executable: None,
                            detail: unfinished.summary_line(),
                        });
                    }
                    checks
                });
            let mut entry = serde_json::Map::new();
            entry.insert("name".into(), json!(runtime.name));
            entry.insert("installed".into(), json!(runtime.installed()));
            entry.insert("mcp_configuration".into(), json!(runtime.mcp));
            entry.insert("hooks_configuration".into(), json!(runtime.hooks));
            entry.insert("hooks_outdated".into(), json!(runtime.hooks_outdated()));
            entry.insert("hooks_missing".into(), json!(runtime.hooks_missing));
            entry.insert("provider_round_trip".into(), json!("not_tested"));
            entry.insert("checks".into(), json!(checks));
            if let Some(unfinished) = unfinished {
                entry.insert("unfinished_setup".into(), json!(unfinished));
            }
            Value::Object(entry)
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "shell_status": shell::ShellStatus::observe(roots).report(setup_dir, &summaries),
        "daemon_reachable": reachable,
        "daemon": diagnostic,
        "runtimes": runtimes,
        "notes": ["Configuration detection and daemon connectivity are separate checks. A fresh provider session must prove tool/message consumption."]
    }))
}

/// Dispatch a guided operation and print only its redacted public description.
pub async fn run(
    socket: Option<PathBuf>,
    names: &[String],
    action: Action<'_>,
    json_output: bool,
    shell: bool,
    agent: Option<&Path>,
    git_hook: bool,
) -> Result<()> {
    // The repository `--git-hook` protects: the one the command runs in.
    let repo = if git_hook {
        Some(std::env::current_dir().context("cannot read the working directory")?)
    } else {
        None
    };
    let remove = matches!(action, Action::Remove | Action::RemovePreview);
    let install = matches!(action, Action::Install | Action::Remove);
    let apply_id = if let Action::Apply(id) = action {
        Some(id)
    } else {
        None
    };
    let undo_id = if let Action::Undo(id) = action {
        Some(id)
    } else {
        None
    };
    let show_id = if let Action::Show(id) = action {
        Some(id)
    } else {
        None
    };
    let health = matches!(action, Action::Health);
    let list = matches!(action, Action::List);
    let mut roots = Roots::from_env();
    roots.versions = false;
    if matches!(action, Action::Leftovers) {
        let left = leftovers(&roots, names)?;
        if json_output {
            println!("{}", serde_json::to_string(&left)?);
        } else {
            eprintln!("{}", said(&left));
        }
        if !clean(&left) {
            std::process::exit(1);
        }
        return Ok(());
    }
    let mut ending = None;
    let value = if list || show_id.is_some() {
        let home = dirs::home();
        let directory_path = home.join(agentdocker_core::paths::SETUP_DIR);
        if list && !directory_path.exists() {
            json!({"plans": []})
        } else {
            ensure!(directory_path.is_dir(), "no saved setup plans");
            let directory = directory(&home)?;
            if let Some(id) = show_id {
                load(&directory, id)?.view()
            } else {
                list_plans(&directory)?
            }
        }
    } else if health {
        let client = Client::new(socket).with_start_timeout(None);
        let (reachable, diagnostic) =
            match tokio::time::timeout(Duration::from_secs(3), client.call(&Request::Ping)).await {
                Ok(Ok(Response::Pong { version, .. })) => (true, format!("agentd {version}")),
                Ok(Ok(_)) => (false, "unexpected daemon response".to_owned()),
                Ok(Err(error)) => (false, error.to_string()),
                Err(_) => (false, "daemon connection timed out".to_owned()),
            };
        let folders = session_folders();
        let setup_dir = dirs::home().join(agentdocker_core::paths::SETUP_DIR);
        health_report(&roots, names, &setup_dir, &folders, reachable, diagnostic)?
    } else {
        // Validate unknown runtimes and --agent before creating `<home>/setup`
        // or taking `setup.lock`, so invalid arguments leave no receipt.
        if matches!(
            action,
            Action::Install | Action::Preview | Action::Remove | Action::RemovePreview
        ) {
            validate_targets(names, agent)?;
        }
        let directory = directory(&dirs::home())?;
        let lock_path = directory.join("setup.lock");
        dirs::private_file(&lock_path, true, false)?;
        let _lock = agentdocker_host::lock::try_exclusive(&lock_path)?
            .context("another setup operation is in progress")?;
        let mut plan = if let Some(id) = apply_id.or(undo_id) {
            load(&directory, id)?
        } else if remove {
            prepare_remove_for(
                &roots,
                names,
                agent,
                repo.as_deref(),
                &History::read(&directory),
            )?
        } else if install {
            prepare_install_or_refuse(
                &directory,
                &roots,
                names,
                agent,
                crate::desktop::setup_executable,
            )?
        } else {
            prepare_for(
                &roots,
                names,
                &crate::desktop::setup_executable()?,
                shell,
                agent,
                repo.as_deref(),
            )?
        };
        // Wiring the tools from inside a repository, setup says the commit
        // backstop is there to have; it never plans it unasked.
        if !remove
            && !shell
            && !git_hook
            && apply_id.is_none()
            && undo_id.is_none()
            && let Ok(cwd) = std::env::current_dir()
        {
            offer_git_hook(&mut plan, &cwd);
        }
        if install {
            // Keep an addressable receipt even when apply's preflight refuses.
            // apply also persists its recovery state before any provider write.
            save(&directory, &plan)?;
        }
        if install || apply_id.is_some() || undo_id.is_some() {
            let undo = undo_id.is_some();
            if let Err(error) = apply(&directory, &mut plan, undo) {
                if plan.phase.next(undo).is_ok() {
                    stamp_apply_failure(&directory, &mut plan, undo, &error);
                }
                if plan.phase == Phase::Refused {
                    return Err(error);
                }
                bail!(
                    "{error:#}; plan {} is retained for review/resume or undo",
                    plan.id
                );
            }
        } else {
            save(&directory, &plan)?;
        }
        if !json_output {
            ending = shell::ending(&roots, &plan, &action, shell);
        }
        plan.view()
    };
    if json_output {
        println!("{}", serde_json::to_string(&value)?);
    } else if let Some(id) = value["id"].as_str() {
        eprintln!("{}", serde_json::to_string_pretty(&value)?);
        if remove && install {
            // The removal is checked by what another one would still find.
            if let Ok(left) = leftovers(&roots, names) {
                eprintln!("{}", said(&left));
            }
            eprintln!("Put back what this removed: agentdocker setup --undo {id}");
        } else if remove {
            eprintln!("Remove with: agentdocker setup --apply {id}");
        } else if install {
            eprintln!("Undo this setup: agentdocker setup --undo {id}");
        } else if ending.is_none()
            && apply_id.is_none()
            && undo_id.is_none()
            && value["changes"].as_array().is_some_and(|c| !c.is_empty())
        {
            eprintln!("Apply with: agentdocker setup --apply {id}");
        }
        println!("{id}");
        if let Some(line) = ending {
            std::io::stdout().flush()?;
            eprintln!("{line}");
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The telemetry note shows the lines a person adds, with the daemon's
    /// configured receiver in them, and says what to configure first when
    /// there is none. It is a note: no file of theirs is in the plan for it.
    #[test]
    fn the_telemetry_note_previews_the_environment_and_never_writes_it() {
        let configured: agentdocker_core::config::DaemonConfig =
            toml::from_str("[usage]\notlp_listen = \"127.0.0.1:4318\"\n").unwrap();
        let note = telemetry_note(Some(&configured.usage));
        for line in [
            "CLAUDE_CODE_ENABLE_TELEMETRY=1",
            "OTEL_LOGS_EXPORTER=otlp",
            "OTEL_EXPORTER_OTLP_PROTOCOL=http/json",
            "OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318",
            "provider-reported estimated cost",
            "does not write these",
        ] {
            assert!(note.contains(line), "{line}: {note}");
        }
        let unset = telemetry_note(None);
        assert!(unset.contains("otlp_listen") && !unset.contains("OTEL_EXPORTER_OTLP_ENDPOINT="));
        assert_eq!(
            telemetry_note(Some(&agentdocker_core::config::UsageConfig::default())),
            unset
        );
    }

    /// `--git-hook` is one reviewable change to the repository's `pre-commit`
    /// hook: a hook the person has keeps its lines and gains the block and
    /// the execute bit it lacked, undone to the byte; no hook becomes an
    /// executable `sh` script, which `--remove --git-hook` deletes again;
    /// outside a repository it is a note, not a change.
    #[test]
    fn the_git_hook_is_planned_applied_undone_and_removed_like_any_other_change() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let hook = repo.join(".git/hooks/pre-commit");
        let theirs = "#!/bin/sh\nnpm test\n";
        std::fs::write(&hook, theirs).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
        let executable = tmp.path().join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let directory = directory(&tmp.path().join("state")).unwrap();

        let mut plan = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].channel, "pre-commit hook");
        assert_eq!(plan.changes[0].runtime, "git");
        assert!(plan.changes[0].executable);
        assert_eq!(
            plan.changes[0].path.canonicalize().unwrap(),
            hook.canonicalize().unwrap()
        );
        let after = plan.changes[0].after.clone().unwrap();
        assert!(
            after.starts_with("#!/bin/sh\n# >>> agentdocker >>>"),
            "{after}"
        );
        assert!(
            after.ends_with("# <<< agentdocker <<<\nnpm test\n"),
            "{after}"
        );
        assert!(after.contains("hook pre-commit || exit $?"));
        assert!(plan.delegated.is_empty());
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("never blocks you when the daemon is down")),
            "{:?}",
            plan.notes
        );
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("is not executable, so git has been skipping it")),
            "{:?}",
            plan.notes
        );
        assert!(
            !plan.notes.iter().any(|n| n.contains("core.hooksPath")),
            "the hooks are in the git directory"
        );
        let view = plan.view().to_string();
        assert!(!view.contains("npm test"), "snapshots stay private");
        assert!(view.contains("pre-commit hook"));

        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), after);
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o755,
            "their hook gained the execute bits"
        );
        assert_eq!(crate::git_hook::wiring(&hook, &executable), Wiring::Wired);
        let again = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        assert!(again.changes.is_empty());
        assert!(
            again
                .notes
                .iter()
                .any(|n| n.contains("already refuses commits"))
        );

        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), theirs);
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o644,
            "undo puts the mode back too: their hook is inert again"
        );
        assert_eq!(crate::git_hook::wiring(&hook, &executable), Wiring::Missing);

        // The block is removed from their hook, leaving their lines.
        let mut plan = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        let mut removal =
            prepare_remove_for(&roots, &[], None, Some(&repo), &History::default()).unwrap();
        assert_eq!(removal.changes.len(), 1, "only the hook, not the tools");
        assert!(removal.changes[0].removal);
        assert_eq!(removal.changes[0].after.as_deref(), Some(theirs));
        save(&directory, &removal).unwrap();
        apply(&directory, &mut removal, false).unwrap();
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), theirs);
        let nothing =
            prepare_remove_for(&roots, &[], None, Some(&repo), &History::default()).unwrap();
        assert!(nothing.changes.is_empty());
        assert!(
            nothing
                .notes
                .iter()
                .any(|n| n.contains("no agentdocker block"))
        );

        // No hook at all: a new executable script, deleted by the removal.
        std::fs::remove_file(&hook).unwrap();
        let mut plan = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        assert!(plan.changes[0].before.is_none());
        assert!(
            plan.changes[0]
                .after
                .as_deref()
                .unwrap()
                .starts_with("#!/bin/sh\n# >>> agentdocker >>>")
        );
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let mut removal =
            prepare_remove_for(&roots, &[], None, Some(&repo), &History::default()).unwrap();
        assert_eq!(removal.changes[0].after, None, "the file was ours");
        save(&directory, &removal).unwrap();
        apply(&directory, &mut removal, false).unwrap();
        assert!(!hook.exists());
        apply(&directory, &mut removal, true).unwrap();
        assert!(hook.exists(), "undoing the removal puts it back");
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o755,
            "runnable, as it was, not a private file git skips"
        );
        assert_eq!(crate::git_hook::wiring(&hook, &executable), Wiring::Wired);

        // The current block in a hook git cannot run is not wired: the plan
        // gives it the execute bit, and says why, with the bytes unchanged.
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            crate::git_hook::wiring(&hook, &executable),
            Wiring::Unverified
        );
        let mut plan = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].before, plan.changes[0].after);
        assert_eq!(plan.changes[0].mode, Some(0o600));
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("is not executable, so git has been skipping it")),
            "{:?}",
            plan.notes
        );
        assert!(
            !plan
                .notes
                .iter()
                .any(|n| n.contains("older agentdocker block"))
        );
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o711,
            "its own mode plus the execute bits"
        );
        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(
            std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // A hook in another language is a note, not a change.
        std::fs::write(&hook, "#!/usr/bin/env python3\nprint('lint')\n").unwrap();
        let other = prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap();
        assert!(other.changes.is_empty());
        assert!(
            other
                .notes
                .iter()
                .any(|n| n.contains("is not a shell script")),
            "{:?}",
            other.notes
        );

        let outside = tmp.path().join("plain");
        std::fs::create_dir_all(&outside).unwrap();
        let note = prepare_for(&roots, &[], &executable, false, None, Some(&outside)).unwrap();
        assert!(note.changes.is_empty());
        assert!(note.notes[0].contains("not inside a git repository"));
    }

    /// `--shell` is one reviewable change to the shell's startup file:
    /// previewed with the person's other lines untouched, applied with
    /// their mode kept, and undone to the byte. A shell setup does not
    /// know is a note, not a guess.
    #[test]
    fn the_shell_block_is_planned_applied_and_undone_like_any_other_change() {
        let tmp = tempfile::tempdir().unwrap();
        let mut roots = roots(tmp.path());
        roots.shell = Some("/bin/zsh".into());
        let rc = tmp.path().join(".zshrc");
        std::fs::write(&rc, "export EDITOR=vi\n").unwrap();
        std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o644)).unwrap();
        let executable = tmp.path().join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut plan = prepare(&roots, &[], &executable, true).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].channel, "shell");
        assert_eq!(plan.changes[0].path, rc);
        assert!(
            plan.changes[0]
                .after
                .as_deref()
                .unwrap()
                .starts_with("export EDITOR=vi\n\n# >>> agentdocker >>>")
        );
        assert!(plan.delegated.is_empty(), "no provider tool is involved");
        let view = plan.view();
        assert!(
            !view.to_string().contains("export EDITOR"),
            "snapshots stay private"
        );

        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(runtimes::shell::wiring(&roots), Wiring::Wired);
        assert_eq!(
            std::fs::metadata(&rc).unwrap().permissions().mode() & 0o777,
            0o644,
            "the startup file keeps its mode"
        );
        let again = prepare(&roots, &[], &executable, true).unwrap();
        assert!(again.changes.is_empty());
        assert!(
            again
                .notes
                .iter()
                .any(|n| n.contains("already wires `claude`, `codex`, and `agy`"))
        );

        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), "export EDITOR=vi\n");
        assert_eq!(runtimes::shell::wiring(&roots), Wiring::Missing);

        // An earlier `claude`-only block is recognised as Legacy (not Unverified),
        // upgraded in place by `setup --shell`, and undone back to the exact bytes
        // from before setup.
        let legacy_file = format!(
            "export EDITOR=vi\n\n{}",
            runtimes::shell::legacy_blocks("zsh")[0]
        );
        std::fs::write(&rc, &legacy_file).unwrap();
        assert_eq!(
            runtimes::shell::state(&roots),
            runtimes::shell::ShellState::Legacy
        );
        assert_eq!(runtimes::shell::wiring(&roots), Wiring::Wired);
        let mut upgrade = prepare(&roots, &[], &executable, true).unwrap();
        assert_eq!(upgrade.changes.len(), 1);
        assert!(
            upgrade
                .notes
                .iter()
                .any(|n| n.contains("upgrades it in place"))
        );
        save(&directory, &upgrade).unwrap();
        apply(&directory, &mut upgrade, false).unwrap();
        assert_eq!(
            runtimes::shell::state(&roots),
            runtimes::shell::ShellState::Current
        );
        apply(&directory, &mut upgrade, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            legacy_file,
            "undo restores the exact pre-upgrade bytes"
        );

        roots.shell = Some("/bin/tcsh".into());
        let unknown = prepare(&roots, &[], &executable, true).unwrap();
        assert!(unknown.changes.is_empty());
        assert!(unknown.notes[0].contains("not a shell setup knows"));
    }

    fn roots(path: &Path) -> Roots {
        Roots {
            home: path.to_owned(),
            codex_home: None,
            claude_config_dir: None,
            path: vec![],
            app_dirs: vec![],
            install_dirs: vec![],
            desktop_dirs: vec![],
            browser_dirs: vec![],
            shell: None,
            zdotdir: None,
            versions: false,
            hook_stamps: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn opencode_preview_probes_only_the_selected_tool_and_preserves_provider_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let mut roots = roots(tmp.path());
        roots.path.push(tmp.path().to_owned());
        let cli = tmp.path().join("opencode");
        let config = tmp.path().join(".config/opencode/opencode.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let provider =
            r#"{"providers":{"local":{"settings":{"baseURL":"http://localhost:1234"}}}}"#;
        std::fs::write(&config, provider).unwrap();
        for (version, install, note) in [
            ("1.9.0", false, "older than tested"),
            ("2.6.1", true, "older than tested"),
            ("2.9.0", true, "newer than tested"),
            ("3.0.0", false, "newer than tested"),
        ] {
            std::fs::write(&cli, format!("#!/bin/sh\necho 'opencode v{version}'\n")).unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
            let plan = prepare_install(&roots, &["opencode".into()], Path::new("/bin/agentdocker"))
                .unwrap();
            assert!(
                plan.notes
                    .iter()
                    .any(|n| n.contains(note) && n.contains(version)),
                "{:?}",
                plan.notes
            );
            assert_eq!(plan.changes.iter().any(|c| c.channel == "plugin"), install);
            let change = plan.changes.iter().find(|c| c.path == config).unwrap();
            let value: Value = serde_json::from_str(change.after.as_deref().unwrap()).unwrap();
            assert_eq!(
                value["providers"],
                serde_json::from_str::<Value>(provider).unwrap()["providers"]
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), provider);
        }
    }

    /// Docker Agent's setup is one reviewable change to the agent file
    /// named with `--agent`: planned with the rest of the file untouched,
    /// applied, undone to the byte, and taken out by a removal of its own;
    /// without the file it is a note, and the file is Docker Agent's alone.
    #[test]
    fn docker_agent_setup_edits_the_named_agent_file_and_undoes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let yaml = tmp.path().join("team.yaml");
        let before = "# the team\nagents:\n  root:\n    model: openai/gpt-5-mini\n    toolsets:\n      - type: filesystem\n  writer:\n    model: openai/gpt-5-mini\n";
        std::fs::write(&yaml, before).unwrap();
        let executable = tmp.path().join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let names = vec!["docker-agent".to_owned()];

        let without = prepare(&roots, &names, &executable, false).unwrap();
        assert!(without.changes.is_empty());
        assert!(
            without
                .notes
                .iter()
                .any(|note| note.contains("--agent <file>")),
            "{:?}",
            without.notes
        );
        assert!(prepare_for(&roots, &[], &executable, false, Some(&yaml), None).is_err());
        assert!(
            prepare_for(
                &roots,
                &["codex".into()],
                &executable,
                false,
                Some(&yaml),
                None
            )
            .is_err()
        );

        let mut plan = prepare_for(&roots, &names, &executable, false, Some(&yaml), None).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].channel, "mcp");
        assert_eq!(plan.changes[0].runtime, "docker-agent");
        assert_eq!(plan.changes[0].path, yaml);
        let after = plan.changes[0].after.clone().unwrap();
        assert_eq!(
            after,
            format!(
                "# the team\nagents:\n  root:\n    model: openai/gpt-5-mini\n    toolsets:\n      - type: filesystem\n      - type: mcp\n        command: \"{}\"\n        args: [\"mcp\", \"--runtime\", \"docker-agent\"]\n  writer:\n    model: openai/gpt-5-mini\n",
                executable.display()
            )
        );
        assert!(
            !plan.view().to_string().contains("gpt-5-mini"),
            "snapshots stay private"
        );
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), after);
        let again = prepare_for(&roots, &names, &executable, false, Some(&yaml), None).unwrap();
        assert!(again.changes.is_empty());
        assert!(
            again
                .notes
                .iter()
                .any(|note| note.contains("already lists the toolset"))
        );
        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), before);

        // A removal of its own takes out exactly what setup added.
        let mut fresh = prepare_for(&roots, &names, &executable, false, Some(&yaml), None).unwrap();
        save(&directory, &fresh).unwrap();
        apply(&directory, &mut fresh, false).unwrap();
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), after);
        let mut removal =
            prepare_remove_for(&roots, &names, Some(&yaml), None, &History::default()).unwrap();
        assert_eq!(removal.changes.len(), 1);
        assert!(removal.changes[0].removal);
        assert_eq!(removal.changes[0].after.as_deref(), Some(before));
        save(&directory, &removal).unwrap();
        apply(&directory, &mut removal, false).unwrap();
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), before);
        apply(&directory, &mut removal, true).unwrap();
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), after);
        let nothing = prepare_remove(&roots, &names).unwrap();
        assert!(nothing.changes.is_empty());
        assert!(
            nothing
                .notes
                .iter()
                .any(|note| note.contains("--agent <file>"))
        );

        // A missing file is refused before anything is planned, for a
        // removal too, and one that lists nothing of ours says so.
        let missing = tmp.path().join("none.yaml");
        assert!(prepare_for(&roots, &names, &executable, false, Some(&missing), None).is_err());
        let error = prepare_remove_for(&roots, &names, Some(&missing), None, &History::default())
            .unwrap_err();
        assert!(format!("{error:#}").contains("no agent file"), "{error:#}");
        let plain = tmp.path().join("plain.yaml");
        std::fs::write(&plain, before).unwrap();
        let untouched =
            prepare_remove_for(&roots, &names, Some(&plain), None, &History::default()).unwrap();
        assert!(untouched.changes.is_empty());
        assert!(
            untouched
                .notes
                .iter()
                .any(|note| note.contains("lists no AgentDocker toolset")),
            "{:?}",
            untouched.notes
        );
        // A relative path is saved absolute, so apply and undo find it
        // from any directory.
        let relative = agent_file(Path::new("team.yaml")).unwrap();
        assert!(relative.is_absolute() && relative.ends_with("team.yaml"));
        assert_eq!(agent_file(&yaml).unwrap(), yaml);
    }

    /// A removal takes out only AgentDocker's own wiring, across the tools
    /// that carry it, with nothing else in those files touched, deletes an
    /// installed skill still as installed, and an undo puts every file back
    /// to the byte.
    #[test]
    fn removal_takes_out_only_our_wiring_and_undo_puts_it_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut roots = roots(tmp.path());
        roots.shell = Some("/bin/zsh".into());
        let home = tmp.path();
        let write = |relative: &str, text: &str| {
            let path = home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        };
        let settings = write(
            ".claude/settings.json",
            &serde_json::to_string_pretty(&json!({
                "model": "opus",
                "hooks": {"Stop": [{"hooks": [
                    {"type": "command", "command": "/x/agentdocker hook claude-code"},
                    {"type": "command", "command": "say done"}
                ]}]}
            }))
            .unwrap(),
        );
        let codex = write(
            ".codex/config.toml",
            "model = \"m\"\n\n[mcp_servers.agentdocker]\ncommand = \"/x/agentdocker\"\nargs = [\"mcp\", \"--runtime\", \"codex\"]\n",
        );
        let cursor = write(
            ".cursor/mcp.json",
            &serde_json::to_string_pretty(&json!({"mcpServers": {
                "agentdocker": {"command": "/x/agentdocker", "args": ["mcp", "--runtime", "cursor"]},
                "other": {"command": "npx", "args": ["other"]}
            }}))
            .unwrap(),
        );
        let skill = crate::skill::path("claude-code", &roots).unwrap();
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, crate::skill::installed_document()).unwrap();
        let zshrc = write(
            ".zshrc",
            &runtimes::shell::with_block(Some("export A=1\n"), "zsh"),
        );
        let files = [&settings, &codex, &cursor, &skill, &zshrc];
        let originals: Vec<String> = files
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();

        let plan = prepare_remove(&roots, &[]).unwrap();
        let channels: std::collections::BTreeSet<(String, String)> = plan
            .changes
            .iter()
            .map(|c| (c.runtime.clone(), c.channel.clone()))
            .collect();
        for expected in [
            ("claude-code", "hooks"),
            ("claude-code", "skill"),
            ("claude-code", "shell"),
            ("codex", "mcp"),
            ("cursor", "mcp"),
        ] {
            assert!(
                channels.contains(&(expected.0.to_owned(), expected.1.to_owned())),
                "{expected:?} in {channels:?}"
            );
        }
        let directory = directory(home).unwrap();
        save(&directory, &plan).unwrap();
        // Applied and undone from the saved receipt, as `--apply <id>` and
        // `--undo <id>` do.
        let mut plan = load(&directory, &plan.id).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        let settings_now: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            settings_now,
            json!({"model": "opus", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}})
        );
        assert_eq!(std::fs::read_to_string(&codex).unwrap(), "model = \"m\"\n");
        let cursor_now: Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor).unwrap()).unwrap();
        assert_eq!(
            cursor_now,
            json!({"mcpServers": {"other": {"command": "npx", "args": ["other"]}}})
        );
        assert!(!skill.exists(), "the installed skill goes");
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), "export A=1\n");

        let mut plan = load(&directory, &plan.id).unwrap();
        apply(&directory, &mut plan, true).unwrap();
        for (path, original) in files.iter().zip(&originals) {
            assert_eq!(
                &std::fs::read_to_string(path).unwrap(),
                original,
                "{} put back",
                path.display()
            );
        }
    }

    /// A format 1 receipt, from before removals, never deletes: one that
    /// says it would is refused, as a format 2 one that deletes outside a
    /// removal is.
    #[test]
    fn a_receipt_deletes_only_as_a_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let prepared = plan(tmp.path(), &["claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &prepared).unwrap();
        assert!(load(&directory, &prepared.id).is_ok());
        let path = receipt(&directory, &prepared.id).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (format, removal) in [(1, false), (1, true), (2, false)] {
            let mut damaged = saved.clone();
            damaged["format"] = json!(format);
            damaged["changes"][0]["after"] = Value::Null;
            if removal {
                damaged["changes"][0]["removal"] = json!(true);
            }
            std::fs::write(&path, damaged.to_string()).unwrap();
            assert!(
                load(&directory, &prepared.id).is_err(),
                "format {format}, removal {removal}"
            );
        }
    }

    fn claude_entry(home: &Path, entry: &Value) -> PathBuf {
        let path = home.join(".claude.json");
        std::fs::write(
            &path,
            json!({"numStartups": 3, "mcpServers": {"agentdocker": entry, "other": {"type": "stdio", "command": "npx", "args": [], "env": {}}}}).to_string(),
        )
        .unwrap();
        path
    }

    fn claude_servers(path: &Path) -> Value {
        serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap()["mcpServers"]
            .clone()
    }

    /// Claude Code's entry is taken out through `claude mcp remove`, and an
    /// undo from the saved receipt puts back exactly the entry it found,
    /// with an environment or without one.
    #[test]
    fn removal_through_claude_puts_back_the_entry_it_found() {
        for env in [json!({}), json!({"RUST_LOG": "debug", "MODE": "a=b"})] {
            let tmp = tempfile::tempdir().unwrap();
            let (roots, _) = fake_claude(tmp.path());
            writing_claude(tmp.path());
            let entry = json!({"type": "stdio", "command": "/x/agentdocker",
                "args": ["mcp", "--runtime", "claude-code"], "env": env});
            let config = claude_entry(tmp.path(), &entry);
            let plan = prepare_remove(&roots, &["claude-code".into()]).unwrap();
            assert_eq!(plan.delegated.len(), 1, "{:?}", plan.notes);
            let directory = directory(&tmp.path().join("state")).unwrap();
            save(&directory, &plan).unwrap();

            let mut plan = load(&directory, &plan.id).unwrap();
            apply(&directory, &mut plan, false).unwrap();
            let servers = claude_servers(&config);
            assert!(servers.get("agentdocker").is_none() && servers.get("other").is_some());

            let mut plan = load(&directory, &plan.id).unwrap();
            apply(&directory, &mut plan, true).unwrap();
            assert_eq!(claude_servers(&config)["agentdocker"], entry);
        }
    }

    /// An entry `claude mcp add` would not write back as it is (no type, no
    /// environment, a setting of its own) is left for the person to remove.
    #[test]
    fn removal_through_claude_leaves_an_entry_it_cannot_put_back() {
        for entry in [
            json!({"command": "/x/agentdocker", "args": ["mcp", "--runtime", "claude-code"]}),
            json!({"type": "stdio", "command": "/x/agentdocker", "args": ["mcp", "--runtime", "claude-code"]}),
            json!({"command": "/x/agentdocker", "args": ["mcp", "--runtime", "claude-code"], "env": {}}),
            json!({"type": "stdio", "command": "/x/agentdocker", "args": ["mcp", "--runtime", "claude-code"], "env": {}, "timeout": 5}),
            json!({"type": "stdio", "command": "/x/agentdocker", "args": ["mcp", "--runtime", "claude-code"], "env": {"N": 1}}),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (roots, _) = fake_claude(tmp.path());
            claude_entry(tmp.path(), &entry);
            let plan = prepare_remove(&roots, &["claude-code".into()]).unwrap();
            assert!(plan.delegated.is_empty(), "{entry}");
            assert!(
                plan.kept
                    .iter()
                    .any(|note| note.contains("claude mcp remove --scope user agentdocker")),
                "{entry}: {:?}",
                plan.kept
            );
        }
    }

    /// An environment value the removal saved, which may be a secret, is
    /// never shown: not in the plan, not in a failed restore's error, not
    /// in what the provider printed.
    #[test]
    fn a_saved_environment_value_is_never_shown() {
        let secret = "synthetic-secret-1a2b3c";
        let tmp = tempfile::tempdir().unwrap();
        let (roots, claude) = fake_claude(tmp.path());
        writing_claude(tmp.path());
        // A short value given first, which also occurs inside the secret,
        // cannot break the secret up before it is hidden.
        let entry = json!({"type": "stdio", "command": "/x/agentdocker",
            "args": ["mcp", "--runtime", "claude-code"],
            "env": {"A_FLAG": "1", "API_TOKEN": secret, "Z_FLAG": "c"}});
        claude_entry(tmp.path(), &entry);
        let mut plan = prepare_remove(&roots, &["claude-code".into()]).unwrap();
        assert!(!plan.view().to_string().contains(secret));
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        // A `claude` that repeats its arguments and fails.
        std::fs::write(&claude, "#!/bin/sh\necho \"$@\"\nexit 1\n").unwrap();
        let error = apply(&directory, &mut plan, true).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("API_TOKEN=…"), "{error}");
        for part in ["synthetic", "secret-", "a2b3"] {
            assert!(!error.contains(part), "{part}: {error}");
        }
        assert_eq!(
            masked(
                "A_FLAG=1 API_TOKEN=synthetic-secret-1a2b3c ok",
                &plan.delegated[0].remove
            ),
            "A_FLAG=… API_TOKEN=… ok"
        );
        // A value with space around it, at either end of what was printed,
        // printed with that space or without it.
        let spaced = [
            "--env".to_owned(),
            "API_TOKEN= synthetic-secret\n".to_owned(),
        ];
        for output in [
            "API_TOKEN= synthetic-secret\n",
            "API_TOKEN=synthetic-secret",
            " synthetic-secret\n failed",
            "synthetic-secret failed",
        ] {
            let shown = masked(output, &spaced);
            assert!(!shown.contains("synthetic"), "{output:?} → {shown:?}");
        }
        assert!(!plan.view().to_string().contains(secret));
    }

    /// A skill the person edited, and an entry under our name that runs
    /// something else, are left where they are and said so.
    #[test]
    fn removal_leaves_what_is_not_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let skill = crate::skill::path("claude-code", &roots).unwrap();
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "my own notes about agentdocker\n").unwrap();
        let cursor = tmp.path().join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(
            &cursor,
            r#"{"mcpServers": {"agentdocker": {"command": "npx", "args": ["something-else"]}}}"#,
        )
        .unwrap();
        let plan = prepare_remove(&roots, &["claude-code".into(), "cursor".into()]).unwrap();
        assert!(plan.changes.is_empty(), "{:?}", plan.view());
        assert!(
            plan.kept.iter().any(|note| note.contains("edited")),
            "{:?}",
            plan.kept
        );
        // What is kept is said with the notes too, where a plan is read.
        assert!(plan.view()["notes"].to_string().contains("edited"));
    }

    #[test]
    fn ordinary_claude_setup_does_not_silently_omit_a_missing_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let names = vec!["claude-code".into()];
        let executable = tmp.path().join("agentdocker");
        let error = prepare_install(&roots, &names, &executable).unwrap_err();
        assert!(error.to_string().contains("CLI is needed to register MCP"));
        assert!(!roots.home.join(".claude/settings.json").exists());
        let preview = prepare(&roots, &names, &executable, false).unwrap();
        assert!(
            !preview.changes.is_empty(),
            "explicit hooks preview remains available"
        );
        assert!(preview.delegated.is_empty());
    }

    /// Hooks an earlier version installed are outdated: the plan says so,
    /// naming what it adds, and adds exactly those events, leaving the rest
    /// of the file as it was.
    #[test]
    fn setup_calls_an_earlier_versions_hooks_outdated_and_adds_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let names = vec!["claude-code".into()];
        let executable = tmp.path().join("agentdocker");
        let command = runtimes::claude_hook_command(&executable).unwrap();
        let added = [
            "PermissionRequest",
            "SubagentStart",
            "SubagentStop",
            "CwdChanged",
        ];
        let mut events = serde_json::Map::new();
        for (event, matcher) in agentdocker_core::runtime::CLAUDE_CODE_HOOKS {
            if added.contains(event) {
                continue;
            }
            let mut entry = json!({"hooks": [{"type": "command", "command": command}]});
            if let Some(matcher) = matcher {
                entry["matcher"] = json!(matcher);
            }
            events.insert((*event).to_owned(), json!([entry]));
        }
        let settings = roots.home.join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, json!({"hooks": events}).to_string()).unwrap();
        let plan = prepare(&roots, &names, &executable, false).unwrap();
        assert!(
            plan.notes.iter().any(|note| note
                == "Claude Code: hooks outdated, installed by an earlier version without \
                    PermissionRequest, SubagentStart, SubagentStop, CwdChanged; this plan adds them"),
            "{:?}",
            plan.notes
        );
        let change = plan
            .changes
            .iter()
            .find(|change| change.channel == "hooks")
            .unwrap();
        let after: Value = serde_json::from_str(change.after.as_deref().unwrap()).unwrap();
        for event in added {
            assert_eq!(after["hooks"][event][0]["hooks"][0]["command"], command);
            assert_eq!(after["hooks"][event][0]["hooks"][0]["async"], true);
        }
        assert_eq!(after["hooks"]["Stop"], json!(events["Stop"]));
    }

    /// Turn the stub `claude` into one that writes what the real
    /// `claude mcp add|remove` writes, so an apply and an undo can be
    /// run end to end without Claude Code on the machine.
    fn writing_claude(home: &Path) {
        let script = home.join("bin/claude");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
profile = os.environ.get("CLAUDE_CONFIG_DIR")
path = (Path(profile) if profile else Path(__file__).resolve().parents[1]) / ".claude.json"
args = sys.argv[1:]
if len(args) < 2:
    sys.exit(0)
value = json.loads(path.read_text()) if path.exists() else {}
servers = value.setdefault("mcpServers", {})
if args[1] == "add":
    if "agentdocker" in servers:
        sys.exit(1)
    split = args.index("--")
    env = dict(args[i + 1].split("=", 1) for i in range(split) if args[i] == "--env")
    servers["agentdocker"] = {"type": "stdio", "command": args[split + 1],
                              "args": args[split + 2:], "env": env}
elif args[1] == "remove":
    servers.pop("agentdocker", None)
path.write_text(json.dumps(value))
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn delegated_target_contention_blocks_apply_and_undo_before_any_writes() {
        for undo in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (roots, _) = fake_claude(tmp.path());
            writing_claude(tmp.path());
            let executable = tmp.path().join("bin/agentdocker");
            let mut plan = prepare(&roots, &["claude-code".into()], &executable, false).unwrap();
            let directory = directory(&tmp.path().join("separate-agentdocker-state")).unwrap();
            save(&directory, &plan).unwrap();
            if undo {
                apply(&directory, &mut plan, false).unwrap();
            }
            let receipt_path = receipt(&directory, &plan.id).unwrap();
            let receipt_before = std::fs::read(&receipt_path).unwrap();
            let plan_before = serde_json::to_value(&plan).unwrap();
            let files_before: Vec<_> = plan
                .changes
                .iter()
                .map(|change| read_config(&change.path).unwrap())
                .collect();
            let provider_before = read_config(&plan.delegated[0].path).unwrap();
            // This lock is independent of the saved plan/daemon directory.
            let _other_writer =
                super::super::mutation::Guard::acquire([plan.delegated[0].path.clone()]).unwrap();
            let error = apply(&directory, &mut plan, undo).unwrap_err();
            assert!(super::super::mutation::is_contended(&error), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("another AgentDocker setup operation")
            );
            stamp_apply_failure(&directory, &mut plan, undo, &error);
            assert_eq!(serde_json::to_value(&plan).unwrap(), plan_before);
            assert_eq!(std::fs::read(&receipt_path).unwrap(), receipt_before);
            assert_eq!(
                read_config(&plan.delegated[0].path).unwrap(),
                provider_before
            );
            for (change, before) in plan.changes.iter().zip(files_before) {
                assert_eq!(read_config(&change.path).unwrap(), before);
            }
        }
    }

    /// A `claude` on the injected PATH, so the planner has something to
    /// delegate to without a real Claude Code on the machine.
    fn fake_claude(home: &Path) -> (Roots, PathBuf) {
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.join("agentdocker"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(
            bin.join("agentdocker"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let mut roots = roots(home);
        roots.path.push(bin);
        (roots, claude)
    }

    /// Claude Code's MCP registration is delegated to its own CLI, and
    /// `.claude.json` is never one of the files the plan rewrites.
    ///
    /// The window used to report that registration missing — correctly,
    /// `--health` reads the same file the provider does — while the
    /// guided preview it offered beside the fault planned only hooks and
    /// so could never clear it. A screen that names a fault it has no
    /// way to fix is worse than one that names nothing.
    #[test]
    fn claude_code_mcp_is_delegated_to_its_own_cli_and_never_rewrites_claude_json() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, claude) = fake_claude(temp.path());
        let plan = prepare(
            &roots,
            &["claude-code".into()],
            &temp.path().join("bin/agentdocker"),
            false,
        )
        .unwrap();

        assert_eq!(plan.delegated.len(), 1);
        let step = &plan.delegated[0];
        assert_eq!(
            (step.channel.as_str(), &step.path),
            (
                "mcp",
                &std::fs::canonicalize(temp.path())
                    .unwrap()
                    .join(".claude.json")
            )
        );
        let add = step.add.join(" ");
        assert!(add.starts_with(claude.to_str().unwrap()), "{add}");
        assert!(
            add.contains("mcp add --scope user agentdocker --env AGENTDOCKER_SETUP_RECEIPT="),
            "{add}"
        );
        assert!(
            add.ends_with("mcp --runtime claude-code --claude-channel"),
            "{add}"
        );
        assert!(
            step.remove
                .join(" ")
                .ends_with("mcp remove --scope user agentdocker")
        );

        // Whatever else the plan does, it does not write that file.
        assert!(!plan.changes.is_empty(), "the hooks are still planned");
        for change in &plan.changes {
            assert!(matches!(
                change.channel.as_str(),
                "hooks" | "coordination skill"
            ));
            assert_ne!(change.path, step.path);
        }
        // The reader sees it among the changes all the same, which is
        // also what keeps Apply live on a plan whose only step is this.
        let view = plan.view();
        let changes = view["changes"].as_array().unwrap();
        assert_eq!(changes.len(), plan.changes.len() + 1);
        assert!(
            changes.iter().any(|change| change["channel"] == "mcp"
                && change["action"]
                    .as_str()
                    .is_some_and(|action| action.contains("mcp add"))),
            "{changes:?}"
        );
        assert!(view["notes"].to_string().contains("live application state"));
    }

    /// Nothing is delegated when there is nothing to add, and a provider
    /// tool that refuses because the work is already done has not failed.
    #[test]
    fn a_delegated_step_is_skipped_when_wired_and_settles_for_the_state_it_wanted() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, _) = fake_claude(temp.path());
        let registered = temp.path().join(".claude.json");
        std::fs::write(
            &registered,
            r#"{"mcpServers":{"agentdocker":{"command":"/opt/agentdocker","args":["mcp","--runtime","claude-code"]}}}"#,
        )
        .unwrap();
        let plan = prepare(
            &roots,
            &["claude-code".into()],
            &temp.path().join("bin/agentdocker"),
            false,
        )
        .unwrap();
        assert!(plan.delegated.is_empty(), "already wired; nothing to add");

        // `claude mcp add` exits non-zero when the entry is already
        // there. That is not a failure of the apply — the configuration
        // is what the plan asked for — but it is also not this plan's
        // registration, and saying otherwise is how an undo comes to
        // delete somebody else's.
        let refuses = ["/bin/sh", "-c", "exit 1"].map(str::to_owned).to_vec();
        let mut step = Delegated {
            runtime: "claude-code".into(),
            channel: "mcp".into(),
            path: registered.clone(),
            add: refuses.clone(),
            remove: refuses,
            created: false,
            expected: Some(
                json!({"command":"/opt/agentdocker", "args":["mcp","--runtime","claude-code"]}),
            ),
            config_dir: None,
            removal: false,
        };
        // Removing one is a real failure when the entry survives it.
        let error = deregister(&step).unwrap_err().to_string();
        assert!(error.contains("still has an agentdocker entry"), "{error}");
        // And an add that leaves nothing registered is a real failure.
        step.path = temp.path().join("absent.json");
        let error = register(&step).unwrap_err().to_string();
        assert!(error.contains("does not register"), "{error}");
        // An entry that has already gone is what the undo wanted, so
        // there is nothing to fail at — and the provider's tool is not
        // even asked.
        step.path = temp.path().join("gone.json");
        std::fs::write(&step.path, "{}").unwrap();
        deregister(&step).unwrap();
        // But an entry that somebody has since pointed elsewhere is
        // theirs, and is left exactly where it is.
        std::fs::write(
            &step.path,
            r#"{"mcpServers":{"agentdocker":{"command":"/opt/something-else","args":[]}}}"#,
        )
        .unwrap();
        let error = deregister(&step).unwrap_err().to_string();
        assert!(
            error.contains("differs from this plan's exact registration"),
            "{error}"
        );
        assert!(
            std::fs::read_to_string(&step.path)
                .unwrap()
                .contains("something-else"),
            "and it is still there"
        );
    }

    /// An undo takes back only the registration the apply itself made.
    ///
    /// The file steps refuse to overwrite a file that changed under
    /// them; a delegated step has no bytes to compare, so it records
    /// whose registration it is instead. Without that, somebody adding
    /// the same entry between the preview and the apply loses it to the
    /// undo of a plan that never created it.
    #[test]
    fn an_undo_removes_only_what_the_apply_registered() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, _) = fake_claude(temp.path());
        writing_claude(temp.path());
        let directory = directory(&temp.path().join("state")).unwrap();
        let exe = temp.path().join("bin/agentdocker");

        // The ordinary case: we make it, so we may take it back.
        let mut ours = prepare(&roots, &["claude-code".into()], &exe, false).unwrap();
        save(&directory, &ours).unwrap();
        std::fs::write(
            temp.path().join(".claude.json"),
            r#"{"projects":{"keep":"live state"}}"#,
        )
        .unwrap();
        apply(&directory, &mut ours, false).unwrap();
        assert!(ours.delegated[0].created, "the apply made this one");
        assert!(registers_us(&ours.delegated[0]).unwrap());
        apply(&directory, &mut ours, true).unwrap();
        assert!(
            !registers_us(&ours.delegated[0]).unwrap(),
            "and took it back"
        );
        let remaining: Value =
            serde_json::from_str(&read_config(&ours.delegated[0].path).unwrap().unwrap()).unwrap();
        assert_eq!(remaining["projects"]["keep"], "live state");

        // The case that used to lose somebody's work: the registration
        // appears between the preview and the apply.
        let mut theirs = prepare(&roots, &["claude-code".into()], &exe, false).unwrap();
        assert_eq!(theirs.delegated.len(), 1);
        run_step(&theirs.delegated[0], &theirs.delegated[0].add).unwrap();
        assert!(registers_us(&theirs.delegated[0]).unwrap());
        save(&directory, &theirs).unwrap();
        apply(&directory, &mut theirs, false).unwrap();
        assert!(
            !theirs.delegated[0].created,
            "it was there before the apply ran"
        );
        apply(&directory, &mut theirs, true).unwrap();
        assert!(
            registers_us(&theirs.delegated[0]).unwrap(),
            "the undo left a registration this plan never made"
        );
    }

    /// An apply that stops between claiming a registration and making it
    /// still knows the registration may be its own.
    ///
    /// The claim is written to the receipt before the provider's command
    /// runs, in the same order the file steps write their snapshots. The
    /// other order loses a registration to any interruption: the resumed
    /// apply would find the entry already there, read it as somebody
    /// else's, and nothing would ever take it back.
    #[test]
    fn an_interrupted_delegated_add_is_still_this_plan_s_to_undo() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, _) = fake_claude(temp.path());
        writing_claude(temp.path());
        let directory = directory(&temp.path().join("state")).unwrap();
        let exe = temp.path().join("bin/agentdocker");

        let mut plan = prepare(&roots, &["claude-code".into()], &exe, false).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        // Read back from disk rather than from the plan in hand: the
        // claim is only worth anything if it survived the write.
        let saved = load(&directory, &plan.id).unwrap();
        assert!(saved.delegated[0].created, "the receipt kept the claim");

        // The interruption itself: a receipt that claimed the
        // registration and stopped before the command could make it.
        let mut interrupted = load(&directory, &plan.id).unwrap();
        interrupted.phase = Phase::Applying;
        std::fs::write(temp.path().join(".claude.json"), "{}").unwrap();
        save(&directory, &interrupted).unwrap();
        apply(&directory, &mut interrupted, true).unwrap();
        assert_eq!(interrupted.phase, Phase::Undone);
        assert!(!interrupted.delegated[0].created);
    }

    #[test]
    fn delegated_undo_preserves_changed_entries_before_touching_hooks() {
        for field in ["command", "args", "env", "type", "disabled"] {
            let temp = tempfile::tempdir().unwrap();
            let (roots, _) = fake_claude(temp.path());
            writing_claude(temp.path());
            let directory = directory(&temp.path().join("state")).unwrap();
            let mut plan = prepare(
                &roots,
                &["claude-code".into()],
                &temp.path().join("bin/agentdocker"),
                false,
            )
            .unwrap();
            save(&directory, &plan).unwrap();
            apply(&directory, &mut plan, false).unwrap();
            let hooks = read_config(&plan.changes[0].path).unwrap();
            let mut entry = present(&plan.delegated[0]).unwrap().unwrap();
            entry[field] = match field {
                "command" => json!("/another/agentdocker"),
                "args" => json!(["mcp"]),
                "env" => json!({"AGENTDOCKER_SOCKET": "/another/socket"}),
                "type" => json!("http"),
                _ => json!(true),
            };
            let changed =
                json!({"mcpServers":{"agentdocker":entry}, "userState":"preserve"}).to_string();
            std::fs::write(&plan.delegated[0].path, &changed).unwrap();
            assert!(apply(&directory, &mut plan, true).is_err(), "{field}");
            assert_eq!(plan.phase, Phase::Applied);
            assert_eq!(read_config(&plan.changes[0].path).unwrap(), hooks);
            assert_eq!(
                read_config(&plan.delegated[0].path).unwrap().unwrap(),
                changed
            );
        }
    }

    #[test]
    fn invalid_delegated_configuration_fails_preflight_without_file_changes() {
        for raw in [
            "{",
            "[]",
            "null",
            r#"{"mcpServers":null}"#,
            r#"{"mcpServers":[]}"#,
        ] {
            for undo in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let (roots, _) = fake_claude(temp.path());
                writing_claude(temp.path());
                let directory = directory(&temp.path().join("state")).unwrap();
                let mut plan = prepare(
                    &roots,
                    &["claude-code".into()],
                    &temp.path().join("bin/agentdocker"),
                    false,
                )
                .unwrap();
                save(&directory, &plan).unwrap();
                if undo {
                    apply(&directory, &mut plan, false).unwrap();
                }
                let phase = plan.phase;
                let hooks = read_config(&plan.changes[0].path).unwrap();
                std::fs::write(&plan.delegated[0].path, raw).unwrap();
                assert!(
                    apply(&directory, &mut plan, undo).is_err(),
                    "{raw}, undo={undo}"
                );
                assert_eq!(plan.phase, phase);
                assert_eq!(read_config(&plan.changes[0].path).unwrap(), hooks);
                assert_eq!(read_config(&plan.delegated[0].path).unwrap().unwrap(), raw);
            }
        }
    }

    #[test]
    fn interrupted_intent_does_not_own_a_later_registration() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, _) = fake_claude(temp.path());
        writing_claude(temp.path());
        let directory = directory(&temp.path().join("state")).unwrap();
        let mut plan = prepare(
            &roots,
            &["claude-code".into()],
            &temp.path().join("bin/agentdocker"),
            false,
        )
        .unwrap();
        plan.phase = Phase::Applying;
        plan.delegated[0].created = true;
        save(&directory, &plan).unwrap();
        let mut entry = plan.delegated[0].expected.clone().unwrap();
        entry["env"]["AGENTDOCKER_SETUP_RECEIPT"] = json!("another-plan");
        let raw = json!({"mcpServers":{"agentdocker":entry}}).to_string();
        std::fs::write(&plan.delegated[0].path, &raw).unwrap();
        for undo in [false, true] {
            let mut recovered = load(&directory, &plan.id).unwrap();
            assert!(apply(&directory, &mut recovered, undo).is_err());
            assert!(!plan.changes[0].path.exists());
            assert_eq!(read_config(&plan.delegated[0].path).unwrap().unwrap(), raw);
        }
    }

    #[test]
    fn legacy_receipts_cannot_remove_an_entry_without_ownership_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let (roots, _) = fake_claude(temp.path());
        writing_claude(temp.path());
        let directory = directory(&temp.path().join("state")).unwrap();
        let mut plan = prepare(
            &roots,
            &["claude-code".into()],
            &temp.path().join("bin/agentdocker"),
            false,
        )
        .unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        let hooks = read_config(&plan.changes[0].path).unwrap();
        let entry = present(&plan.delegated[0]).unwrap();
        // Exercise deserialization of an actual older receipt shape.
        let mut legacy = serde_json::to_value(&plan).unwrap();
        legacy["delegated"][0]
            .as_object_mut()
            .unwrap()
            .remove("expected");
        let mut legacy: Plan = serde_json::from_value(legacy).unwrap();
        assert!(apply(&directory, &mut legacy, true).is_err());
        assert_eq!(read_config(&plan.changes[0].path).unwrap(), hooks);
        assert_eq!(present(&plan.delegated[0]).unwrap(), entry);
    }

    #[test]
    fn delegated_commands_require_exact_add_and_absent_remove_postconditions() {
        for after in [
            r#"{"mcpServers":{"agentdocker":{"command":"foreign"}}}"#,
            "{",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (roots, claude) = fake_claude(temp.path());
            let plan = prepare(
                &roots,
                &["claude-code".into()],
                &temp.path().join("bin/agentdocker"),
                false,
            )
            .unwrap();
            let step = &plan.delegated[0];
            std::fs::write(
                &step.path,
                json!({"mcpServers":{"agentdocker":step.expected}}).to_string(),
            )
            .unwrap();
            // Simulate a provider command that exits successfully but leaves
            // a replacement or malformed state. It must not complete undo.
            std::fs::write(&claude, format!("#!/usr/bin/env python3\nfrom pathlib import Path\nPath(__file__).resolve().parents[1].joinpath('.claude.json').write_bytes({:?}.encode())\n", after)).unwrap();
            assert!(deregister(step).is_err());
            assert_eq!(read_config(&step.path).unwrap().unwrap(), after);
            std::fs::remove_file(&step.path).unwrap();
            assert!(register(step).is_err());
            assert_eq!(read_config(&step.path).unwrap().unwrap(), after);
        }
    }

    #[test]
    fn claude_profile_is_consistent_and_pinned_through_saved_apply_and_undo() {
        let temp = tempfile::tempdir().unwrap();
        let (mut roots, _) = fake_claude(temp.path());
        writing_claude(temp.path());
        let profile = temp.path().join("alternate-profile");
        std::fs::create_dir(&profile).unwrap();
        roots.claude_config_dir = Some(profile.clone());
        // Default-profile corruption must not affect the selected profile.
        let default = temp.path().join(".claude.json");
        std::fs::write(&default, "leave this default profile untouched").unwrap();
        let directory = directory(&temp.path().join("state")).unwrap();
        let mut plan = prepare(
            &roots,
            &["claude-code".into()],
            &temp.path().join("bin/agentdocker"),
            false,
        )
        .unwrap();
        assert!(
            plan.changes
                .iter()
                .all(|change| change.path.starts_with(&profile))
        );
        assert_eq!(
            plan.delegated[0].config_dir,
            Some(project::canonical(&profile))
        );
        save(&directory, &plan).unwrap();
        plan = load(&directory, &plan.id).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        let spec = agentdocker_core::runtime::spec("claude-code").unwrap();
        let inventory = runtimes::inspect(spec, &roots, "agentdocker").unwrap();
        assert_eq!(inventory.config_dir, Some(profile.clone()));
        assert_eq!(inventory.mcp, Wiring::Wired);
        assert_eq!(inventory.hooks, Wiring::Wired);
        let health = runtimes::health::inspect(spec, &roots, "agentdocker");
        assert!(health.iter().all(|check| {
            check
                .configuration
                .as_ref()
                .is_some_and(|path| path.starts_with(&profile))
        }));
        assert!(
            health
                .iter()
                .all(|check| check.status == runtimes::health::Status::ExecutableAvailable)
        );
        apply(&directory, &mut plan, true).unwrap();
        assert!(present(&plan.delegated[0]).unwrap().is_none());
        assert!(!profile.join("settings.json").exists());
        assert_eq!(
            std::fs::read_to_string(default).unwrap(),
            "leave this default profile untouched"
        );
    }

    #[test]
    fn explicit_setup_is_not_blocked_by_an_unrelated_invalid_desktop_entry() {
        let temp = tempfile::tempdir().unwrap();
        let mut roots = roots(temp.path());
        let applications = temp.path().join("applications");
        std::fs::create_dir(&applications).unwrap();
        std::fs::write(applications.join("code.desktop"), "invalid launcher").unwrap();
        roots.desktop_dirs.push(applications);
        assert!(selected_inventory(&roots, &[]).is_err());
        let plan = prepare(
            &roots,
            &["codex".into()],
            &std::env::current_exe().unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(plan.changes.len(), 3);
        assert_eq!(plan.changes[0].runtime, "codex");
        assert!(selected_inventory(&roots, &["unknown-provider".into()]).is_err());
    }

    fn plan(root: &Path, names: &[&str]) -> Plan {
        prepare(
            &roots(root),
            &names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>(),
            &std::env::current_exe().unwrap(),
            false,
        )
        .unwrap()
    }

    fn old_codex(root: &Path) -> PathBuf {
        let path = root.join(".codex/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "# preserve this comment\nfixture_secret = 'PRIVATE-FIXTURE-ONLY'\n",
        )
        .unwrap();
        path
    }

    /// Setting up the Antigravity CLI is two changes under its shared
    /// configuration folder: its MCP entry, in a file the CLI may have
    /// left empty, and AgentDocker's one named hook, beside whatever else
    /// the hooks file names. Written, the inventory reads both as wired
    /// and a second plan changes nothing; removal takes both out and
    /// leaves the rest as it was.
    #[cfg(unix)]
    #[test]
    fn antigravity_setup_writes_its_mcp_entry_and_one_named_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let executable = tmp.path().join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = tmp.path().join(".gemini/config");
        std::fs::create_dir_all(&config).unwrap();
        let (mcp, hooks) = (config.join("mcp_config.json"), config.join("hooks.json"));
        std::fs::write(&mcp, "").unwrap();
        let theirs = json!({"lint": {"Stop": [{"type": "command", "command": "./lint.sh"}]}});
        std::fs::write(&hooks, theirs.to_string()).unwrap();
        let names = vec!["antigravity".to_owned()];
        let spec = agentdocker_core::runtime::spec("antigravity").unwrap();

        let plan = prepare(&roots, &names, &executable, false).unwrap();
        let mut channels: Vec<_> = plan
            .changes
            .iter()
            .map(|change| (change.channel.as_str(), change.path.clone()))
            .collect();
        channels.sort();
        assert_eq!(
            channels,
            vec![("hooks", hooks.clone()), ("mcp", mcp.clone())]
        );
        let agy_note = plan
            .notes
            .iter()
            .find(|note| note.contains("every Antigravity surface"))
            .unwrap_or_else(|| panic!("missing Antigravity setup note: {:?}", plan.notes));
        assert!(
            agy_note.contains("live terminal channel")
                && agy_note.contains("turn-end standby as the fallback")
                && agy_note.contains("unless `agentdocker standby` is armed for it"),
            "Antigravity setup note must describe live terminal wake and plain-session standby: {agy_note}"
        );
        assert!(
            !agy_note.contains("An idle session is not woken"),
            "Antigravity setup note must not claim idle sessions are never woken: {agy_note}"
        );
        for change in &plan.changes {
            std::fs::write(&change.path, change.after.as_deref().unwrap()).unwrap();
        }
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&mcp).unwrap()).unwrap();
        assert_eq!(
            written["mcpServers"]["agentdocker"]["args"],
            json!(["mcp", "--runtime", "antigravity"])
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks).unwrap()).unwrap();
        assert_eq!(written["lint"], theirs["lint"], "left as it was");
        let command = written["agentdocker"]["Stop"][0]["command"]
            .as_str()
            .unwrap();
        assert!(command.ends_with(" hook antigravity || true"), "{command}");
        assert_eq!(
            runtimes::hooks_wiring(spec, tmp.path(), "agentdocker"),
            Wiring::Wired
        );
        assert_eq!(
            runtimes::mcp_wiring(spec, &roots, "agentdocker"),
            Wiring::Wired
        );

        let again = prepare(&roots, &names, &executable, false).unwrap();
        assert!(again.changes.is_empty(), "{:?}", again.changes);

        let removal = prepare_remove_for(&roots, &names, None, None, &History::default()).unwrap();
        assert_eq!(removal.changes.len(), 2, "{:?}", removal.changes);
        for change in &removal.changes {
            assert!(change.removal);
            std::fs::write(&change.path, change.after.as_deref().unwrap()).unwrap();
        }
        let left: Value = serde_json::from_str(&std::fs::read_to_string(&hooks).unwrap()).unwrap();
        assert_eq!(left, theirs);
        let left: Value = serde_json::from_str(&std::fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(left["mcpServers"].get("agentdocker").is_none());
        assert_eq!(
            runtimes::hooks_wiring(spec, tmp.path(), "agentdocker"),
            Wiring::Missing
        );
        let nothing = prepare_remove_for(&roots, &names, None, None, &History::default()).unwrap();
        assert!(nothing.changes.is_empty());
    }

    /// Setup leaves Codex's hooks byte for byte as they are once they are
    /// current, so the trust the person gave them stands; when it must
    /// change one of ours it says that hook needs trusting again.
    #[test]
    fn codex_hooks_keep_their_trust_unless_setup_must_change_one() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        // Named as installed, so setup knows the hooks it wrote for its own.
        let executable = tmp.path().join("agentdocker");
        let hooks = tmp.path().join(".codex/hooks.json");
        let mut first = plan(tmp.path(), &["codex"]);
        first.changes.clear();
        first.notes.clear();
        prepare_codex_activity(&mut first, &roots, &executable).unwrap();
        let written = first
            .changes
            .iter()
            .find(|change| change.channel == "activity hooks")
            .and_then(|change| change.after.clone())
            .expect("first setup writes the hooks");
        std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        std::fs::write(&hooks, &written).unwrap();

        let mut again = plan(tmp.path(), &["codex"]);
        again.changes.clear();
        again.notes.clear();
        prepare_codex_activity(&mut again, &roots, &executable).unwrap();
        assert!(again.changes.is_empty(), "{:?}", again.changes);
        assert!(
            !again
                .notes
                .iter()
                .any(|note| note.contains("trust") && note.contains("again"))
        );
        assert_eq!(std::fs::read_to_string(&hooks).unwrap(), written);

        // One of ours that this version must change: its timeout.
        let mut value: Value = serde_json::from_str(&written).unwrap();
        value["hooks"]["Interrupt"][0]["hooks"][0]["timeout"] = json!(10);
        std::fs::write(&hooks, value.to_string()).unwrap();
        let mut changed = plan(tmp.path(), &["codex"]);
        changed.changes.clear();
        changed.notes.clear();
        prepare_codex_activity(&mut changed, &roots, &executable).unwrap();
        assert!(
            changed.notes.iter().any(|note| note
                == "Codex: this plan changes 1 AgentDocker hook you may have trusted; Codex runs it only once you trust it again in /hooks"),
            "{:?}",
            changed.notes
        );
    }

    #[test]
    fn codex_activity_setup_respects_override_and_undo_preserves_other_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let mut roots = roots(tmp.path());
        let alternate = tmp.path().join("codex-profile");
        std::fs::create_dir(&alternate).unwrap();
        roots.codex_home = Some(alternate.clone());
        let hooks = alternate.join("hooks.json");
        let original = "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"my-check\"}]}]}}\n";
        std::fs::write(&hooks, original).unwrap();
        // The nextest executable has a hash suffix; installed adapters are
        // recognized by their actual `agentdocker` executable name.
        let executable = tmp.path().join("agentdocker");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &executable).unwrap();
        let mut plan = prepare(&roots, &["codex".into()], &executable, false).unwrap();
        assert_eq!(plan.changes.len(), 3);
        assert!(
            plan.changes
                .iter()
                .all(|change| change.path.starts_with(&alternate))
        );
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert!(
            std::fs::read_to_string(&hooks)
                .unwrap()
                .contains("my-check")
        );
        assert!(
            prepare(&roots, &["codex".into()], &executable, false)
                .unwrap()
                .changes
                .is_empty()
        );
        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(std::fs::read_to_string(&hooks).unwrap(), original);
        assert!(!alternate.join("config.toml").exists());
        assert!(!tmp.path().join(".codex").exists());
    }

    #[test]
    fn skill_setup_is_previewed_profile_scoped_undoable_and_preserves_user_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut roots = roots(tmp.path());
        roots.codex_home = Some(tmp.path().join("codex-profile"));
        roots.claude_config_dir = Some(tmp.path().join("claude-profile"));
        let executable = tmp.path().join("agentdocker");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &executable).unwrap();
        let names = vec!["codex".into(), "claude-code".into(), "gemini-cli".into()];
        let mut plan = prepare(&roots, &names, &executable, false).unwrap();
        let skills: Vec<_> = plan
            .changes
            .iter()
            .filter(|change| change.channel == "coordination skill")
            .map(|change| change.path.clone())
            .collect();
        assert_eq!(skills.len(), 3);
        assert!(skills.iter().all(|path| !path.exists()));
        assert!(skills.contains(&tmp.path().join("codex-profile/skills/agentdocker/SKILL.md")));
        assert!(
            skills.contains(
                &tmp.path()
                    .join("claude-profile/skills/agentdocker/SKILL.md")
            )
        );
        let directory = directory(&tmp.path().join("state")).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        for path in &skills {
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                crate::skill::installed_document()
            );
        }
        assert!(
            prepare(&roots, &names, &executable, false)
                .unwrap()
                .changes
                .is_empty()
        );
        let edited = format!(
            "{}\nUser customization\n",
            crate::skill::installed_document()
        );
        std::fs::write(&skills[0], &edited).unwrap();
        assert!(apply(&directory, &mut plan, true).is_err());
        assert_eq!(std::fs::read_to_string(&skills[0]).unwrap(), edited);
        let fresh = prepare(&roots, &names, &executable, false).unwrap();
        assert!(
            fresh.changes.is_empty(),
            "a fresh plan also preserves the edit"
        );
        assert!(
            fresh
                .notes
                .iter()
                .any(|note| note.contains("existing coordination skill preserved"))
        );
        std::fs::write(&skills[0], crate::skill::installed_document()).unwrap();
        apply(&directory, &mut plan, true).unwrap();
        assert!(skills.iter().all(|path| !path.exists()));
        assert!(!tmp.path().join(".codex").exists());
        assert!(!tmp.path().join(".claude").exists());
    }

    #[test]
    fn replacing_an_unedited_generated_skill_has_an_exact_undo() {
        use sha2::{Digest, Sha256};
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(tmp.path());
        let executable = tmp.path().join("agentdocker");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &executable).unwrap();
        let path = crate::skill::path("codex", &roots).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = "---\nname: agentdocker\ndescription: Previous coordination guidance\n---\nOld guidance.\n";
        let old = format!(
            "{body}<!-- agentdocker-source-sha256: {:x} -->\n",
            Sha256::digest(body.as_bytes())
        );
        std::fs::write(&path, &old).unwrap();
        let mut plan = prepare(&roots, &["codex".into()], &executable, false).unwrap();
        let directory = directory(&tmp.path().join("state")).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            crate::skill::installed_document()
        );
        apply(&directory, &mut plan, true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
        std::fs::write(&path, "My independent skill\n").unwrap();
        let fresh = prepare(&roots, &["codex".into()], &executable, false).unwrap();
        assert!(!fresh.changes.iter().any(|change| change.path == path));
    }

    #[test]
    fn preview_is_read_only_and_public_view_never_contains_configuration_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let before = std::fs::read(&config).unwrap();
        let prepared = plan(tmp.path(), &["codex", "claude-code"]);
        assert_eq!(prepared.changes.len(), 5);
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert!(!tmp.path().join(".claude").exists());
        assert!(!prepared.view().to_string().contains("PRIVATE-FIXTURE-ONLY"));
        assert!(!prepared.view().to_string().contains("fixture_secret"));
        assert!(
            serde_json::to_string(&prepared)
                .unwrap()
                .contains("PRIVATE-FIXTURE-ONLY")
        );
    }

    #[test]
    fn apply_then_undo_restores_bytes_preserves_symlinks_and_private_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let original = std::fs::read(&config).unwrap();
        let real = tmp.path().join("actual-config.toml");
        std::fs::rename(&config, &real).unwrap();
        std::os::unix::fs::symlink(&real, &config).unwrap();
        let mut prepared = plan(tmp.path(), &["codex", "claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &prepared).unwrap();
        apply(&directory, &mut prepared, false).unwrap();
        assert_eq!(prepared.phase, Phase::Applied);
        assert!(config.is_symlink());
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .starts_with(std::str::from_utf8(&original).unwrap())
        );
        assert!(tmp.path().join(".claude/settings.json").exists());
        assert!(tmp.path().join(".codex/hooks.json").exists());
        assert!(
            !tmp.path().join(".claude.json").exists(),
            "guided hooks do not rewrite Claude's mutable application state"
        );
        let receipt = receipt(&directory, &prepared.id).unwrap();
        assert_eq!(
            receipt.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let mut loaded = load(&directory, &prepared.id).unwrap();
        apply(&directory, &mut loaded, true).unwrap();
        assert_eq!(loaded.phase, Phase::Undone);
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(config.is_symlink());
        assert!(!tmp.path().join(".claude/settings.json").exists());
        assert!(!tmp.path().join(".codex/hooks.json").exists());
        assert!(
            !tmp.path().join(".claude").exists(),
            "the folder the plan made for its file goes with the file"
        );
        assert!(
            apply(&directory, &mut loaded, false).is_err(),
            "undone receipts cannot reapply stale snapshots"
        );
    }

    #[test]
    fn changed_second_file_blocks_all_writes_and_undo_preserves_later_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let mut prepared = plan(tmp.path(), &["claude-code", "codex"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        std::fs::write(&config, "user changed config\n").unwrap();
        assert!(apply(&directory, &mut prepared, false).is_err());
        assert!(
            !tmp.path().join(".claude").exists(),
            "preflight of all files precedes any edits"
        );
        std::fs::write(&config, prepared.changes[1].before.as_ref().unwrap()).unwrap();
        apply(&directory, &mut prepared, false).unwrap();
        std::fs::write(&config, "new user changes\n").unwrap();
        assert!(apply(&directory, &mut prepared, true).is_err());
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "new user changes\n"
        );
        assert!(tmp.path().join(".claude/settings.json").exists());
    }

    #[test]
    fn interrupted_apply_and_undo_resume_from_durable_before_after_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let original = std::fs::read(&config).unwrap();
        let mut prepared = plan(tmp.path(), &["codex", "claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        prepared.phase = Phase::Applying;
        save(&directory, &prepared).unwrap();
        let first = &prepared.changes[0];
        super::super::write_config(
            &first.path,
            first.before.as_deref(),
            first.after.as_deref().unwrap(),
        )
        .unwrap();
        let mut resumed = load(&directory, &prepared.id).unwrap();
        apply(&directory, &mut resumed, false).unwrap();
        assert_eq!(resumed.phase, Phase::Applied);
        resumed.phase = Phase::Undoing;
        save(&directory, &resumed).unwrap();
        let first = &resumed.changes[0];
        super::super::write_config(
            &first.path,
            first.after.as_deref(),
            first.before.as_ref().unwrap(),
        )
        .unwrap();
        let mut resumed = load(&directory, &prepared.id).unwrap();
        apply(&directory, &mut resumed, true).unwrap();
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!tmp.path().join(".claude/settings.json").exists());
    }

    #[test]
    fn failed_receipt_write_and_missing_executable_prevent_configuration_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut prepared = plan(tmp.path(), &["claude-code"]);
        let bad_directory = tmp.path().join("not-a-directory");
        std::fs::write(&bad_directory, "obstruction").unwrap();
        assert!(apply(&bad_directory, &mut prepared, false).is_err());
        assert!(!tmp.path().join(".claude").exists());
        prepared.executable = Some(tmp.path().join("removed-agentdocker"));
        let directory = directory(&tmp.path().join("state")).unwrap();
        assert!(apply(&directory, &mut prepared, false).is_err());
        assert!(!tmp.path().join(".claude").exists());
    }

    #[test]
    fn symlink_retargeting_and_receipt_traversal_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let mut prepared = plan(tmp.path(), &["codex"]);
        let alternate = tmp.path().join("alternate.toml");
        std::fs::rename(&config, &alternate).unwrap();
        std::os::unix::fs::symlink(&alternate, &config).unwrap();
        let directory = directory(&tmp.path().join("state")).unwrap();
        assert!(apply(&directory, &mut prepared, false).is_err());
        assert!(receipt(&directory, "../../config").is_err());
        let id = uuid::Uuid::new_v4().to_string();
        std::os::unix::fs::symlink(&alternate, receipt(&directory, &id).unwrap()).unwrap();
        assert!(load(&directory, &id).is_err());
    }

    #[test]
    fn damaged_receipts_do_not_hide_healthy_saved_plans() {
        let tmp = tempfile::tempdir().unwrap();
        let prepared = plan(tmp.path(), &["claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &prepared).unwrap();
        let malformed = receipt(&directory, &uuid::Uuid::new_v4().to_string()).unwrap();
        std::fs::write(&malformed, "partial json").unwrap();
        let incompatible = receipt(&directory, &uuid::Uuid::new_v4().to_string()).unwrap();
        let mut future = serde_json::to_value(&prepared).unwrap();
        future["format"] = json!(999);
        std::fs::write(&incompatible, future.to_string()).unwrap();
        let invalid_name = directory.join("not-a-plan-id.json");
        std::fs::write(&invalid_name, "{}").unwrap();
        let listed = list_plans(&directory).unwrap();
        assert_eq!(listed["plans"].as_array().unwrap().len(), 1);
        assert_eq!(listed["plans"][0]["id"], prepared.id);
        assert_eq!(listed["skipped_receipts"], 3);
        assert!(malformed.exists() && incompatible.exists() && invalid_name.exists());
    }

    #[test]
    fn prepared_and_completed_plans_do_not_claim_unrecorded_external_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut prepared = plan(tmp.path(), &["claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        let path = prepared.changes[0].path.clone();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, prepared.changes[0].after.as_deref().unwrap()).unwrap();
        assert!(
            apply(&directory, &mut prepared, true).is_err(),
            "prepared plan never wrote this file"
        );
        std::fs::remove_file(&path).unwrap();
        apply(&directory, &mut prepared, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(
            apply(&directory, &mut prepared, false).is_err(),
            "a completed plan cannot reapply after external undo"
        );
    }

    /// An undo that stopped part-way left the plan half undone, not undone.
    /// Apply refuses it without writing anything and names the undo that
    /// finishes it; that undo finishes, and only then is the plan undone.
    #[test]
    fn an_interrupted_undo_refuses_apply_and_names_the_undo_that_finishes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let config = old_codex(tmp.path());
        let original = std::fs::read(&config).unwrap();
        let mut prepared = plan(tmp.path(), &["codex", "claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &prepared).unwrap();
        apply(&directory, &mut prepared, false).unwrap();
        // The interruption: the undo recorded its start and put one file back.
        prepared.phase = Phase::Undoing;
        save(&directory, &prepared).unwrap();
        let first = &prepared.changes[0];
        super::super::write_config(
            &first.path,
            first.after.as_deref(),
            first.before.as_ref().unwrap(),
        )
        .unwrap();
        let path = receipt(&directory, &prepared.id).unwrap();
        let stored = std::fs::read(&path).unwrap();

        let mut half = load(&directory, &prepared.id).unwrap();
        let refused = apply(&directory, &mut half, false).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "this plan's undo was interrupted and is not finished; finish it with \
                 `agentdocker setup --undo {}`, then create a fresh preview to apply again",
                prepared.id
            )
        );
        assert_eq!(half.phase, Phase::Undoing);
        assert_eq!(std::fs::read(&path).unwrap(), stored);
        assert!(
            tmp.path().join(".claude/settings.json").exists(),
            "the refusal put nothing back"
        );

        apply(&directory, &mut half, true).unwrap();
        assert_eq!(half.phase, Phase::Undone);
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!tmp.path().join(".claude/settings.json").exists());
        assert_eq!(
            apply(&directory, &mut half, false).unwrap_err().to_string(),
            "this plan was undone; create a fresh preview to apply again"
        );
    }

    /// A receipt whose phase names none this version knows (a hand edit, a
    /// newer writer) is unreadable, not in progress: it does not load, so
    /// no apply or undo starts from it, and the listing counts it beside
    /// the healthy plans and leaves the file as it is.
    #[test]
    fn a_receipt_with_an_unknown_phase_is_unreadable_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let healthy = plan(tmp.path(), &["claude-code"]);
        let strange = plan(tmp.path(), &["claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &healthy).unwrap();
        save(&directory, &strange).unwrap();
        let path = receipt(&directory, &strange.id).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.matches(r#""phase": "prepared""#).count(), 1);
        let edited = saved.replace(r#""phase": "prepared""#, r#""phase": "paused""#);
        std::fs::write(&path, &edited).unwrap();

        let error = load(&directory, &strange.id).unwrap_err().to_string();
        assert!(
            error.contains("unreadable setup receipt: unknown phase `paused`"),
            "{error}"
        );
        let listed = list_plans(&directory).unwrap();
        assert_eq!(listed["plans"].as_array().unwrap().len(), 1);
        assert_eq!(listed["plans"][0]["id"], healthy.id);
        assert_eq!(listed["skipped_receipts"], 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert!(!tmp.path().join(".claude").exists());
    }

    /// The receipt on disk and the printed description carry the phase as
    /// the same five words as ever: each loads, and saves back to the byte.
    #[test]
    fn a_receipt_stores_and_prints_its_phase_as_the_same_five_words() {
        let tmp = tempfile::tempdir().unwrap();
        let prepared = plan(tmp.path(), &["claude-code"]);
        let directory = directory(&tmp.path().join("state")).unwrap();
        save(&directory, &prepared).unwrap();
        let path = receipt(&directory, &prepared.id).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.matches(r#""phase": "prepared""#).count(), 1);
        assert_eq!(prepared.view()["phase"], "prepared");
        for word in ["prepared", "applying", "applied", "undoing", "undone"] {
            let stored = saved.replace(r#""phase": "prepared""#, &format!(r#""phase": "{word}""#));
            std::fs::write(&path, &stored).unwrap();
            let loaded = load(&directory, &prepared.id).unwrap();
            assert_eq!(loaded.phase.as_str(), word);
            assert_eq!(loaded.view()["phase"], word);
            save(&directory, &loaded).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), stored);
        }
    }

    /// Every file and folder under `root`, with its kind, its mode and
    /// its bytes: what "as it was" is measured against.
    fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)> {
        fn walk(
            folder: &Path,
            root: &Path,
            found: &mut std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)>,
        ) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let data = std::fs::symlink_metadata(&path).unwrap();
                let mode = data.permissions().mode() & 0o7777;
                let name = path.strip_prefix(root).unwrap().to_owned();
                if data.is_dir() {
                    found.insert(name, (mode, None));
                    walk(&path, root, found);
                } else {
                    found.insert(name, (mode, Some(std::fs::read(&path).unwrap())));
                }
            }
        }
        let mut found = std::collections::BTreeMap::new();
        walk(root, root, &mut found);
        found
    }

    /// The names of what differs between two trees, for a failure to say.
    fn differing(
        before: &std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)>,
        after: &std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)>,
    ) -> Vec<String> {
        let names: std::collections::BTreeSet<&PathBuf> =
            before.keys().chain(after.keys()).collect();
        names
            .into_iter()
            .filter(|name| before.get(*name) != after.get(*name))
            .map(|name| match (before.get(name), after.get(name)) {
                (None, _) => format!("left behind: {}", name.display()),
                (_, None) => format!("gone: {}", name.display()),
                (Some(was), Some(is)) if was.0 != is.0 => {
                    format!("mode {:o} is {:o}: {}", was.0, is.0, name.display())
                }
                _ => format!("bytes differ: {}", name.display()),
            })
            .collect()
    }

    /// A home whose tools the person has already configured, each file in
    /// a formatting of its own that no serializer of ours would write, a
    /// repository with a one-line hook git skips, and a project with
    /// settings of its own.
    fn the_persons_own(home: &Path, repo: &Path, project: &Path) {
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        write(
            home.join(".claude/settings.json"),
            "{\n    \"permissions\": {\"allow\": [\"Bash(ls:*)\"]},\n    \"hooks\": {\n        \"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}]\n    },\n    \"model\": \"opus\"\n}",
        );
        write(home.join(".claude/skills/mine/SKILL.md"), "mine\n");
        write(
            home.join(".codex/config.toml"),
            "# my settings\nmodel = \"m\"   # chosen by me\n\n[mcp_servers.notes]\ncommand = \"notes-mcp\"\n",
        );
        write(
            home.join(".codex/hooks.json"),
            "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"say done\"}]}]}}",
        );
        write(
            home.join(".gemini/settings.json"),
            "{\"security\":{\"auth\":{\"selectedType\":\"oauth\"}},\"mcpServers\":{\"notes\":{\"command\":\"notes-mcp\"}}}\n",
        );
        // As that CLI makes it: a file with nothing in it.
        write(home.join(".gemini/config/mcp_config.json"), "");
        write(
            home.join(".gemini/config/hooks.json"),
            "{\n  \"mine\": {\"enabled\": true, \"Stop\": [{\"command\": \"say done\"}]}\n}\n",
        );
        write(
            home.join(".cursor/mcp.json"),
            "{\n\t\"mcpServers\": {\n\t\t\"notes\": {\"command\": \"notes-mcp\"}\n\t},\n\t\"z\": 1,\n\t\"a\": 2\n}\n",
        );
        write(home.join(".zshrc"), "# mine\nexport EDITOR=vi\n");
        write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\n");
        write(
            project.join(".claude/settings.json"),
            "{ \"model\": \"sonnet\" }\n",
        );
    }

    /// The contract: whatever setup writes into the tools' files, a
    /// repository's hook, the shell's startup file and a project's own
    /// hooks files, taking it out again leaves every file, every folder
    /// and every mode as it was, to the byte, and nothing of AgentDocker's
    /// beside them. In a home that had none of these files, where setup
    /// makes each one and its folders; in one where the person has their
    /// own settings in each. By undoing each plan, and by one removal of
    /// everything that has no plan to go by but the receipts.
    #[test]
    fn everything_setup_writes_is_taken_back_to_the_byte() {
        for populated in [false, true] {
            for by_undo in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path().canonicalize().unwrap();
                let (home, repo, project) =
                    (root.join("home"), root.join("repo"), root.join("work"));
                std::fs::create_dir_all(&home).unwrap();
                std::fs::create_dir_all(&project).unwrap();
                std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
                std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
                if populated {
                    the_persons_own(&home, &repo, &project);
                }
                let mut roots = roots(&home);
                roots.shell = Some("/bin/zsh".into());
                // Outside what is measured: AgentDocker's own home and binary.
                let executable = root.join("bin/agentdocker");
                std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
                std::fs::write(&executable, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                let directory = directory(&root.join("state")).unwrap();
                let measured = [&home, &repo, &project];
                let start: Vec<_> = measured.iter().map(|folder| tree(folder)).collect();
                let case = format!("populated {populated}, by undo {by_undo}");

                let names: Vec<String> = [
                    "claude-code",
                    "codex",
                    "gemini-cli",
                    "antigravity",
                    "cursor",
                    "windsurf",
                    "opencode",
                    "claude-desktop",
                ]
                .map(str::to_owned)
                .to_vec();
                let mut applied = Vec::new();
                for mut plan in [
                    prepare(&roots, &names, &executable, false).unwrap(),
                    prepare(&roots, &[], &executable, true).unwrap(),
                    prepare_for(&roots, &[], &executable, false, None, Some(&repo)).unwrap(),
                ] {
                    assert!(!plan.changes.is_empty(), "{case}");
                    save(&directory, &plan).unwrap();
                    apply(&directory, &mut plan, false).unwrap();
                    applied.push(plan.id);
                }
                for (runtime, file) in [
                    ("claude-code", ".claude/settings.json"),
                    ("codex", ".codex/hooks.json"),
                    ("antigravity", ".agents/hooks.json"),
                ] {
                    let plan =
                        hooks_plan(&directory, &executable, runtime, &project.join(file), false)
                            .unwrap()
                            .expect("hooks to add");
                    applied.push(plan.id);
                }
                let wired: Vec<_> = measured.iter().map(|folder| tree(folder)).collect();
                assert_ne!(start, wired, "{case}: setup wrote something");
                assert!(
                    wired
                        .iter()
                        .flat_map(|tree| tree.keys())
                        .all(|name| !name.to_string_lossy().contains("agentdocker-backup")),
                    "{case}: no backup is left beside a file"
                );

                if by_undo {
                    for id in applied.iter().rev() {
                        let mut plan = load(&directory, id).unwrap();
                        apply(&directory, &mut plan, true).unwrap();
                    }
                } else {
                    // A second setup of the same files, as after an upgrade
                    // whose hooks have an event the installed ones lack: its
                    // receipt found each file with AgentDocker already in
                    // it, so what the file was before is two receipts back.
                    let edit = |file: &str, change: &dyn Fn(&mut Value)| {
                        let path = home.join(file);
                        let mut older: Value =
                            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                        change(&mut older);
                        std::fs::write(&path, serde_json::to_string_pretty(&older).unwrap())
                            .unwrap();
                    };
                    edit(".claude/settings.json", &|older| {
                        older["hooks"]
                            .as_object_mut()
                            .unwrap()
                            .remove("SessionStart")
                            .unwrap();
                    });
                    // An earlier version's turn-end hook, with the short
                    // timeout it was installed with.
                    edit(".gemini/config/hooks.json", &|older| {
                        older["agentdocker"]["Stop"][0]["timeout"] = json!(10);
                    });
                    let mut again = prepare(&roots, &names, &executable, false).unwrap();
                    assert_eq!(
                        again
                            .changes
                            .iter()
                            .map(|change| change.runtime.as_str())
                            .collect::<Vec<_>>(),
                        ["claude-code", "antigravity"],
                        "{case}: the second setup adds what was missing"
                    );
                    save(&directory, &again).unwrap();
                    apply(&directory, &mut again, false).unwrap();
                    // What an earlier version left beside a file it changed.
                    let stale = home.join(".codex/config.agentdocker-backup");
                    std::fs::write(&stale, "an older copy").unwrap();
                    let history = History::read(&directory);
                    let mut removal =
                        prepare_remove_for(&roots, &[], None, None, &history).unwrap();
                    assert!(removal.kept.is_empty(), "{case}: {:?}", removal.kept);
                    save(&directory, &removal).unwrap();
                    apply(&directory, &mut removal, false).unwrap();
                    let again =
                        prepare_remove_for(&roots, &[], None, None, &History::read(&directory))
                            .unwrap();
                    assert!(
                        again.changes.is_empty()
                            && again.delegated.is_empty()
                            && again.kept.is_empty(),
                        "{case}: a second removal finds nothing: {}",
                        again.view()
                    );
                }
                let end: Vec<_> = measured.iter().map(|folder| tree(folder)).collect();
                let differences: Vec<String> = start
                    .iter()
                    .zip(&end)
                    .flat_map(|(before, after)| differing(before, after))
                    .collect();
                assert!(differences.is_empty(), "{case}: {differences:#?}");
            }
        }
    }

    /// A file the tool or the person has changed since setup has no
    /// record to go back to: a removal takes our entries out of what it
    /// holds now, keeps what was added, and drops the container setup
    /// itself put there once it is empty.
    #[test]
    fn a_file_changed_since_setup_keeps_the_change_and_loses_only_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let roots = roots(&home);
        let executable = home.join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let directory = directory(&home.join("state")).unwrap();
        let config = home.join(".cursor/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "{\"theme\": \"dark\"}\n").unwrap();
        let mut plan = prepare(&roots, &["cursor".to_owned()], &executable, false).unwrap();
        save(&directory, &plan).unwrap();
        apply(&directory, &mut plan, false).unwrap();
        // The tool rewrites its file with a setting of its own.
        let mut now: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        now["telemetry"] = json!(false);
        std::fs::write(&config, now.to_string()).unwrap();

        let mut removal = prepare_remove_for(
            &roots,
            &["cursor".to_owned()],
            None,
            None,
            &History::read(&directory),
        )
        .unwrap();
        save(&directory, &removal).unwrap();
        apply(&directory, &mut removal, false).unwrap();
        let left: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(left, json!({"theme": "dark", "telemetry": false}));

        // With no receipt there is nothing to say who made what: ours goes
        // and the rest stays, an emptied container included.
        std::fs::write(
            &config,
            "{\"mcpServers\": {\"agentdocker\": {\"command\": \"/x/agentdocker\", \"args\": [\"mcp\", \"--runtime\", \"cursor\"]}}}",
        )
        .unwrap();
        let mut bare = prepare_remove(&roots, &["cursor".to_owned()]).unwrap();
        save(&directory, &bare).unwrap();
        apply(&directory, &mut bare, false).unwrap();
        let left: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(left, json!({"mcpServers": {}}));
    }

    /// A removal goes by the setup the file descends from. An earlier
    /// setup that made the file, long since taken out, and a plan that
    /// was only previewed while there was no file, say nothing of the
    /// file the tool has made for itself since: it comes back as the
    /// tool made it, and is not deleted as one of setup's own.
    #[test]
    fn a_removal_goes_by_the_setup_the_file_descends_from() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let roots = roots(&home);
        let executable = home.join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let directory = directory(&home.join("state")).unwrap();
        let names = ["cursor".to_owned()];
        let config = home.join(".cursor/mcp.json");
        // Receipts are ordered by when they were written.
        let pause = || std::thread::sleep(Duration::from_millis(30));
        let remove = || {
            let mut removal =
                prepare_remove_for(&roots, &names, None, None, &History::read(&directory)).unwrap();
            save(&directory, &removal).unwrap();
            apply(&directory, &mut removal, false).unwrap();
        };

        let mut first = prepare(&roots, &names, &executable, false).unwrap();
        save(&directory, &first).unwrap();
        apply(&directory, &mut first, false).unwrap();
        pause();
        remove();
        assert!(!config.exists(), "the file setup made goes");
        pause();
        // Previewed with no file there, and never applied.
        save(
            &directory,
            &prepare(&roots, &names, &executable, false).unwrap(),
        )
        .unwrap();
        pause();
        // The tool makes its own file, in its own way.
        let theirs = "{\"mcpServers\": {}}";
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, theirs).unwrap();
        let mut second = prepare(&roots, &names, &executable, false).unwrap();
        save(&directory, &second).unwrap();
        apply(&directory, &mut second, false).unwrap();
        pause();
        remove();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), theirs);
    }

    #[test]
    fn refusal_receipts_record_all_kinds_sanitize_secrets_and_are_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dir = directory(&home.join("state")).unwrap();
        let executable = home.join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. InactiveExecutable (plain setup -> next_command is `agentdocker setup`)
        let roots_empty = roots(&home);
        let err = prepare_install_or_refuse(&dir, &roots_empty, &[], None, || {
            Err(crate::desktop::InactiveExecutable(
                "this copy is no longer active; reopen agentdocker before configuring integrations",
            )
            .into())
        })
        .unwrap_err();
        assert!(err.to_string().contains("no longer active"), "{err}");
        let listed = list_plans(&dir).unwrap();
        let plans = listed["plans"].as_array().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["phase"], "refused");
        assert_eq!(plans[0]["refusal_kind"], "inactive_executable");
        assert_eq!(plans[0]["next_command"], "agentdocker setup");
        assert!(plans[0].get("executable").is_none());
        let inactive_id = plans[0]["id"].as_str().unwrap().to_owned();

        // Applying a refused receipt is refused naming reason + next_command without mutating it.
        let mut loaded = load(&dir, &inactive_id).unwrap();
        let apply_err = apply(&dir, &mut loaded, false).unwrap_err();
        assert!(
            apply_err.to_string().contains("no longer active"),
            "{apply_err}"
        );
        assert!(
            apply_err.to_string().contains("agentdocker setup"),
            "{apply_err}"
        );
        stamp_apply_failure(&dir, &mut loaded, false, &apply_err);
        let reloaded = load(&dir, &inactive_id).unwrap();
        assert_eq!(reloaded.phase, Phase::Refused);
        assert_eq!(
            reloaded.reason.as_deref(),
            Some(
                "this copy is no longer active; reopen agentdocker before configuring integrations"
            )
        );

        // Undoing a refused receipt stays Refused and changes nothing.
        apply(&dir, &mut loaded, true).unwrap();
        assert_eq!(load(&dir, &inactive_id).unwrap().phase, Phase::Refused);

        // History::read skips Phase::Refused just like Phase::Prepared.
        assert!(
            History::read(&dir).plans.is_empty(),
            "refused receipts must never enter History"
        );

        // 2. ClaudeMcpNeedsReview (replaces the earlier plain refusal with same empty targets)
        let mut claude_roots = roots(&home);
        let claude_cli = home.join("bin/claude");
        std::fs::write(&claude_cli, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&claude_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        claude_roots.path = vec![home.join("bin")];
        std::fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"agentdocker":{"command":"/bin/other","args":[]}}}"#,
        )
        .unwrap();
        let err =
            prepare_install_or_refuse(&dir, &claude_roots, &[], None, || Ok(executable.clone()))
                .unwrap_err();
        assert!(err.to_string().contains("needs review"), "{err}");
        let plans = list_plans(&dir).unwrap()["plans"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(plans.len(), 1, "same-target refusal replaces the older one");
        assert_eq!(plans[0]["phase"], "refused");
        assert_eq!(plans[0]["refusal_kind"], "claude_mcp_needs_review");
        assert_eq!(
            plans[0]["next_command"],
            "agentdocker setup claude-code --health"
        );

        // 3. ClaudeCliNeeded (targeted `claude-code`, so kept alongside the plain refusal)
        std::fs::remove_file(home.join(".claude.json")).unwrap();
        let no_cli_roots = roots(&home);
        let err = prepare_install_or_refuse(
            &dir,
            &no_cli_roots,
            &["claude-code".to_owned()],
            None,
            || Ok(executable.clone()),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("Claude Code CLI is needed"),
            "{err}"
        );
        let plans = list_plans(&dir).unwrap()["plans"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            plans.len(),
            2,
            "distinct target sets each keep one latest refusal"
        );
        let claude_plan = plans
            .iter()
            .find(|p| p["refusal_kind"] == "claude_cli_needed")
            .expect("claude_cli_needed receipt");
        assert_eq!(
            claude_plan["next_command"],
            "agentdocker setup claude-code --preview"
        );
        assert_eq!(claude_plan["targets"], json!(["claude-code"]));

        // 4. Other (malformed TOML containing a secret must never leak the secret into reason)
        let codex_cfg = home.join(".codex/config.toml");
        std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        std::fs::write(&codex_cfg, "api_key = \"TOP-SECRET-VALUE-999\"\n[broken\n").unwrap();
        let err =
            prepare_install_or_refuse(&dir, &no_cli_roots, &["codex".to_owned()], None, || {
                Ok(executable.clone())
            })
            .unwrap_err();
        assert!(err.to_string().contains("not valid TOML"), "{err}");
        let listed_json = list_plans(&dir).unwrap().to_string();
        assert!(
            !listed_json.contains("TOP-SECRET-VALUE-999"),
            "refusal receipt must never leak config bytes or secrets"
        );
        let plans = list_plans(&dir).unwrap()["plans"]
            .as_array()
            .unwrap()
            .clone();
        let codex_plan = plans
            .iter()
            .find(|p| p["refusal_kind"] == "other")
            .expect("other refusal receipt");
        assert_eq!(
            codex_plan["next_command"],
            "agentdocker setup codex --preview"
        );
        assert!(
            codex_plan["reason"]
                .as_str()
                .unwrap()
                .contains("is not valid TOML")
        );
    }

    #[test]
    fn refusal_pileup_replaces_same_targets_and_prunes_after_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dir = directory(&home.join("state")).unwrap();
        let executable = home.join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cursor_cfg = home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor_cfg.parent().unwrap()).unwrap();
        std::fs::write(&cursor_cfg, "{invalid").unwrap();

        let r = roots(&home);
        // Same targets in different order normalize to one receipt.
        let _ = prepare_install_or_refuse(
            &dir,
            &r,
            &["cursor".to_owned(), "codex".to_owned()],
            None,
            || Ok(executable.clone()),
        );
        let _ = prepare_install_or_refuse(
            &dir,
            &r,
            &["codex".to_owned(), "cursor".to_owned()],
            None,
            || Ok(executable.clone()),
        );
        // Also record a single-target cursor refusal and a single-target claude-code refusal.
        let _ = prepare_install_or_refuse(&dir, &r, &["cursor".to_owned()], None, || {
            Ok(executable.clone())
        });
        let _ = prepare_install_or_refuse(&dir, &r, &["claude-code".to_owned()], None, || {
            Ok(executable.clone())
        });
        assert_eq!(
            list_plans(&dir).unwrap()["plans"].as_array().unwrap().len(),
            3
        );

        // Auxiliary `--shell` apply must NOT remove tool refusals.
        let mut shell_roots = roots(&home);
        shell_roots.shell = Some("/bin/zsh".into());
        let mut shell_plan = prepare_for(&shell_roots, &[], &executable, true, None, None).unwrap();
        save(&dir, &shell_plan).unwrap();
        apply(&dir, &mut shell_plan, false).unwrap();
        assert_eq!(
            list_plans(&dir).unwrap()["plans"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["phase"] == "refused")
                .count(),
            3,
            "auxiliary shell plan must not prune tool refusals"
        );

        // Fixing cursor and applying targeted `cursor` prunes only `["cursor"]`, not `["claude-code"]` or `["codex", "cursor"]`.
        std::fs::write(&cursor_cfg, "{}\n").unwrap();
        let mut cursor_plan = prepare(&r, &["cursor".to_owned()], &executable, false).unwrap();
        save(&dir, &cursor_plan).unwrap();
        apply(&dir, &mut cursor_plan, false).unwrap();
        let remaining_refused: Vec<_> = list_plans(&dir).unwrap()["plans"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["phase"] == "refused")
            .cloned()
            .collect();
        assert_eq!(remaining_refused.len(), 2);
        assert!(
            !remaining_refused
                .iter()
                .any(|p| p["targets"] == json!(["cursor"]))
        );

        // Applying a plain empty-target setup prunes all remaining `refused` receipts.
        let mut plain_plan = prepare(&r, &[], &executable, false).unwrap();
        save(&dir, &plain_plan).unwrap();
        apply(&dir, &mut plain_plan, false).unwrap();
        assert_eq!(
            list_plans(&dir).unwrap()["plans"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["phase"] == "refused")
                .count(),
            0,
            "plain applied setup prunes all earlier refusals"
        );
    }

    #[test]
    fn no_receipt_is_left_for_unknown_runtime_uncreatable_dir_or_held_lock() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Unknown runtime name fails validation before creating `<home>/setup`.
        assert!(validate_targets(&["does-not-exist".to_owned()], None).is_err());
        let state_home = tmp.path().join("never-created");
        assert!(!state_home.exists());

        // 2. Uncreatable setup folder fails without writing anything.
        let blocked_home = tmp.path().join("blocked-file");
        std::fs::write(&blocked_home, "not a dir").unwrap();
        assert!(directory(&blocked_home).is_err());

        // 3. Held setup.lock refuses before writing any receipt.
        let dir = directory(&tmp.path().join("locked-home")).unwrap();
        let lock_path = dir.join("setup.lock");
        dirs::private_file(&lock_path, true, false).unwrap();
        let _held = agentdocker_host::lock::try_exclusive(&lock_path)
            .unwrap()
            .expect("first lock holder");
        assert!(
            agentdocker_host::lock::try_exclusive(&lock_path)
                .unwrap()
                .is_none(),
            "second setup must see lock held and leave no receipt"
        );
        assert!(
            list_plans(&dir).unwrap()["plans"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn health_report_reads_setup_dir_offline_and_distinguishes_write_states() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let setup_dir = directory(&home.join("state")).unwrap();
        let executable = home.join("bin/agentdocker");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut r = roots(&home);
        let codex_cli = home.join("bin/codex");
        std::fs::write(&codex_cli, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&codex_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        r.path = vec![home.join("bin")];

        // 1. Refused receipt -> health_report (daemon offline!) reports `never written`
        let codex_cfg = home.join(".codex/config.toml");
        std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        std::fs::write(&codex_cfg, "[broken").unwrap();
        let _ = prepare_install_or_refuse(&setup_dir, &r, &["codex".to_owned()], None, || {
            Ok(executable.clone())
        });
        let report = health_report(
            &r,
            &["codex".to_owned()],
            &setup_dir,
            &[],
            false,
            "daemon offline".into(),
        )
        .unwrap();
        assert_eq!(report["daemon_reachable"], false);
        let codex = &report["runtimes"][0];
        assert_eq!(codex["unfinished_setup"]["write_state"], "never_written");
        let setup_check = codex["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["channel"] == "setup")
            .expect("setup check present");
        assert_eq!(setup_check["status"], "incomplete");
        let detail = setup_check["detail"].as_str().unwrap();
        assert!(detail.contains("never written"), "{detail}");
        assert!(
            detail.contains("agentdocker setup codex --preview"),
            "{detail}"
        );

        // 2. Applying failure (partly written) -> health_report says `partly written` with BOTH --apply and --undo
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(&codex_cfg, "").unwrap();
        let mut plan = prepare(&r, &["codex".to_owned()], &executable, false).unwrap();
        plan.phase = Phase::Applying;
        stamp_apply_failure(
            &setup_dir,
            &mut plan,
            false,
            &anyhow::anyhow!("interrupted writing hooks"),
        );
        let report = health_report(
            &r,
            &["codex".to_owned()],
            &setup_dir,
            &[],
            false,
            "daemon offline".into(),
        )
        .unwrap();
        let codex = &report["runtimes"][0];
        assert_eq!(codex["unfinished_setup"]["write_state"], "partly_written");
        let setup_check = codex["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["channel"] == "setup")
            .expect("setup check present");
        let detail = setup_check["detail"].as_str().unwrap();
        assert!(detail.contains("partly written"), "{detail}");
        assert!(
            detail.contains(&format!("agentdocker setup --apply {}", plan.id)),
            "{detail}"
        );
        assert!(
            detail.contains(&format!("agentdocker setup --undo {}", plan.id)),
            "{detail}"
        );

        // 3. Resuming the applying plan clears `unfinished_setup` and `setup` check
        apply(&setup_dir, &mut plan, false).unwrap();
        let report = health_report(
            &r,
            &["codex".to_owned()],
            &setup_dir,
            &[],
            false,
            "daemon offline".into(),
        )
        .unwrap();
        let codex = &report["runtimes"][0];
        assert!(codex.get("unfinished_setup").is_none());
        assert!(
            !codex["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["channel"] == "setup")
        );
    }
}
