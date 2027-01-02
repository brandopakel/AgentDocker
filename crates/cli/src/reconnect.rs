//! `agentdocker reconnect <name>` and `agentdocker start`'s "Bring back" path.
//!
//! The new launch decides ownership. Interactive terminals reserve the
//! exact identity and launch locally. Detached callers leave it to agentd.

use std::collections::BTreeMap;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use agentdocker_core::identity::{
    ReconnectLookup, ReconnectMode, ReconnectSupport, RelaunchBlocker, can_bring_back,
    live_conversation_holder, reconnect_mode, reconnect_support, relaunch_record_blocker,
    resolve_reconnect_target, resumed_session_id,
};
use agentdocker_core::{AgentRecord, ProjectId, ProjectRef, ProjectSource, Request, Response};
use agentdocker_host::provider_input::{
    antigravity_recorded_program, codex_recorded_program, plan_antigravity_reconnect,
    plan_claude_reconnect, plan_codex_reconnect,
};
use agentdocker_host::runtimes::{self, Roots};
use anyhow::{Context, Result, anyhow, bail};

use crate::client::Client;

#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub detach: bool,
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
    pub agy: Option<PathBuf>,
}

/// Resolve the current working directory's [`ProjectId`] in the same id space
/// as the daemon's `all_agents` (preserving git fingerprints recorded by the
/// daemon without spawning git when a record already names this checkout root).
pub(crate) fn current_project_id(all_agents: &[AgentRecord]) -> Option<ProjectId> {
    let cwd = std::env::current_dir().ok()?;
    let mut discovered = agentdocker_host::project::discover(&cwd);
    if let Some(proj) = all_agents
        .iter()
        .filter_map(|a| a.project.as_ref())
        .find(|p| {
            p.root == discovered.root
                || agentdocker_host::project::canonical(&p.root) == discovered.root
        })
    {
        return Some(proj.id());
    }
    if matches!(discovered.source, ProjectSource::Git)
        && let Some(fp) = agentdocker_host::project::fingerprint(
            &discovered.root,
            std::time::Duration::from_secs(2),
        )
    {
        discovered.fingerprint = Some(fp);
    }
    Some(discovered.id())
}

fn ended_recency_key(
    record: &AgentRecord,
) -> (
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Utc>,
    &str,
) {
    (
        record.finished_at.unwrap_or(record.created_at),
        record.created_at,
        record.id.as_str(),
    )
}

