//! `agentdocker setup`: wire AgentDocker into the agent tools installed on
//! this machine — the MCP server registered with each runtime that takes
//! one, hooks installed for Claude Code — idempotently, with a backup of
//! every file it changes.

pub mod guided;
pub(crate) mod mutation;
mod remove;

use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use agentdocker_core::runtime::{McpWiring, RuntimeInfo, Wiring, spec};
use agentdocker_core::{Request, Response};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::client::Client;
use crate::hooks::{Host, InstallArgs, install_hooks_with_guard};

/// What one step of setup did, or would do.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Added,
    Present,
    Planned,
}

pub async fn run(
    client: &Client,
    names: &[String],
    dry_run: bool,
    agent: Option<&Path>,
) -> Result<()> {
    if agent.is_some() {
        ensure_agent_names_docker_agent(names)?;
    }
    let inventory = match client.call(&Request::Runtimes).await? {
        Response::Runtimes { runtimes } => runtimes,
        other => bail!("unexpected reply to runtimes: {other:?}"),
    };
    let targets: Vec<&RuntimeInfo> = if names.is_empty() {
        inventory.iter().filter(|r| r.installed()).collect()
    } else {
        names
            .iter()
            .map(|name| {
                inventory.iter().find(|r| r.name == *name).with_context(|| {
                    format!("unknown runtime `{name}`; see `agentdocker runtimes`")
                })
            })
            .collect::<Result<_>>()?
    };
    if targets.is_empty() {
        eprintln!("no agent tools found on this machine; see `agentdocker runtimes`");
        return Ok(());
    }
    let exe = crate::desktop::setup_executable().context("cannot locate the agentdocker binary")?;
    let roots = agentdocker_host::runtimes::Roots::from_env();
    let mutation = if dry_run {
        None
    } else {
        let mut paths = Vec::new();
        for runtime in &targets {
            if let Some(spec) = spec(&runtime.name) {
                if let Some(path) = agentdocker_host::runtimes::mcp_config_path(spec, &roots) {
                    paths.push(path);
                }
                if agentdocker_host::runtimes::hooks_supported(spec) {
                    paths.push(agentdocker_host::runtimes::hook_config_path(spec, &roots));
                }
                if let Some(path) = crate::skill::path(spec.name, &roots) {
                    paths.push(path);
                }
                if spec.name == "opencode" {
                    paths.push(crate::opencode_plugin::path(&roots));
                }
                if spec.mcp == McpWiring::AgentConfig
                    && let Some(agent) = agent
                {
                    paths.push(agent.to_owned());
                }
            }
        }
        Some(mutation::Guard::acquire(paths)?)
    };
    for runtime in targets {
        let Some(spec) = spec(&runtime.name) else {
            continue;
        };
        if runtime.in_browser() {
            eprintln!(
                "{}: works inside the browser; there is nothing on this machine to set up for it",
                runtime.name
            );
            continue;
        }
        match (
            spec.mcp,
            agentdocker_host::runtimes::mcp_wiring(spec, &roots, "agentdocker"),
        ) {
            (_, Wiring::Wired) => eprintln!("{}: MCP server already registered", runtime.name),
            // Docker Agent reads its MCP servers from each agent's YAML:
            // the file the person names is edited, or the entry printed
            // for them to add.
            (McpWiring::AgentConfig, _) => match agent {
                Some(path) => {
                    if let Some(mutation) = &mutation {
                        mutation.covers(path)?;
                    }
                    let (outcome, target) = register_docker_agent(path, &exe, dry_run)?;
                    report(&runtime.name, "MCP toolset", path, outcome);
                    if target.harness {
                        eprintln!(
                            "{}: agent `{}` runs a harness, and {} ignores the toolsets of such an agent",
                            runtime.name, target.agent, runtime.label
                        );
                    }
                }
                None => eprintln!(
                    "{}: MCP servers are declared in each agent's YAML file, not in a file of {}'s own. `{} setup {} --agent <file>` adds this to the file's default agent (`root`, else the first); every run of an agent that lists it joins as one agent:\n\n{}",
                    runtime.name,
                    runtime.label,
                    exe.display(),
                    runtime.name,
                    agentdocker_core::runtime::docker_agent_toolset(&exe.to_string_lossy())
                ),
            },
            (McpWiring::None, _) => eprintln!(
                "{}: no MCP registration known for it; point it at `{} mcp --runtime {}` by hand",
                runtime.name,
                exe.display(),
                runtime.name
            ),
            (McpWiring::JsonServers { .. }, _) => {
                let path =
                    agentdocker_host::runtimes::mcp_config_path(spec, &roots).expect("JSON path");
                if let Some(mutation) = &mutation {
                    mutation.covers(&path)?;
                }
                let outcome = if runtime.name == "claude-code" && runtime.cli.is_some() {
                    // Claude Code keeps its own state in that file; let it
                    // write the entry itself rather than rewrite the file.
                    register_with_claude_cli(runtime.cli.as_deref().unwrap(), &exe, dry_run)?
                } else {
                    register_json(&path, &exe, &runtime.name, dry_run)?
                };
                report(&runtime.name, "MCP server", &path, outcome);
            }
            (McpWiring::OpencodeJson { .. }, _) => {
                let path =
                    agentdocker_host::runtimes::mcp_config_path(spec, &roots).expect("JSON path");
                if let Some(mutation) = &mutation {
                    mutation.covers(&path)?;
                }
                let outcome = register_opencode(&path, &exe, dry_run)?;
                report(&runtime.name, "MCP server", &path, outcome);
            }
            (McpWiring::TomlServers { .. }, _) => {
                let path =
                    agentdocker_host::runtimes::mcp_config_path(spec, &roots).expect("TOML path");
                if let Some(mutation) = &mutation {
                    mutation.covers(&path)?;
                }
                let outcome = register_toml(&path, &exe, &runtime.name, dry_run)?;
                report(&runtime.name, "MCP server", &path, outcome);
            }
        }
        if agentdocker_host::runtimes::hooks_supported(spec) {
            match runtime.hooks {
                Wiring::Wired => eprintln!("{}: hooks already installed", runtime.name),
                _ if dry_run && runtime.hooks_outdated() => eprintln!(
                    "{}: hooks outdated; would add {} in {}",
                    runtime.name,
                    runtime.hooks_missing.join(", "),
                    agentdocker_host::runtimes::hook_config_path(spec, &roots).display()
                ),
                _ if dry_run => eprintln!(
                    "{}: would install hooks in {}",
                    runtime.name,
                    agentdocker_host::runtimes::hook_config_path(spec, &roots).display()
                ),
                _ => {
                    install_hooks_with_guard(
                        &InstallArgs {
                            host: match spec.name {
                                "codex" => Host::Codex,
                                "antigravity" => Host::Antigravity,
                                _ => Host::ClaudeCode,
                            },
                            user: true,
                        },
                        mutation
                            .as_ref()
                            .expect("non-preview setup owns mutation locks"),
                    )?;
                }
            }
        }
        if let Some(path) = crate::skill::path(spec.name, &roots) {
            if let Some(mutation) = &mutation {
                mutation.covers(&path)?;
            }
            install_document(
                spec.name,
                "coordination skill",
                &path,
                &crate::skill::installed_document(),
                crate::skill::unmodified_install,
                "use `agentdocker skill` to compare",
                dry_run,
            )?;
        }
        // OpenCode's hooks are its plugin: without it an edit to a held file
        // is not refused and messages never reach the session.
        if spec.name == "opencode" {
            let path = crate::opencode_plugin::path(&roots);
            if let Some(mutation) = &mutation {
                mutation.covers(&path)?;
            }
            install_document(
                spec.name,
                "AgentDocker plugin",
                &path,
                &crate::opencode_plugin::document(&exe),
                crate::opencode_plugin::unmodified_install,
                "remove it to have setup write the current one",
                dry_run,
            )?;
        }
    }
    Ok(())
}

