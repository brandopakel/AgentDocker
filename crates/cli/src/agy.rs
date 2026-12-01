//! `agentdocker agy`: the Antigravity CLI started in this terminal, armed
//! to stand by at the end of each turn its model finishes
//! ([`agentdocker_core::agent::Standby`]). It checks that the CLI's hooks
//! are set up with room for a standby, tells the daemon that the session
//! about to start in this process is the person's launch to stand by, says
//! in the terminal how to have the prompt back, and becomes the CLI: the
//! same process, which the session registers from.

use anyhow::{Context, Result, bail, ensure};

use crate::client::Client;
use crate::hooks::antigravity;
use agentdocker_core::{HUMAN, Request};

#[derive(clap::Args)]
pub struct Args {
    /// How long each standby waits for a message (`30m`, `90s`; at most
    /// 59m30s), or `off` to start the CLI without one.
    #[arg(long, value_name = "DURATION|off", default_value = "30m", value_parser = crate::parse_standby)]
    standby: u64,
    /// Let AgentDocker's own MCP tools run without agy asking each time,
    /// for this session alone: agy's rule `mcp(agentdocker/*)` in its
    /// session-only settings. Off unless you give it; never shell commands
    /// or another server, and none of agy's files written. Only from your
    /// own terminal: an agent cannot give it.
    #[arg(long)]
    allow_agentdocker_tools: bool,
    /// The Antigravity CLI's own options, after `--`.
    #[arg(last = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
}

pub async fn run(client: Client, args: Args) -> Result<()> {
    let spec = agentdocker_core::runtime::spec(antigravity::RUNTIME)
        .context("this build knows no Antigravity CLI")?;
    ensure!(
        agentdocker_host::runtimes::hooks_supported(spec),
        "the Antigravity CLI's hooks are not installed on Windows, so a session there cannot stand by"
    );
    let roots = agentdocker_host::runtimes::Roots::from_env();
    let program = agentdocker_host::runtimes::find_cli(spec, &roots)
        .context("the Antigravity CLI (agy) is not on PATH")?;
    if args.standby > 0 {
        // A standby the CLI kills at the hook's timeout loses its answer:
        // the hooks must be set up with room for one.
        let room = antigravity::installed_stop_timeout(&roots.home).or_else(|| {
            // A trusted workspace's own hooks file.
            let here = std::env::current_dir().ok()?;
            antigravity::stop_timeout_in(&here.join(".agents"))
        });
        ensure!(
            room.is_some_and(|seconds| {
                seconds >= agentdocker_core::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS
            }),
            "the Antigravity CLI's hooks are not set up with room for a standby: run `agentdocker setup antigravity` first"
        );
    }
    let mut arguments = args.arguments;
    if args.allow_agentdocker_tools {
        ensure!(
            std::env::var_os("AGENTDOCKER_AGENT_ID").is_none_or(|value| value.is_empty())
                && crate::sender::resolve(&client, None).await?.is_none(),
            "an agent cannot allow AgentDocker's tools for a session: only the person, from their own terminal"
        );
        ensure!(
            !arguments
                .iter()
                .any(|word| word == "--settings" || word.starts_with("--settings=")),
            "these options pass their own --settings, which AgentDocker's for the session would replace: give one or the other"
        );
        let person = agentdocker_host::runtimes::antigravity_person_settings(&roots.home).map_err(
            |why| anyhow::anyhow!("the Antigravity CLI's settings cannot be read: {why}"),
        )?;
        if let Some(settings) = agentdocker_core::runtime::antigravity_settings(&person, None, true)
        {
            arguments.splice(0..0, ["--settings".to_owned(), settings.to_string()]);
        }
    }
    if args.standby > 0 {
        let pid = std::process::id();
        let born = agentdocker_host::procinfo::start_time(pid)
            .context("this process's start cannot be read")?;
        client
            .call(&Request::StandbyLaunch {
                agent: HUMAN.into(),
                pid,
                born,
                bound_secs: args.standby,
            })
            .await?;
        eprintln!(
            "AgentDocker: this session stands by for messages for up to {} at the end of each turn. Press Esc to have the prompt back at once; a line you type ends a standby too.",
            crate::format::span_secs(args.standby)
        );
    }
    if args.allow_agentdocker_tools {
        eprintln!(
            "AgentDocker: its own tools run without agy asking in this session, as you allowed; agy's own settings are not changed."
        );
    }
    exec(&program, &arguments)
}