fn ended_namesake_reconnect_command(
    live: &AgentRecord,
    all_agents: &[AgentRecord],
) -> Option<String> {
    let live_project = live.project.as_ref().map(ProjectRef::id);
    let mut candidates: Vec<&AgentRecord> = all_agents
        .iter()
        .filter(|other| {
            other.id != live.id
                && other.spec.name == live.spec.name
                && !other.status.is_live()
                && can_bring_back(other, all_agents)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let same_project: Vec<&AgentRecord> = candidates
        .iter()
        .copied()
        .filter(|other| other.project.as_ref().map(ProjectRef::id) == live_project)
        .collect();
    if !same_project.is_empty() {
        candidates = same_project;
    }
    candidates.sort_by(|a, b| ended_recency_key(b).cmp(&ended_recency_key(a)));
    candidates
        .first()
        .and_then(|ended| agentdocker_core::readiness::reconnect_command(ended, all_agents))
}

/// Resolve `reference` against all records (preferring the current checkout's
/// project, refusing live sessions with the live-session notice, and picking
/// the newest reconnectable ended namesake) and bring it back.
pub(crate) async fn run(client: &Client, reference: &str, options: Options) -> Result<()> {
    let all_agents = match client
        .call(&Request::List {
            all: true,
            project: None,
            labels: BTreeMap::new(),
        })
        .await?
    {
        Response::Agents { agents, .. } => agents,
        other => bail!("unexpected reply listing agents: {other:?}"),
    };

    let current_project = current_project_id(&all_agents);
    let empty_aliases = BTreeMap::new();
    let record = match resolve_reconnect_target(
        &all_agents,
        &empty_aliases,
        reference,
        current_project.as_ref(),
        cfg!(windows),
    ) {
        ReconnectLookup::Found(record) => record.clone(),
        ReconnectLookup::Ambiguous => {
            bail!(
                "ambiguous agent '{reference}': pass a longer id prefix (check `agentdocker ps --all`)"
            );
        }
        ReconnectLookup::NotFound => {
            // Fall back to `Inspect` so a retired alias id still resolves to its canonical record.
            match client
                .call(&Request::Inspect {
                    agent: reference.to_owned(),
                })
                .await
            {
                Ok(Response::Agent { agent }) => agent,
                _ => bail!("no agent matches '{reference}'"),
            }
        }
    };
    if record.status.is_live() {
        let ended_namesake_cmd = (reference == record.spec.name)
            .then(|| ended_namesake_reconnect_command(&record, &all_agents))
            .flatten();
        if agentdocker_core::readiness::claude_awaits_channel_consent(&record) {
            let notice = agentdocker_core::readiness::claude_prompt_for(&record);
            if let Some(cmd) = ended_namesake_cmd {
                bail!(
                    "{notice}\nTo bring back the ended {} session instead, run: {cmd}",
                    record.spec.name
                );
            }
            bail!("{notice}");
        }
        if let Some(cmd) = ended_namesake_cmd {
            let live_hint = if agentdocker_core::readiness::can_attach(&record) {
                format!(
                    "{} takes you to it",
                    agentdocker_core::readiness::attach_command(&record)
                )
            } else {
                "return to that session to use it".to_owned()
            };
            bail!(
                "{} is already live ({live_hint}). To bring back the ended {} session instead, run: {cmd}",
                record.spec.name,
                record.spec.name
            );
        }
        bail!(
            "{}",
            agentdocker_core::readiness::live_session_duplicate_message(&record)
        );
    }
    reconnect_record(
        client,
        record,
        &all_agents,
        current_project.as_ref(),
        options,
    )
    .await
}

/// Bring back a specific resolved ended record through the shared reconnect
/// mode rule. Used by both `agentdocker reconnect` and `agentdocker start`
/// ("Bring back").
pub(crate) async fn reconnect_record(
    client: &Client,
    record: AgentRecord,
    all_agents: &[AgentRecord],
    current_project: Option<&ProjectId>,
    options: Options,
) -> Result<()> {
    let interactive_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    reconnect_on(
        client,
        record,
        all_agents,
        current_project,
        options,
        interactive_tty,
    )
    .await
}

async fn reconnect_on(
    client: &Client,
    record: AgentRecord,
    all_agents: &[AgentRecord],
    current_project: Option<&ProjectId>,
    options: Options,
    interactive_tty: bool,
) -> Result<()> {
    let target =
        agentdocker_core::identity::reconnect_reference(&record, all_agents, cfg!(windows));
    let blocker = relaunch_record_blocker(&record);
    match &blocker {
        Some(RelaunchBlocker::UnsupportedRuntime(reason)) => bail!("{reason}"),
        Some(RelaunchBlocker::NotLocal) => {
            bail!("only a session on this host, outside a container, can be reconnected here");
        }
        _ => {}
    }
    if let Some(holder) = live_conversation_holder(&record, all_agents) {
        bail!(
            "{}",
            agentdocker_core::readiness::live_session_duplicate_message(holder)
        );
    }
    if let Some(blocker) = blocker {
        match blocker {
            RelaunchBlocker::UnsupportedRuntime(reason) => bail!("{reason}"),
            RelaunchBlocker::NotLocal => {
                bail!("only a session on this host, outside a container, can be reconnected here");
            }
            RelaunchBlocker::InputBindingPresent => {
                bail!("this session still has an input binding; release it first");
            }
            RelaunchBlocker::UncertainDelivery => {
                bail!(
                    "This session has unconfirmed messages. Run agentdocker inspect {target} and check which messages are still awaiting confirmation."
                );
            }
            RelaunchBlocker::MissingConversation => {
                bail!("this session has no conversation id to resume");
            }
            RelaunchBlocker::NonPlainConversation => {
                if record.spec.runtime == "claude-code" {
                    bail!("Claude reconnect needs its recorded conversation");
                }
                bail!("this session's conversation id is not a plain identifier");
            }
            RelaunchBlocker::InvalidCodexConversation => {
                bail!(
                    "Codex cannot open this saved conversation. Run agentdocker ps --all to choose another session."
                );
            }
            RelaunchBlocker::MissingWorkdir => {
                bail!("this session has no checkout to resume in");
            }
        }
    }
    let session = resumed_session_id(&record)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("this session has no conversation id to resume"))?;
    let workdir = record
        .spec
        .workdir
        .clone()
        .ok_or_else(|| anyhow!("this session has no checkout to resume in"))?;

    let mode = reconnect_mode(interactive_tty, options.detach);
    let now = chrono::Utc::now();
    let ended_when =
        agentdocker_core::journal::ago(now, record.finished_at.unwrap_or(record.last_seen));
    let outside_project = record.project.as_ref().and_then(|proj| {
        let differs = match current_project {
            Some(here) => proj.id() != *here,
            None => true,
        };
        differs.then(|| proj.root.display().to_string())
    });
    let announce = || match &outside_project {
        Some(dir) => eprintln!(
            "Bringing back {} ({}, in {dir}, ended {ended_when})",
            record.spec.name,
            record.id.short()
        ),
        None => eprintln!(
            "Bringing back {} ({}, ended {ended_when})",
            record.spec.name,
            record.id.short()
        ),
    };

    let me = std::env::current_exe().context("cannot find this executable")?;
    match record.spec.runtime.as_str() {
        "claude-code" => {
            let program = resolve_claude_program(&record.spec, options.claude);
            let mut plan = plan_claude_reconnect(&record, &session, &program, &me)
                .context("cannot reconstruct the Claude session launch")?;
            omit_agent_bypass(&mut plan.spec);
            announce();
            if plan.used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with Claude Code's defaults."
                );
            }
            if let Some(notice) = &plan.unmapped_model_notice {
                eprintln!("Note: {notice}");
            }
            let spec = plan.spec;
            match mode {
                ReconnectMode::ForegroundNative => {
                    let mut command = claude_terminal_command(client, &spec);
                    reserve_terminal(client, &record.id, spec).await?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::CommandExt as _;
                        Err(command.exec()).context("could not start Claude Code in this terminal")
                    }
                    #[cfg(not(unix))]
                    bail!("terminal reconnect is unavailable here")
                }
                ReconnectMode::SupervisedDetached => resume_supervised(client, &record, spec).await,
            }
        }
        "codex" => {
            let native_required = mode == ReconnectMode::ForegroundNative;
            let program = resolve_codex_program(&record.spec, options.codex, native_required)?;
            let mut plan = plan_codex_reconnect(&record, &session, &program, &me)
                .context("cannot reconstruct the Codex session launch")?;
            if !native_required {
                omit_agent_bypass(&mut plan.spec);
            }
            announce();
            if plan.used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with Codex's defaults."
                );
            }
            if let Some(notice) = &plan.unmapped_model_notice {
                eprintln!("Note: {notice}");
            }
            match mode {
                ReconnectMode::ForegroundNative => {
                    if !plan.rollout_permission_roots.is_empty() {
                        eprintln!(
                            "Note: saved permissions ({}) are restored from Codex's conversation.",
                            plan.rollout_permission_roots.join(", ")
                        );
                    }
                    let uuid = uuid::Uuid::parse_str(&session)
                        .context("Codex conversation id is not a valid UUID")?;
                    let profile = record
                        .spec
                        .env
                        .get("CODEX_HOME")
                        .map(PathBuf::from)
                        .or_else(|| {
                            record
                                .input_binding
                                .as_ref()
                                .or(record.retired_codex_input.as_deref())
                                .map(|bound| PathBuf::from(&bound.provider.profile))
                                .filter(|profile| profile.is_absolute())
                        });
                    let args = crate::codex_input::external::launch::Args::new(
                        program,
                        Some(record.spec.name.clone()),
                        plan.native_options,
                    )
                    .with_resume(Some(uuid))
                    .with_cwd(Some(workdir))
                    .with_profile(profile);
                    reserve_terminal(client, &record.id, plan.spec).await?;
                    use crate::codex_input::external::launch;
                    launch::run(client.clone(), args).await.map_err(|error| {
                        if error.is::<launch::SessionEnded>() || error.is::<launch::ReportedToLauncher>() {
                            error
                        } else {
                            anyhow!("Codex could not reopen this conversation and its messages. Run agentdocker inspect {target} and check the saved conversation and checkout.")
                        }
                    })
                }
                ReconnectMode::SupervisedDetached => {
                    resume_supervised(client, &record, plan.spec).await
                }
            }
        }
        "antigravity" => {
            let program = resolve_antigravity_program(&record.spec, options.agy)?;
            let mut plan = plan_antigravity_reconnect(&record, &session, &program, &me)
                .context("cannot reconstruct the Antigravity CLI session launch")?;
            if omit_agent_bypass(&mut plan.spec) {
                // The foreground path execs agy with the unwrapped argv.
                let sep = plan
                    .spec
                    .command
                    .iter()
                    .position(|arg| arg == "--")
                    .context("missing Antigravity argument separator")?;
                plan.agy_arguments = plan.spec.command[sep + 1..].to_vec();
            }
            announce();
            if plan.used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with the Antigravity CLI's defaults."
                );
            }
            if let Some(notice) = &plan.unmapped_model_notice {
                eprintln!("Note: {notice}");
            }
            match mode {
                ReconnectMode::ForegroundNative => {
                    let mut allow_tools = plan.allow_agentdocker_tools;
                    if allow_tools {
                        let in_agent = std::env::var_os("AGENTDOCKER_AGENT_ID")
                            .is_some_and(|v| !v.is_empty())
                            || !matches!(crate::sender::resolve(client, None).await, Ok(None));
                        if in_agent {
                            allow_tools = false;
                            notice_tool_approval(&record.spec.name);
                        }
                    }
                    crate::agy::run_reconnect(
                        client.clone(),
                        program,
                        workdir,
                        plan.agy_arguments,
                        allow_tools,
                        (record.id, plan.spec),
                    )
                    .await
                }
                ReconnectMode::SupervisedDetached => {
                    resume_supervised(client, &record, plan.spec).await
                }
            }
        }
        other => match reconnect_support(other) {
            ReconnectSupport::Unsupported(reason) => bail!("{reason}"),
            ReconnectSupport::Supported => {
                bail!("reconnect is not implemented for runtime '{other}'")
            }
        },
    }
}