/// `--agent` names a Docker Agent YAML file, so the setup it belongs to is
/// Docker Agent's and nobody else's.
pub(crate) fn ensure_agent_names_docker_agent(names: &[String]) -> Result<()> {
    if names.len() == 1 && names[0] == agentdocker_core::docker_agent::RUNTIME {
        return Ok(());
    }
    bail!(
        "`--agent` is for Docker Agent alone: `agentdocker setup {} --agent <file>`",
        agentdocker_core::docker_agent::RUNTIME
    )
}

/// Our MCP toolset in a Docker Agent YAML file's default agent, added when
/// missing, left alone when there.
pub fn register_docker_agent(
    path: &Path,
    exe: &Path,
    dry_run: bool,
) -> Result<(Outcome, agentdocker_core::docker_agent::Target)> {
    let existing = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the agent file {}", path.display()))?;
    let (contents, target) = docker_agent_edit(path, &existing, exe)?;
    let Some(contents) = contents else {
        return Ok((Outcome::Present, target));
    };
    if dry_run {
        return Ok((Outcome::Planned, target));
    }
    write_config(path, Some(&existing), &contents)?;
    Ok((Outcome::Added, target))
}

/// The agent file with our toolset in its default agent (`None` when it is
/// there), and that agent as found. A file the pure editor cannot place
/// the entry in is refused with the reason, and the person adds the entry
/// `setup docker-agent` prints by hand.
pub(super) fn docker_agent_edit(
    path: &Path,
    existing: &str,
    exe: &Path,
) -> Result<(Option<String>, agentdocker_core::docker_agent::Target)> {
    use agentdocker_core::docker_agent::{target, with_toolset};
    let found = target(existing, "agentdocker")
        .with_context(|| format!("{}: cannot add the toolset", path.display()))?;
    let after = with_toolset(existing, &exe.to_string_lossy(), "agentdocker")
        .with_context(|| format!("{}: cannot add the toolset", path.display()))?;
    Ok((after, found))
}

