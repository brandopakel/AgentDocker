//! `agentdocker reconnect <name>` and `agentdocker start`'s "Bring back" path.
//!
//! One decision rule ([`agentdocker_core::identity::reconnect_mode`]) chooses
//! between:
//! - foreground native live-channel launch (`codex-native` or `agentdocker agy`)
//!   for unmanaged Codex / Antigravity sessions on an interactive terminal,
//!   folding back into the same record, name, role, cards, and queue;
//! - daemon-supervised `Request::ResumeSession` followed immediately by
//!   `attach` for Claude Code and previously supervised records on an
//!   interactive terminal; and
//! - daemon-supervised `Request::ResumeSession` only (printing bare `<id>` on
//!   stdout and an attach hint on stderr) for `--detach` or non-TTY callers.

use std::collections::BTreeMap;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use agentdocker_core::identity::{
    ReconnectLookup, ReconnectMode, ReconnectSupport, live_conversation_holder, reconnect_mode,
    reconnect_support, resolve_reconnect_target, resumed_session_id,
};
use agentdocker_core::{AgentRecord, Request, Response};
use agentdocker_host::provider_input::{
    antigravity_recorded_program, codex_recorded_program, plan_antigravity_reconnect,
    plan_codex_reconnect, reconnect_claude,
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

    let current_project = std::env::current_dir()
        .ok()
        .map(|cwd| agentdocker_host::project::discover(&cwd).id());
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
        if agentdocker_core::readiness::claude_awaits_channel_consent(&record) {
            bail!(
                "{}",
                agentdocker_core::readiness::claude_prompt_notice(
                    &agentdocker_core::readiness::attach_command(&record),
                )
            );
        }
        bail!(
            "{}",
            agentdocker_core::readiness::live_session_duplicate_message(&record)
        );
    }
    reconnect_record(client, record, &all_agents, options).await
}

/// Bring back a specific resolved ended record through the shared reconnect
/// mode rule. Used by both `agentdocker reconnect` and `agentdocker start`
/// ("Bring back").
pub(crate) async fn reconnect_record(
    client: &Client,
    record: AgentRecord,
    all_agents: &[AgentRecord],
    options: Options,
) -> Result<()> {
    if let ReconnectSupport::Unsupported(reason) = reconnect_support(&record.spec.runtime) {
        bail!("{reason}");
    }
    if record.host != "local" || record.container.is_some() {
        bail!("only a session on this host, outside a container, can be reconnected here");
    }
    if let Some(holder) = live_conversation_holder(&record, all_agents) {
        bail!(
            "{}",
            agentdocker_core::readiness::live_session_duplicate_message(holder)
        );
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

    let interactive_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mode = reconnect_mode(&record, interactive_tty, options.detach);
    let now = chrono::Utc::now();
    let ended_when =
        agentdocker_core::journal::ago(now, record.finished_at.unwrap_or(record.last_seen));
    let announce = || {
        eprintln!(
            "Bringing back {} ({}, ended {ended_when})",
            record.spec.name,
            record.id.short()
        );
    };

    let me = std::env::current_exe().context("cannot find this executable")?;
    match record.spec.runtime.as_str() {
        "claude-code" => {
            let used_defaults = record.spec.command.is_empty();
            let program = resolve_claude_program(&record.spec, options.claude);
            let spec = reconnect_claude(&record.spec, &session, &program, &me)
                .context("cannot reconstruct the Claude session launch")?;
            announce();
            if used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with Claude Code's defaults."
                );
            }
            resume_supervised(client, &record, spec, mode, true).await
        }
        "codex" => {
            let native_required = mode == ReconnectMode::ForegroundNative;
            let program = resolve_codex_program(&record.spec, options.codex, native_required)?;
            let plan = plan_codex_reconnect(&record.spec, &session, &program, &me)
                .context("cannot reconstruct the Codex session launch")?;
            announce();
            if plan.used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with Codex's defaults."
                );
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
                    let profile = record.spec.env.get("CODEX_HOME").map(PathBuf::from);
                    let args = crate::codex_input::external::launch::Args::new(
                        program,
                        Some(record.spec.name.clone()),
                        plan.native_options,
                    )
                    .with_resume(Some(uuid))
                    .with_cwd(Some(workdir))
                    .with_profile(profile);
                    crate::codex_input::external::launch::run(client.clone(), args).await
                }
                ReconnectMode::SupervisedAttach | ReconnectMode::SupervisedDetached => {
                    resume_supervised(client, &record, plan.spec, mode, false).await
                }
            }
        }
        "antigravity" => {
            let program = resolve_antigravity_program(&record.spec, options.agy)?;
            let plan = plan_antigravity_reconnect(&record.spec, &session, &program, &me)
                .context("cannot reconstruct the Antigravity CLI session launch")?;
            announce();
            if plan.used_defaults {
                eprintln!(
                    "Note: no launch options were recorded for this session; bringing it back with the Antigravity CLI's defaults."
                );
            }
            match mode {
                ReconnectMode::ForegroundNative => {
                    crate::agy::run_reconnect(
                        client.clone(),
                        program,
                        workdir,
                        plan.agy_arguments,
                        plan.allow_agentdocker_tools,
                    )
                    .await
                }
                ReconnectMode::SupervisedAttach | ReconnectMode::SupervisedDetached => {
                    resume_supervised(client, &record, plan.spec, mode, false).await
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

async fn resume_supervised(
    client: &Client,
    record: &AgentRecord,
    spec: agentdocker_core::AgentSpec,
    mode: ReconnectMode,
    is_claude: bool,
) -> Result<()> {
    let channel_relaunch =
        is_claude && agentdocker_core::readiness::claude_channel_flag_names_us(&spec.command);
    match client
        .call(&Request::ResumeSession {
            agent: record.id.to_string(),
            spec,
        })
        .await?
    {
        Response::Agent { agent } => match mode {
            ReconnectMode::SupervisedAttach => {
                crate::attach::run(client, &agent.id.to_string()).await
            }
            ReconnectMode::SupervisedDetached | ReconnectMode::ForegroundNative => {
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
        },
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