fn omit_agent_bypass(spec: &mut agentdocker_core::AgentSpec) -> bool {
    if (std::env::var_os("AGENTDOCKER_AGENT_ID").is_some_and(|id| !id.is_empty())
        || crate::sender::ensure_person_offline(None).is_err())
        && spec.omit_reconnect_bypass()
    {
        eprintln!(
            "Only a person can bring back this session with full access. The bypass option was omitted."
        );
        return true;
    }
    false
}

fn notice_tool_approval(name: &str) {
    eprintln!(
        "Brought back without --allow-agentdocker-tools: only the person's own launch lets AgentDocker's tools run without asking, so {} will ask before it uses them.",
        crate::out::text::shown(name)
    );
}

/// No inherited agent or provider identity crosses exec. The socket selected
/// by this invocation takes precedence over anything saved by an old launch.
fn claude_terminal_command(
    client: &Client,
    spec: &agentdocker_core::AgentSpec,
) -> std::process::Command {
    let mut command = std::process::Command::new(&spec.command[0]);
    agentdocker_host::command::without_session(&mut command);
    command
        .args(&spec.command[1..])
        .current_dir(spec.workdir.as_ref().expect("validated checkout"))
        .envs(
            spec.env
                .iter()
                .filter(|(key, _)| !agentdocker_host::command::session_variable(key)),
        )
        .env(agentdocker_core::readiness::CLAUDE_CHANNEL_INPUT_ENV, "1")
        .env("AGENTDOCKER_SOCKET", client.socket_path())
        .env("AGENTDOCKER_HOME", agentdocker_host::dirs::home());
    for key in [
        "AGENTDOCKER_AGENT_ID",
        "AGENTDOCKER_AGENT_NAME",
        "AGENTDOCKER_TOKEN_FILE",
        "CODEX_THREAD_ID",
        "CLAUDECODE",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_PARENT_SESSION_ID",
        "CLAUDE_CODE_AGENT_ID",
        "CLAUDE_CODE_TEAM_NAME",
    ] {
        command.env_remove(key);
    }
    command
}