/// The agent file with our toolset taken out of its default agent, `None`
/// when it lists none.
pub(super) fn docker_agent_removal(path: &Path, existing: &str) -> Result<Option<String>> {
    agentdocker_core::docker_agent::without_toolset(existing, "agentdocker")
        .with_context(|| format!("{}: cannot take the toolset out", path.display()))
}

/// Write a document AgentDocker owns (a skill, a plugin) unless it is
/// already current or someone edited the copy that is there.
fn install_document(
    runtime: &str,
    what: &str,
    path: &Path,
    after: &str,
    unmodified: fn(&str) -> bool,
    preserved_hint: &str,
    dry_run: bool,
) -> Result<()> {
    let before = guided::read_config(path)?;
    if before.as_deref() == Some(after) {
        report(runtime, what, path, Outcome::Present);
    } else if before.as_deref().is_some_and(|text| !unmodified(text)) {
        eprintln!(
            "{runtime}: existing {what} preserved at {}; {preserved_hint}",
            path.display()
        );
    } else {
        if !dry_run {
            write_config(path, before.as_deref(), after)?;
        }
        report(
            runtime,
            what,
            path,
            if dry_run {
                Outcome::Planned
            } else {
                Outcome::Added
            },
        );
    }
    Ok(())
}

fn report(runtime: &str, what: &str, path: &Path, outcome: Outcome) {
    match outcome {
        Outcome::Added => eprintln!("{runtime}: registered the {what} in {}", path.display()),
        Outcome::Present => eprintln!("{runtime}: {what} already registered in {}", path.display()),
        Outcome::Planned => eprintln!("{runtime}: would register the {what} in {}", path.display()),
    }
}

/// The MCP entry every runtime gets: this binary, as its own runtime.
fn entry(exe: &Path, runtime: &str) -> Value {
    json!({
        "command": exe.to_string_lossy(),
        "args": mcp_args(runtime),
    })
}

/// A Claude entry supports either ordinary MCP or the channel selected at
/// provider startup. The flag alone never opts the parent into channel input.
fn mcp_args(runtime: &str) -> Vec<&str> {
    let mut args = vec!["mcp", "--runtime", runtime];
    if runtime == "claude-code" {
        args.push("--claude-channel");
    }
    args
}

/// Whether a JSON MCP server entry runs this binary: by the command it
/// runs or an argument it passes, never by text that merely names us.
fn runs_agentdocker(server: &Value, runtime: &str) -> bool {
    let command = server.get("command").and_then(Value::as_str);
    let args: Vec<_> = server
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    server
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| args.iter().all(Value::is_string))
        && agentdocker_host::runtimes::mcp_command_matches(command, &args, "agentdocker", runtime)
        && server.get("disabled").and_then(Value::as_bool) != Some(true)
        && server.get("enabled").and_then(Value::as_bool) != Some(false)
}

/// Keep the previous version of a file we are about to rewrite.
fn back_up(path: &Path) -> Result<()> {
    let contents = match std::fs::read(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {} for backup", path.display()));
        }
    };
    for index in 0..1000 {
        let extension = if index == 0 {
            "agentdocker-backup".into()
        } else {
            format!("agentdocker-backup.{index}")
        };
        let backup = path.with_extension(extension);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Private to this user: a mode on Unix; the profile directory's
        // own ACL on Windows, where the file inherits it.
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&backup) {
            Ok(mut file) => {
                file.write_all(&contents)?;
                file.sync_all()?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot create backup {}", backup.display()));
            }
        }
    }
    bail!("too many setup backups for {}", path.display())
}