/// What a person starting a card on an Antigravity CLI session is told: how
/// long it stands by and what reaches it after, whether its worktree was
/// trusted for it, and what agy asks them.
pub fn card_session_notes(agent: &agentdocker_core::AgentRecord) -> Vec<String> {
    let name = &agent.spec.name;
    let mut notes = vec![format!(
        "It stands by for messages for up to {} after each turn; past that, nothing reaches it until someone types at its prompt (`agentdocker attach {name}`).",
        crate::format::span_secs(agentdocker_core::agent::STANDBY_MAX_SECS)
    )];
    let settings = agent
        .spec
        .command
        .iter()
        .position(|word| word == "--settings")
        .and_then(|at| agent.spec.command.get(at + 1))
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let trusted = settings
        .as_ref()
        .zip(agent.spec.workdir.as_deref())
        .is_some_and(|(settings, workdir)| {
            agentdocker_host::runtimes::antigravity_trusts(settings, workdir)
        });
    if trusted && let Some(workdir) = &agent.spec.workdir {
        notes.push(format!(
            "Its worktree {} is trusted for this session alone, as a checkout of a project agy trusts; agy's own settings are not changed.",
            workdir.display()
        ));
    }
    notes.push(if agent.spec.allow_agentdocker_tools {
        "AgentDocker's own tools run without agy asking in this session, as you allowed.".to_owned()
    } else {
        format!(
            "agy asks before it runs an agentdocker command or one of AgentDocker's tools: answer in its terminal (`agentdocker attach {name}`), or allow them in agy."
        )
    });
    notes
}

#[cfg(unix)]
fn exec(program: &std::path::Path, arguments: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let error = std::process::Command::new(program).args(arguments).exec();
    bail!("cannot start {}: {error}", program.display())
}

#[cfg(not(unix))]
fn exec(_: &std::path::Path, _: &[String]) -> Result<()> {
    bail!("the Antigravity CLI is started this way only on macOS and Linux")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{AgentRecord, AgentSpec};

    /// The card start notes tell the person the standby bound, whether
    /// its worktree was trusted for the session alone, and whether the
    /// permission opt-in is in force.
    #[test]
    fn card_session_notes_name_standby_trust_and_permission_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let canonical = std::fs::canonicalize(&worktree).unwrap();
        let settings = serde_json::json!({
            "trustedWorkspaces": [canonical.to_string_lossy()],
        })
        .to_string();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "antigravity-ad-1".into(),
                runtime: antigravity::RUNTIME.into(),
                workdir: Some(worktree),
                command: vec!["/bin/agy".into(), "--settings".into(), settings],
                ..AgentSpec::default()
            },
            true,
            chrono::Utc::now(),
        );
        let notes = card_session_notes(&agent);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(
            notes[0].contains("59m") && notes[0].contains("agentdocker attach antigravity-ad-1"),
            "{notes:?}"
        );
        assert!(notes[1].contains("trusted for this session alone"));
        assert!(notes[2].contains("agy asks before"));

        agent.spec.allow_agentdocker_tools = true;
        agent.spec.workdir = Some(dir.path().join("missing-other"));
        agent.spec.command = vec![
            "/bin/agy".into(),
            "--settings".into(),
            r#"{"trustedWorkspaces":["/no/such/path"]}"#.into(),
        ];
        let notes = card_session_notes(&agent);
        assert_eq!(
            notes.len(),
            2,
            "unmatched missing paths are never equal: {notes:?}"
        );
        assert!(notes[1].contains("without agy asking"));
    }
}