/// Keep the remote cause for exit status and display only its explanation.
#[derive(Debug)]
pub(crate) struct TerminalRefusal(String);

impl std::fmt::Display for TerminalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn terminal_refusal(error: anyhow::Error) -> anyhow::Error {
    let Some(remote) = error.downcast_ref::<crate::client::RemoteError>() else {
        return error.context("Cannot reach the daemon. Run agentdocker daemon status");
    };
    // Older daemons only signalled an unsupported request by this decode error.
    let line = if remote.code == agentdocker_core::ErrorCode::Invalid
        && remote
            .message
            .starts_with("malformed request: unknown variant `resume_terminal`")
    {
        "This daemon is too old for terminal reconnect. Run agentdocker daemon restart, then try again.".to_owned()
    } else {
        remote.message.lines().collect::<Vec<_>>().join(" ")
    };
    error.context(TerminalRefusal(line))
}

/// The old protocol can only create a supervised run. Never retry with it.
pub(crate) async fn reserve_terminal(
    client: &Client,
    id: &agentdocker_core::AgentId,
    spec: agentdocker_core::AgentSpec,
) -> Result<()> {
    let pid = std::process::id();
    let started_at = agentdocker_host::procinfo::start_time(pid)
        .context("cannot verify this terminal process's start time")?;
    let previous_name = spec.name.clone();
    let request = Request::ResumeTerminal {
        agent: id.clone(),
        spec,
        launcher: agentdocker_core::ProcessIdentity { pid, started_at },
    };
    match client.call(&request).await {
        Ok(Response::Agent { agent })
            if &agent.id == id
                && agent.terminal_reconnect
                && !agent.managed
                && agent.pid == Some(pid)
                && agent.process_started_at == Some(started_at)
                && agent.status == agentdocker_core::AgentStatus::Created =>
        {
            note_new_name(&previous_name, &agent.spec.name);
            Ok(())
        }
        Ok(_) => bail!(
            "the daemon did not reserve the requested terminal session. Check agentdocker ps --all"
        ),
        Err(error) => Err(terminal_refusal(error)),
    }
}