/// Replace a complete configuration atomically, retaining symlink targets and
/// refusing a file changed since it was read for this setup operation.
pub(crate) fn write_config(path: &Path, expected: Option<&str>, contents: &str) -> Result<()> {
    let unchanged = || -> Result<()> {
        let current = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if current.as_deref() != expected {
            bail!(
                "{} changed during setup; retry after reviewing it",
                path.display()
            );
        }
        Ok(())
    };
    unchanged()?;
    let target = agentdocker_host::project::try_canonical(path)?;
    let parent = target.parent().context("configuration has no parent")?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(metadata) = std::fs::metadata(&target) {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
    }
    temporary.write_all(contents.as_bytes())?;
    temporary.as_file().sync_all()?;
    back_up(path)?;
    unchanged()?;
    if agentdocker_host::project::try_canonical(path)? != target {
        bail!("configuration symlink changed during setup");
    }
    agentdocker_host::files::publish_staged(&temporary.into_temp_path(), &target)?;
    Ok(())
}

/// `mcpServers.agentdocker` in a JSON configuration file, created when
/// missing, left alone when present.
pub fn register_json(path: &Path, exe: &Path, runtime: &str, dry_run: bool) -> Result<Outcome> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let Some(contents) = json_edit(path, existing.as_deref(), exe, runtime)? else {
        return Ok(Outcome::Present);
    };
    if dry_run {
        return Ok(Outcome::Planned);
    }
    write_config(path, existing.as_deref(), &contents)?;
    Ok(Outcome::Added)
}

pub(super) fn json_edit(
    path: &Path,
    existing: Option<&str>,
    exe: &Path,
    runtime: &str,
) -> Result<Option<String>> {
    let mut document: Value = match existing.filter(|s| !s.trim().is_empty()) {
        Some(raw) => serde_json::from_str(raw)
            .with_context(|| format!("{} is not valid JSON", path.display()))?,
        None => json!({}),
    };
    let Some(root) = document.as_object_mut() else {
        bail!("{} is not a JSON object", path.display());
    };
    let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
    let Some(servers) = servers.as_object_mut() else {
        bail!("{}: mcpServers is not an object", path.display());
    };
    // Ours by key, or by what it runs: either way there is nothing to add,
    // and a second entry must never clobber a key that exists.
    if let Some(existing) = servers.get("agentdocker") {
        if !runs_agentdocker(existing, runtime) {
            bail!(
                "{}: reserved agentdocker entry is disabled or unverified; left unchanged",
                path.display()
            );
        }
    }
    if servers
        .values()
        .any(|server| runs_agentdocker(server, runtime))
    {
        return Ok(None);
    }
    servers.insert("agentdocker".to_owned(), entry(exe, runtime));
    Ok(Some(format!(
        "{}\n",
        serde_json::to_string_pretty(&document)?
    )))
}

/// OpenCode's shape: an `mcp` object whose `agentdocker` entry is
/// `{"type": "local", "command": [executable, "mcp", "--runtime", "opencode"],
/// "enabled": true}`. A file with comments (OpenCode reads JSONC) is not
/// rewritten: its comments would be lost, so the person adds the entry.
pub fn register_opencode(path: &Path, exe: &Path, dry_run: bool) -> Result<Outcome> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let Some(contents) = opencode_edit(path, existing.as_deref(), exe)? else {
        return Ok(Outcome::Present);
    };
    if dry_run {
        return Ok(Outcome::Planned);
    }
    write_config(path, existing.as_deref(), &contents)?;
    Ok(Outcome::Added)
}

pub(super) fn opencode_edit(
    path: &Path,
    existing: Option<&str>,
    exe: &Path,
) -> Result<Option<String>> {
    let spec = agentdocker_core::runtime::spec("opencode").expect("opencode is in the catalog");
    let mut document: Value = match existing.filter(|s| !s.trim().is_empty()) {
        Some(raw) => serde_json::from_str(raw).with_context(|| {
            format!(
                "{} is not plain JSON (comments?); add the agentdocker entry by hand",
                path.display()
            )
        })?,
        None => json!({ "$schema": "https://opencode.ai/config.json" }),
    };
    let Some(root) = document.as_object_mut() else {
        bail!("{} is not a JSON object", path.display());
    };
    let servers = root.entry("mcp").or_insert_with(|| json!({}));
    let Some(servers) = servers.as_object_mut() else {
        bail!("{}: mcp is not an object", path.display());
    };
    let ours = |server: &Value| {
        agentdocker_host::runtimes::server_launch(spec, server).is_some_and(|(command, args)| {
            agentdocker_host::runtimes::mcp_command_matches(
                command,
                &args,
                "agentdocker",
                "opencode",
            )
        }) && server.get("enabled").and_then(Value::as_bool) != Some(false)
    };
    if let Some(existing) = servers.get("agentdocker")
        && !ours(existing)
    {
        bail!(
            "{}: reserved agentdocker entry is disabled or unverified; left unchanged",
            path.display()
        );
    }
    if servers.values().any(ours) {
        return Ok(None);
    }
    let mut command = vec![exe.to_string_lossy().into_owned()];
    command.extend(mcp_args("opencode").into_iter().map(str::to_owned));
    servers.insert(
        "agentdocker".to_owned(),
        json!({ "type": "local", "command": command, "enabled": true }),
    );
    Ok(Some(format!(
        "{}\n",
        serde_json::to_string_pretty(&document)?
    )))
}