fn note_new_name(previous: &str, actual: &str) {
    if previous != actual && !previous.is_empty() {
        eprintln!(
            "{} is in use. This session is now {}.",
            crate::out::text::shown(previous),
            crate::out::text::shown(actual)
        );
    }
}

async fn resume_supervised(
    client: &Client,
    record: &AgentRecord,
    spec: agentdocker_core::AgentSpec,
) -> Result<()> {
    let channel_relaunch = record.spec.runtime == "claude-code"
        && agentdocker_core::readiness::claude_channel_flag_names_us(&spec.command);
    match client
        .call(&Request::ResumeSession {
            agent: record.id.to_string(),
            spec,
        })
        .await?
    {
        Response::Agent { agent } => {
            note_new_name(&record.spec.name, &agent.spec.name);
            if record.spec.runtime == "antigravity"
                && record.spec.allow_agentdocker_tools
                && !agent.spec.allow_agentdocker_tools
            {
                notice_tool_approval(&agent.spec.name);
            }
            println!("{}", agent.id);
            if channel_relaunch {
                eprintln!(
                    "{}",
                    agentdocker_core::readiness::claude_prompt_notice(
                        &agentdocker_core::readiness::attach_command(&agent),
                    )
                );
            } else {
                eprintln!(
                    "{}",
                    agentdocker_core::readiness::reconnected_attach_notice(&agent)
                );
            }
            Ok(())
        }
        other => bail!("unexpected reply to reconnect: {other:?}"),
    }
}