/// `[mcp_servers.agentdocker]` appended to a TOML configuration file, so
/// the rest of the file stays byte for byte as it was.
pub fn register_toml(path: &Path, exe: &Path, runtime: &str, dry_run: bool) -> Result<Outcome> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let Some(contents) = toml_edit(path, original.as_deref(), exe, runtime)? else {
        return Ok(Outcome::Present);
    };
    if dry_run {
        return Ok(Outcome::Planned);
    }
    write_config(path, original.as_deref(), &contents)?;
    Ok(Outcome::Added)
}

pub(super) fn toml_edit(
    path: &Path,
    original: Option<&str>,
    exe: &Path,
    runtime: &str,
) -> Result<Option<String>> {
    let existing = original.unwrap_or("");
    let table: toml::Table = existing
        .parse()
        .with_context(|| format!("{} is not valid TOML", path.display()))?;
    if table.get("mcp_servers").is_some_and(|v| !v.is_table()) {
        bail!("{}: mcp_servers is not a table", path.display());
    }
    if let Some(servers) = table.get("mcp_servers").and_then(|v| v.as_table()) {
        let runs = |server: &toml::Value| {
            let command = server.get("command").and_then(|v| v.as_str());
            let args: Vec<_> = server
                .get("args")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .collect();
            server
                .get("args")
                .and_then(|v| v.as_array())
                .is_some_and(|args| args.iter().all(|arg| arg.is_str()))
                && server.get("enabled").and_then(|v| v.as_bool()) != Some(false)
                && agentdocker_host::runtimes::mcp_command_matches(
                    command,
                    &args,
                    "agentdocker",
                    runtime,
                )
        };
        if servers
            .get("agentdocker")
            .is_some_and(|server| !runs(server))
        {
            bail!(
                "{}: reserved agentdocker entry is disabled or unverified; left unchanged",
                path.display()
            );
        }
        if servers.values().any(runs) {
            return Ok(None);
        }
    }
    let mut block = toml::Table::new();
    block.insert(
        "command".into(),
        toml::Value::String(exe.to_string_lossy().into_owned()),
    );
    block.insert(
        "args".into(),
        toml::Value::Array(
            ["mcp", "--runtime", runtime]
                .iter()
                .map(|s| toml::Value::String((*s).to_owned()))
                .collect(),
        ),
    );
    let mut appended = existing.to_owned();
    if !appended.is_empty() && !appended.ends_with('\n') {
        appended.push('\n');
    }
    if !appended.is_empty() {
        appended.push('\n');
    }
    appended.push_str("[mcp_servers.agentdocker]\n");
    appended.push_str(&toml::to_string(&block)?);
    appended
        .parse::<toml::Table>()
        .context("MCP registration would produce invalid TOML; configuration unchanged")?;
    Ok(Some(appended))
}