fn resolve_claude_program(
    spec: &agentdocker_core::AgentSpec,
    explicit: Option<PathBuf>,
) -> PathBuf {
    explicit
        .or_else(|| spec.command.first().map(PathBuf::from))
        .or_else(|| {
            let runtime = agentdocker_core::runtime::spec("claude-code")?;
            runtimes::find_cli(runtime, &Roots::from_env())
        })
        .unwrap_or_else(|| PathBuf::from("claude"))
}

fn resolve_codex_program(
    spec: &agentdocker_core::AgentSpec,
    explicit: Option<PathBuf>,
    native_required: bool,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if native_required && let Some(native) = agentdocker_host::codex_binary::native_codex(&path)
        {
            return Ok(native);
        }
        return Ok(path);
    }
    if let Some(recorded) = codex_recorded_program(spec) {
        let recorded_path = Path::new(recorded);
        if native_required {
            if let Some(native) = agentdocker_host::codex_binary::native_codex(recorded_path) {
                return Ok(native);
            }
            if recorded_path.is_file() {
                return Ok(recorded_path.to_path_buf());
            }
        } else {
            return Ok(recorded_path.to_path_buf());
        }
    }
    if native_required {
        match agentdocker_host::codex_binary::native_codex_on_path() {
            Ok(program) => Ok(program),
            Err(agentdocker_host::codex_binary::NotFound::Absent) => bail!(
                "no `codex` is on PATH; install Codex (`npm install -g @openai/codex`), or pass `--codex <path>`"
            ),
            Err(agentdocker_host::codex_binary::NotFound::Unrecognized(found)) => bail!(
                "{} is not Codex's own binary, npm entry point or npm shim; pass the native binary with `--codex <path>`",
                found.display()
            ),
        }
    } else {
        let runtime = agentdocker_core::runtime::spec("codex")
            .context("this build knows no Codex runtime")?;
        Ok(runtimes::find_cli(runtime, &Roots::from_env())
            .unwrap_or_else(|| PathBuf::from("codex")))
    }
}

fn resolve_antigravity_program(
    spec: &agentdocker_core::AgentSpec,
    explicit: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(recorded) = antigravity_recorded_program(spec) {
        let recorded_path = Path::new(recorded);
        if recorded_path.is_file() || recorded_path.components().count() == 1 {
            return Ok(recorded_path.to_path_buf());
        }
    }
    let runtime = agentdocker_core::runtime::spec("antigravity")
        .context("this build knows no Antigravity CLI")?;
    runtimes::find_cli(runtime, &Roots::from_env())
        .context("the Antigravity CLI (agy) is not on PATH; pass `--agy <path>`")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use agentdocker_core::{AgentSpec, AgentStatus};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    #[test]
    fn claude_exec_uses_the_selected_channel_checkout_and_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("selected.sock");
        let client = Client::new(Some(socket.clone()));
        let previous = AgentSpec {
            runtime: "claude-code".into(),
            workdir: Some(dir.path().to_owned()),
            command: vec!["claude".into(), "--".into(), "old prompt".into()],
            env: [
                ("AGENTDOCKER_SOCKET".into(), "old".into()),
                ("CLAUDE_CONFIG_DIR".into(), "profile".into()),
                ("CLAUDE_CODE_MESSAGING_TOKEN".into(), "stale".into()),
            ]
            .into(),
            ..Default::default()
        };
        let previous = AgentRecord::new(previous, false, chrono::Utc::now());
        let me = std::env::current_exe().unwrap();
        let spec = agentdocker_host::provider_input::reconnect_claude(
            &previous,
            "selected",
            Path::new("claude"),
            &me,
        )
        .unwrap();
        let cmd = claude_terminal_command(&client, &spec);
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args.iter().filter(|a| **a == "--resume").count(), 1);
        assert!(args.windows(2).any(|w| w == ["--resume", "selected"]));
        assert!(!args.contains(&"old prompt"));
        assert!(agentdocker_core::readiness::claude_channel_flag_names_us(
            &spec.command
        ));
        let env = cmd.get_envs().collect::<BTreeMap<_, _>>();
        let value = |key: &str| env.get(std::ffi::OsStr::new(key)).copied().flatten();
        assert_eq!(value("AGENTDOCKER_SOCKET"), Some(socket.as_os_str()));
        assert_eq!(
            value("AGENTDOCKER_HOME"),
            Some(agentdocker_host::dirs::home().as_os_str())
        );
        assert_eq!(
            value("AGENTDOCKER_CLAUDE_CHANNEL_INPUT"),
            Some("1".as_ref())
        );
        assert_eq!(value("CLAUDE_CONFIG_DIR"), Some("profile".as_ref()));
        for key in [
            "AGENTDOCKER_AGENT_ID",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_TOKEN",
        ] {
            assert_eq!(value(key), None);
        }
    }

    #[test]
    fn terminal_refusal_keeps_the_daemons_reason_and_exit_class() {
        use agentdocker_core::ErrorCode;
        for (code, reason) in [
            (
                ErrorCode::Conflict,
                "The session is still running. Exit it first.",
            ),
            (
                ErrorCode::Forbidden,
                "Only the person can bring this session back.",
            ),
            (
                ErrorCode::Invalid,
                "The checkout for message delivery is gone.",
            ),
        ] {
            let expected = crate::client::exit_code(&code);
            let error = terminal_refusal(
                crate::client::RemoteError {
                    code,
                    message: reason.into(),
                    details: Some(json!({"internal":"not for the terminal"})),
                }
                .into(),
            );
            assert_eq!(error.to_string(), reason);
            assert_eq!(crate::client::exit_code_for(&error), expected);
            assert!(error.downcast_ref::<TerminalRefusal>().is_some());
        }
    }

    #[tokio::test]
    async fn only_detached_and_non_terminal_callers_use_resume_session_even_with_an_old_daemon() {
        let root = tempfile::Builder::new()
            .prefix("ad-recon-attach-")
            .tempdir_in("/tmp")
            .unwrap();

        let mut spec = AgentSpec {
            name: "claude-rev".into(),
            runtime: "claude-code".into(),
            command: vec![
                "recorded-claude".into(),
                "--permission-mode".into(),
                "dontAsk".into(),
                "--".into(),
                "private initial prompt".into(),
            ],
            workdir: Some(root.path().to_path_buf()),
            tty: true,
            ..Default::default()
        };
        spec.labels
            .insert("session_id".into(), "claude-conv-1".into());
        let mut ended = AgentRecord::new(spec, true, chrono::Utc::now());
        ended.status = AgentStatus::Exited { code: Some(0) };

        let mut resumed = ended.clone();
        resumed.status = AgentStatus::Running;

        for (interactive, detach) in [(false, false), (true, true), (true, false)] {
            let foreground = interactive && !detach;
            let sock = root.path().join(format!("{interactive}-{detach}.sock"));
            let listener = UnixListener::bind(&sock).unwrap();
            listener.set_nonblocking(true).unwrap();
            let reply_record = resumed.clone();
            let server = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "client did not connect");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("accept failed: {err}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let response = if foreground {
                    json!({"type":"error","code":"invalid","message":"malformed request: unknown variant `resume_terminal`"})
                } else {
                    json!({"type":"agent", "agent":reply_record})
                };
                writeln!(stream, "{response}").unwrap();
                req
            });

            let client = Client::new(Some(sock.clone())).with_start_timeout(None);
            let result = reconnect_on(
                &client,
                ended.clone(),
                std::slice::from_ref(&ended),
                None,
                Options {
                    detach,
                    ..Default::default()
                },
                interactive,
            )
            .await;
            let req = server.join().unwrap();
            if foreground {
                assert_eq!(req["op"], "resume_terminal");
                let message = result.unwrap_err().to_string();
                assert!(message.contains("agentdocker daemon restart"), "{message}");
            } else {
                result.unwrap();
                assert_eq!(req["op"], "resume_session");
            }
            assert_eq!(req["agent"], ended.id.as_str());
            let cmd = req["spec"]["command"].as_array().unwrap();
            assert!(
                cmd.windows(2)
                    .any(|w| w[0] == "--resume" && w[1] == "claude-conv-1")
            );
            assert!(!req.to_string().contains("private initial prompt"));
            assert_eq!(
                req["spec"]["env"][agentdocker_core::readiness::CLAUDE_CHANNEL_INPUT_ENV],
                "1"
            );
        }
    }

    /// `reconnect_on` (shared by `agentdocker reconnect` and `agentdocker start`
    /// -> Bring back) restores each session's own reported model in both
    /// detached (`ResumeSession`) and interactive (`ResumeTerminal`) paths.
    #[tokio::test]
    async fn reconnect_and_bring_back_share_active_model_restoration_in_both_orders() {
        use agentdocker_core::evidence::{ReportSource, ReportedModel};

        let root = tempfile::Builder::new()
            .prefix("ad-recon-model-")
            .tempdir_in("/tmp")
            .unwrap();
        let empty_claude_cfg = root.path().join("empty-claude-cfg");
        let empty_claude_cfg_str = empty_claude_cfg.to_string_lossy().into_owned();
        let now = chrono::Utc::now();
        let make = |name: &str, sid: &str, model: &str| {
            let mut spec = AgentSpec {
                name: name.into(),
                runtime: "claude-code".into(),
                command: vec!["recorded-claude".into()],
                workdir: Some(root.path().to_path_buf()),
                tty: true,
                ..Default::default()
            };
            spec.env
                .insert("CLAUDE_CONFIG_DIR".into(), empty_claude_cfg_str.clone());
            spec.labels.insert("session_id".into(), sid.into());
            let mut rec = AgentRecord::new(spec, false, now);
            rec.status = AgentStatus::Exited { code: Some(0) };
            rec.reported_model = Some(ReportedModel {
                model: model.into(),
                session: sid.into(),
                turn: "m-1".into(),
                observed_at: now,
                source: ReportSource::ClaudeHook,
            });
            rec
        };
        let first_rec = make("product", "sess-product", "claude-sonnet-4-6");
        let second_rec = make("reviewer", "sess-reviewer", "claude-opus-4-6");
        let all = [first_rec.clone(), second_rec.clone()];

        for (order_idx, pair) in [[&first_rec, &second_rec], [&second_rec, &first_rec]]
            .iter()
            .enumerate()
        {
            for (item_idx, rec) in pair.iter().enumerate() {
                let sock = root
                    .path()
                    .join(format!("bring-back-{order_idx}-{item_idx}.sock"));
                let listener = UnixListener::bind(&sock).unwrap();
                let mut reply = (*rec).clone();
                reply.status = AgentStatus::Running;
                let server = std::thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({"type": "agent", "agent": reply});
                    writeln!(stream, "{resp}").unwrap();
                    req
                });
                let client = Client::new(Some(sock)).with_start_timeout(None);
                reconnect_on(
                    &client,
                    (*rec).clone(),
                    &all,
                    None,
                    Options {
                        detach: true,
                        ..Default::default()
                    },
                    false,
                )
                .await
                .unwrap();
                let req = server.join().unwrap();
                let expected = rec.reported_model.as_ref().unwrap().model.as_str();
                assert_eq!(req["op"], "resume_session");
                assert_eq!(req["spec"]["model"], expected);
                let cmd: Vec<&str> = req["spec"]["command"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
                assert_eq!(cmd.iter().filter(|&&w| w == "--model").count(), 1);
                assert!(cmd.windows(2).any(|w| w == ["--model", expected]));
            }
        }
    }
}