/// `claude mcp add`, user scope: Claude Code writes its own configuration.
fn register_with_claude_cli(cli: &Path, exe: &Path, dry_run: bool) -> Result<Outcome> {
    if dry_run {
        return Ok(Outcome::Planned);
    }
    let mut argv = vec![
        cli.to_str()
            .context("Claude CLI path is not UTF-8")?
            .to_owned(),
    ];
    argv.extend(["mcp", "add", "--scope", "user", "agentdocker", "--"].map(str::to_owned));
    argv.push(
        exe.to_str()
            .context("AgentDocker path is not UTF-8")?
            .to_owned(),
    );
    argv.extend(mcp_args("claude-code").into_iter().map(str::to_owned));
    let output = agentdocker_host::command::run(
        &std::env::current_dir()?,
        &argv,
        std::time::Duration::from_secs(30),
    )
    .with_context(|| format!("cannot run {}", cli.display()))?;
    if output.success {
        return Ok(Outcome::Added);
    }
    bail!(
        "`claude mcp add` failed; review the existing registration: {}",
        output.text.trim()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_refuses_reserved_registrations_attributed_to_another_runtime() {
        let exe = Path::new("/fixture/agentdocker");
        let json = r#"{"mcpServers":{"agentdocker":{"command":"agentdocker","args":["mcp","--runtime","codex"]}}}"#;
        assert!(json_edit(Path::new("settings.json"), Some(json), exe, "gemini-cli").is_err());
        let toml = "[mcp_servers.agentdocker]\ncommand = 'agentdocker'\nargs = ['mcp', '--runtime', 'gemini-cli']\n";
        assert!(toml_edit(Path::new("config.toml"), Some(toml), exe, "codex").is_err());
        assert!(
            json_edit(Path::new("settings.json"), Some(json), exe, "codex")
                .unwrap()
                .is_none()
        );
        assert!(
            toml_edit(Path::new("config.toml"), Some(toml), exe, "gemini-cli")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn configuration_edits_detect_changes_preserve_links_and_keep_private_backups() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let real = tmp.path().join("real.json");
        std::fs::write(&real, "original").unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        write_config(&path, Some("original"), "updated").unwrap();
        assert!(path.is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "updated");
        let backup = path.with_extension("agentdocker-backup");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "original");
        assert_eq!(
            std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(write_config(&path, Some("original"), "stale update").is_err());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "updated");
        write_config(&path, Some("updated"), "second").unwrap();
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "original",
            "first backup is never overwritten"
        );
        assert_eq!(
            std::fs::read_to_string(path.with_extension("agentdocker-backup.1")).unwrap(),
            "updated"
        );
    }

    #[test]
    fn disabled_or_malformed_mcp_entries_are_preserved_with_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for original in [
            "mcp_servers = 7\n",
            "[mcp_servers.agentdocker]\ncommand = \"agentdocker\"\nargs = [\"mcp\"]\nenabled = false\n",
        ] {
            std::fs::write(&path, original).unwrap();
            for dry_run in [true, false] {
                assert!(
                    register_toml(&path, Path::new("/opt/agentdocker"), "codex", dry_run).is_err()
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn claude_setup_creates_a_channel_capable_entry_and_preserves_existing_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude.json");
        let exe = Path::new("/opt/agentdocker");
        let original = r#"{"theme":"dark","mcpServers":{"other":{"command":"cat"}}}"#;
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            register_json(&path, exe, "claude-code", true).unwrap(),
            Outcome::Planned
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            register_json(&path, exe, "claude-code", false).unwrap(),
            Outcome::Added
        );
        let after = std::fs::read_to_string(&path).unwrap();
        let document: Value = serde_json::from_str(&after).unwrap();
        assert_eq!(
            document["mcpServers"]["agentdocker"]["args"],
            json!(["mcp", "--runtime", "claude-code", "--claude-channel"])
        );
        assert!(
            document["mcpServers"]["agentdocker"].get("env").is_none(),
            "startup opt-in is not enabled by setup"
        );
        assert_eq!(document["theme"], "dark");
        assert_eq!(document["mcpServers"]["other"]["command"], "cat");
        assert_eq!(
            register_json(&path, exe, "claude-code", false).unwrap(),
            Outcome::Present
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        // A prior plain entry remains the person's configuration, not an
        // implicit request to upgrade or rewrite their provider profile.
        let legacy = r#"{"mcpServers":{"agentdocker":{"command":"agentdocker","args":["mcp","--runtime","claude-code"]}}}"#;
        std::fs::write(&path, legacy).unwrap();
        assert_eq!(
            register_json(&path, exe, "claude-code", false).unwrap(),
            Outcome::Present
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
    }

    /// OpenCode's own shape: an `mcp` object, one command array, enabled;
    /// other settings kept, a second run changes nothing, a file with
    /// comments is refused, and detection agrees with what was written.
    /// Ordinary `setup opencode` writes the plugin beside the MCP entry,
    /// recognises its own copy on a second run and never overwrites an
    /// edited one; a preview writes nothing.
    #[test]
    fn opencode_setup_installs_the_plugin_and_keeps_an_edited_copy() {
        let temp = tempfile::tempdir().unwrap();
        let roots = agentdocker_host::runtimes::Roots {
            home: temp.path().to_path_buf(),
            ..agentdocker_host::runtimes::Roots::from_env()
        };
        let path = crate::opencode_plugin::path(&roots);
        let exe = Path::new("/usr/local/bin/agentdocker");
        let install = |dry_run| {
            install_document(
                "opencode",
                "AgentDocker plugin",
                &path,
                &crate::opencode_plugin::document(exe),
                crate::opencode_plugin::unmodified_install,
                "remove it",
                dry_run,
            )
        };
        install(true).unwrap();
        assert!(!path.exists(), "a preview writes nothing");
        install(false).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, crate::opencode_plugin::document(exe));
        install(false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
        let edited = written.replace("timeout: 5000", "timeout: 9000");
        std::fs::write(&path, &edited).unwrap();
        install(false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn opencode_registration_uses_its_own_shape_and_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".config/opencode/opencode.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"model":"anthropic/claude-sonnet-5","mcp":{"other":{"type":"remote","url":"https://x"}}}"#).unwrap();
        let exe = Path::new("/usr/local/bin/agentdocker");
        assert_eq!(
            register_opencode(&path, exe, false).unwrap(),
            Outcome::Added
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            written["model"], "anthropic/claude-sonnet-5",
            "other settings stay"
        );
        assert_eq!(written["mcp"]["other"]["url"], "https://x");
        assert_eq!(
            written["mcp"]["agentdocker"],
            json!({"type": "local", "command": ["/usr/local/bin/agentdocker", "mcp", "--runtime", "opencode"], "enabled": true})
        );
        assert_eq!(
            register_opencode(&path, exe, false).unwrap(),
            Outcome::Present
        );

        let spec = agentdocker_core::runtime::spec("opencode").unwrap();
        let roots = agentdocker_host::runtimes::Roots {
            home: dir.path().to_path_buf(),
            codex_home: None,
            claude_config_dir: None,
            path: vec![],
            install_dirs: vec![],
            desktop_dirs: vec![],
            app_dirs: vec![],
            browser_dirs: vec![],
            shell: None,
            versions: false,
            hook_stamps: None,
        };
        assert_eq!(
            agentdocker_host::runtimes::mcp_wiring(spec, &roots, "agentdocker"),
            agentdocker_core::runtime::Wiring::Wired
        );

        std::fs::write(&path, "// mine\n{\"mcp\": {}}\n").unwrap();
        assert!(
            register_opencode(&path, exe, false).is_err(),
            "comments are not ours to drop"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "// mine\n{\"mcp\": {}}\n"
        );
    }

    #[test]
    fn json_registration_is_idempotent_backed_up_and_dry_runnable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/mcp.json");
        let exe = Path::new("/opt/agentdocker");
        assert_eq!(
            register_json(&path, exe, "cursor", true).unwrap(),
            Outcome::Planned
        );
        assert!(!path.exists(), "dry run writes nothing");
        assert_eq!(
            register_json(&path, exe, "cursor", false).unwrap(),
            Outcome::Added
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            doc["mcpServers"]["agentdocker"]["command"],
            "/opt/agentdocker"
        );
        assert_eq!(doc["mcpServers"]["agentdocker"]["args"][2], "cursor");
        assert_eq!(
            register_json(&path, exe, "cursor", false).unwrap(),
            Outcome::Present
        );

        let other = tmp.path().join("settings.json");
        std::fs::write(
            &other,
            r#"{"theme":"dark","mcpServers":{"x":{"command":"y"}}}"#,
        )
        .unwrap();
        assert_eq!(
            register_json(&other, exe, "gemini-cli", false).unwrap(),
            Outcome::Added
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&other).unwrap()).unwrap();
        assert_eq!(doc["theme"], "dark", "the rest of the file survives");
        assert_eq!(doc["mcpServers"]["x"]["command"], "y");
        assert!(other.with_extension("agentdocker-backup").exists());
        // An entry under our key that runs something else is still the
        // user's: leave it, rather than overwrite it.
        let keyed = tmp.path().join("keyed.json");
        std::fs::write(
            &keyed,
            r#"{"mcpServers":{"agentdocker":{"command":"/my/wrapper"}}}"#,
        )
        .unwrap();
        assert!(register_json(&keyed, exe, "cursor", false).is_err());
        assert_eq!(
            std::fs::read_to_string(&keyed).unwrap(),
            r#"{"mcpServers":{"agentdocker":{"command":"/my/wrapper"}}}"#
        );
        // A name in some other field is a mention, not a registration.
        let mention = tmp.path().join("mention.json");
        std::fs::write(
            &mention,
            r#"{"mcpServers":{"notes":{"command":"cat","env":{"NOTE":"agentdocker"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            register_json(&mention, exe, "cursor", false).unwrap(),
            Outcome::Added
        );
        assert!(register_json(&tmp.path().join("bad.json"), exe, "x", false).is_ok());
        std::fs::write(tmp.path().join("list.json"), "[]").unwrap();
        assert!(register_json(&tmp.path().join("list.json"), exe, "x", false).is_err());
    }

    /// Docker Agent's registration is a toolset in the agent file the
    /// person names: added once to its default agent, previewed without a
    /// write, left alone when there, and refused for a file the editor
    /// cannot place it in rather than rewritten.
    #[test]
    fn docker_agent_registration_edits_the_named_agent_file_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("team.yaml");
        let exe = Path::new("/opt/agentdocker");
        let before = "agents:\n  root:\n    model: openai/gpt-5-mini\n    toolsets:\n      - type: filesystem\n  helper:\n    model: openai/gpt-5-mini\n";
        std::fs::write(&path, before).unwrap();
        let (outcome, target) = register_docker_agent(&path, exe, true).unwrap();
        assert_eq!(outcome, Outcome::Planned);
        assert_eq!(target.agent, "root");
        assert!(!target.harness && !target.lists_toolset);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a dry run writes nothing"
        );
        assert_eq!(
            register_docker_agent(&path, exe, false).unwrap().0,
            Outcome::Added
        );
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            after,
            "agents:\n  root:\n    model: openai/gpt-5-mini\n    toolsets:\n      - type: filesystem\n      - type: mcp\n        command: \"/opt/agentdocker\"\n        args: [\"mcp\", \"--runtime\", \"docker-agent\"]\n  helper:\n    model: openai/gpt-5-mini\n"
        );
        assert!(path.with_extension("agentdocker-backup").exists());
        let (outcome, target) = register_docker_agent(&path, exe, false).unwrap();
        assert_eq!(outcome, Outcome::Present);
        assert!(target.lists_toolset);
        assert_eq!(
            docker_agent_removal(&path, &after).unwrap().as_deref(),
            Some(before),
            "the removal is the exact reverse"
        );
        assert_eq!(docker_agent_removal(&path, before).unwrap(), None);
        // A harness agent is edited and said to ignore its toolsets.
        std::fs::write(
            &path,
            "agents:\n  coder:\n    harness:\n      type: claude-code\n",
        )
        .unwrap();
        let (outcome, target) = register_docker_agent(&path, exe, true).unwrap();
        assert_eq!(outcome, Outcome::Planned);
        assert!(target.harness);
        // A flow-written toolsets is refused with the reason, unchanged.
        let inline = "agents:\n  root:\n    toolsets: [{type: filesystem}]\n";
        std::fs::write(&path, inline).unwrap();
        let error = register_docker_agent(&path, exe, false).unwrap_err();
        assert!(format!("{error:#}").contains("inline"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), inline);
        assert!(register_docker_agent(&tmp.path().join("missing.yaml"), exe, true).is_err());
        assert!(ensure_agent_names_docker_agent(&["docker-agent".into()]).is_ok());
        assert!(ensure_agent_names_docker_agent(&[]).is_err());
        assert!(ensure_agent_names_docker_agent(&["codex".into(), "docker-agent".into()]).is_err());
    }

    #[test]
    fn toml_registration_appends_and_keeps_the_file_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let original = "[projects.\"/x\"]\ntrust_level = \"trusted\"\n";
        std::fs::write(&path, original).unwrap();
        let exe = Path::new("/opt/agentdocker");
        assert_eq!(
            register_toml(&path, exe, "codex", true).unwrap(),
            Outcome::Planned
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            register_toml(&path, exe, "codex", false).unwrap(),
            Outcome::Added
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with(original),
            "existing text untouched:\n{text}"
        );
        let table: toml::Table = text.parse().unwrap();
        assert_eq!(
            table["mcp_servers"]["agentdocker"]["command"].as_str(),
            Some("/opt/agentdocker")
        );
        assert_eq!(
            table["mcp_servers"]["agentdocker"]["args"][1].as_str(),
            Some("--runtime")
        );
        assert_eq!(
            register_toml(&path, exe, "codex", false).unwrap(),
            Outcome::Present
        );
        assert!(path.with_extension("agentdocker-backup").exists());
        // A table under our key is never appended twice: that is not even
        // valid TOML.
        let keyed = tmp.path().join("keyed.toml");
        std::fs::write(
            &keyed,
            "[mcp_servers.agentdocker]\ncommand = \"/my/wrapper\"\n",
        )
        .unwrap();
        assert!(register_toml(&keyed, exe, "codex", false).is_err());
        assert_eq!(
            std::fs::read_to_string(&keyed).unwrap(),
            "[mcp_servers.agentdocker]\ncommand = \"/my/wrapper\"\n"
        );
        let mention = tmp.path().join("mention.toml");
        std::fs::write(
            &mention,
            "[mcp_servers.notes]\ncommand = \"cat\"\nenv = { NOTE = \"agentdocker\" }\n",
        )
        .unwrap();
        assert_eq!(
            register_toml(&mention, exe, "codex", false).unwrap(),
            Outcome::Added
        );
        let fresh = tmp.path().join("new/config.toml");
        assert_eq!(
            register_toml(&fresh, exe, "codex", false).unwrap(),
            Outcome::Added
        );
        assert!(fresh.exists());
    }
}
