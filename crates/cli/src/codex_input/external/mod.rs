//! Feed an existing Codex CLI through its native queue without resuming it.
mod answers;
mod availability;
mod birth;
mod bootstrap;
mod control;
mod history;
mod hook_receipts;
pub mod hooks;
pub mod launch;
mod ledger;
mod local;
mod queued_start;
mod receipts;
mod remote;
pub mod resolve;
mod resume;
#[cfg(test)]
mod testing;
pub mod upgrade;
pub use bootstrap::{ensure_started, ensure_started_control};

use super::{call, transport::Provider};
use crate::client::Client;
use agentdocker_core::{
    AgentRecord, Envelope, InputReceipt, InputReport, ProcessIdentity, ProviderGeneration,
    ReceivedInput, Request, Response,
};
use agentdocker_host::{dirs, procinfo};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use ledger::{Binding, Ledger, Phase};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(clap::Args)]
pub struct Args {
    /// Canonical AgentDocker record ID for the verified provider session.
    #[arg(help = "Verified agent record ID", long_help)]
    #[arg(long)]
    pub agent: String,
    /// Existing Codex provider process ID; the receiver never starts that session.
    #[arg(help = "Process ID of the running Codex instance", long_help)]
    #[arg(long)]
    pub pid: u32,
    /// Exact provider process birth in RFC3339 format.
    #[arg(long)]
    pub started_at: DateTime<Utc>,
    /// Persisted Codex conversation ID verified by the provider hook.
    #[arg(help = "Verified Codex conversation ID", long_help)]
    #[arg(long)]
    pub thread: String,
    /// Absolute path to the existing provider configuration profile.
    #[arg(help = "Absolute path to the provider profile", long_help)]
    #[arg(long)]
    pub profile: PathBuf,
    /// Absolute physical checkout path for the verified provider session.
    #[arg(help = "Physical path to the verified checkout", long_help)]
    #[arg(long)]
    pub cwd: PathBuf,
    /// Absolute path to the existing provider executable.
    #[arg(help = "Absolute path to the provider executable", long_help)]
    #[arg(long)]
    pub program: PathBuf,
    /// A verified prior binding to this persisted conversation.
    #[arg(help = "Verified prior binding for the conversation", long_help)]
    #[arg(long)]
    pub predecessor: Option<String>,
    /// Private exact-generation app-server record (owned-launch integration).
    #[arg(long, hide = true)]
    pub app_server_record: Option<PathBuf>,
    /// The conversation runs in the profile's shared app-server: deliver
    /// through its control socket, never a private server.
    #[arg(long, hide = true, conflicts_with = "app_server_record")]
    pub control: bool,
}

fn alive(binding: &Binding) -> bool {
    procinfo::start_time(binding.provider.process.pid) == Some(binding.provider.process.started_at)
}

/// A dedicated app-server may host MCP for its native TUI. Verify its private
/// capability and ledger against daemon ownership before attributing a call.
pub(crate) fn verify_mcp_host(
    agent: &AgentRecord,
    host: &ProcessIdentity,
    executable: &Path,
    cwd: &Path,
) -> Result<()> {
    let accepted = agent
        .input_binding
        .as_ref()
        .context("Codex MCP host has no accepted native binding")?;
    let (binding, _) = ledger::upgrade_credential(&dirs::home(), agent.id.as_str(), accepted)?;
    let descriptor = binding
        .remote
        .as_ref()
        .context("Codex MCP host is not bound to a dedicated native server")?;
    remote::verify_mcp_host(descriptor, &binding, host, executable, cwd)
}

async fn identity(client: &Client, binding: &Binding) -> Result<AgentRecord> {
    let Response::Agent { agent } = call(
        client,
        Request::Inspect {
            agent: binding.agent.clone(),
        },
    )
    .await?
    else {
        bail!("native queue agent is unavailable");
    };
    ensure!(
        agent.id.as_str() == binding.agent
            && agent.spec.runtime == "codex"
            && !agent.managed
            && agent.status.is_live()
            && agent.pid == Some(binding.provider.process.pid)
            && agent.process_started_at == Some(binding.provider.process.started_at)
            && agent.spec.labels.get("session_id") == Some(&binding.provider.session)
            && agent
                .spec
                .workdir
                .as_ref()
                .and_then(|p| p.canonicalize().ok())
                .as_ref()
                == Some(&binding.cwd)
            && alive(binding),
        "native queue requires the exact registered live Codex conversation"
    );
    Ok(agent)
}

async fn report(client: &Client, ledger: &Ledger, mut report: InputReport) -> Result<()> {
    if let InputReport::Paused { retained, reason } = &mut report
        && ledger.phase() == ledger::Phase::HookOffered
        && let Some(attempt) = &ledger.record().attempt
    {
        *retained = Some(attempt.message.clone().into());
        *reason = unsettled(ledger::Phase::HookOffered).into();
    }
    let binding = &ledger.record().binding;
    ensure!(
        matches!(
            call(
                client,
                Request::ReportInput {
                    agent: binding.agent.clone(),
                    process_started_at: binding.provider.process.started_at,
                    observed_at: Utc::now(),
                    report,
                    token: Some(ledger.record().token.clone())
                }
            )
            .await?,
            Response::Ok
        ),
        "native input status report refused"
    );
    Ok(())
}

async fn queue(
    client: &Client,
    ledger: &Ledger,
    acknowledge: Vec<agentdocker_core::MessageId>,
) -> Result<(Vec<Envelope>, Vec<agentdocker_core::MessageId>, bool)> {
    match call(
        client,
        Request::ProviderInbox {
            agent: ledger.record().binding.agent.clone(),
            acknowledge,
            token: Some(ledger.record().token.clone()),
        },
    )
    .await?
    {
        Response::InputBatch {
            agent,
            messages,
            uncertain,
            answers_routed,
        } if agent.as_str() == ledger.record().binding.agent => Ok((
            agentdocker_core::message::order_inbox_for_read(&messages, |_| false),
            uncertain,
            answers_routed,
        )),
        Response::InputWaiting { .. } => Ok((Vec::new(), Vec::new(), false)),
        _ => bail!("native input controller no longer owns this queue"),
    }
}

async fn acknowledge(client: &Client, ledger: &mut Ledger) -> Result<()> {
    let attempt = ledger
        .record()
        .attempt
        .as_ref()
        .context("no native input to acknowledge")?;
    let receipt = attempt
        .receipt
        .as_ref()
        .context("native input lacks provider receipt")?;
    let message = attempt.message.clone();
    report(
        client,
        ledger,
        InputReport::Received {
            input: ReceivedInput {
                messages: vec![message.clone().into()],
                receipt: InputReceipt::Codex {
                    thread: receipt.thread.clone(),
                    turn: receipt.turn.clone(),
                    item: receipt.item.clone(),
                },
            },
        },
    )
    .await?;
    queue(client, ledger, vec![message.into()]).await?;
    ledger.acknowledge()
}

async fn verify_provider(provider: &mut Provider, binding: &Binding) -> Result<()> {
    verify_provider_with_birth(provider, binding, false).await
}

async fn verify_provider_with_birth(
    provider: &mut Provider,
    binding: &Binding,
    pristine: bool,
) -> Result<()> {
    let initialized = provider.initialize().await?;
    super::transport::check_supported(&initialized)?;
    if binding.remote.is_some() || binding.control {
        ensure!(
            initialized["codexHome"]
                .as_str()
                .and_then(|p| Path::new(p).canonicalize().ok())
                == Some(PathBuf::from(&binding.provider.profile)),
            "native server initialized with a different provider profile"
        );
    }
    if binding.control {
        control::hosts(provider, &binding.provider.session).await?;
    }
    let value = provider
        .request(
            "thread/read",
            json!({"threadId":binding.provider.session,"includeTurns":false}),
        )
        .await?;
    ensure!(
        value["thread"]["id"].as_str() == Some(&binding.provider.session)
            && value["thread"]["cwd"]
                .as_str()
                .and_then(|p| Path::new(p).canonicalize().ok())
                .as_ref()
                == Some(&binding.cwd),
        "provider conversation does not match the verified hook checkout"
    );
    provider
        .request(
            "thread/queue/list",
            json!({"threadId":binding.provider.session,"limit":1}),
        )
        .await
        .context("this Codex version does not expose the native input queue")?;
    // These are read-only calls. In particular, never thread/resume or turn/start:
    // the original TUI owns its lifecycle, draft, tools and permission prompts.
    if !(pristine && remote::fresh_anchor(provider, binding).await?) {
        receipts::latest_item(provider, &binding.provider.session).await?;
    }
    Ok(())
}

async fn connect_provider(binding: &Binding) -> Result<Provider> {
    let mut provider = if let Some(remote) = &binding.remote {
        remote::connect(remote, binding).await?
    } else if binding.control {
        control::connect(binding).await?
    } else {
        Provider::start_profile(
            &binding.executable,
            &[],
            &binding.cwd,
            Some(Path::new(&binding.provider.profile)),
        )?
    };
    provider.record_emissions(
        Client::new(Some(binding.socket.clone())),
        binding.agent.clone(),
        agentdocker_core::usage::emission::Channel::NativeInput,
    );
    Ok(provider)
}

async fn preflight(binding: &Binding) -> Result<()> {
    let mut provider = connect_provider(binding).await?;
    let checked = verify_provider(&mut provider, binding).await;
    let stopped = provider.shutdown().await;
    checked.and(stopped)
}

async fn service(
    client: &Client,
    provider: &mut Provider,
    ledger: &mut Ledger,
    hooks: &hooks::Listener,
    resolve: &resolve::Listener,
) -> Result<()> {
    let thread = ledger.record().binding.provider.session.clone();
    let human = match call(client, Request::Me { workdir: None }).await? {
        Response::Agent { agent } => agent.id.to_string(),
        _ => bail!("native input human identity is unavailable"),
    };
    let origin = answers::origin(provider, human).await?;
    let mut unseen_since: Option<tokio::time::Instant> = None;
    let mut answer_wait: Option<tokio::time::Instant> = None;
    let mut last_refresh: Option<tokio::time::Instant> = None;
    // The shared server's unloaded conversation, already reported paused.
    let mut unloaded = false;
    // The message whose steer the server refused: proved not delivered, it
    // goes by the native queue at idle and is not steered again.
    let mut unsteered: Option<String> = None;
    // A server that says it has no `turn/steer` is not asked again.
    let mut steering = true;
    loop {
        let agent = identity(client, &ledger.record().binding).await?;
        let mut healthy = true;
        // Where the pending input stands decides this pass. The order is
        // the one it has always had: a manual readback first, then a
        // recorded receipt, then the exact receipt search, and only then
        // what the phase waits on.
        let phase = ledger.phase();
        if matches!(phase, Phase::ManualRead { .. }) {
            resolve::reconcile(client, provider, ledger).await?;
            unseen_since = None;
            continue;
        }
        if let Some(attempt) = ledger.record().attempt.clone() {
            if phase == Phase::Received {
                acknowledge(client, ledger).await?;
                unseen_since = None;
                continue;
            }
            if let Some(receipt) =
                receipts::find(provider, &thread, &attempt, &ledger.record().binding).await?
            {
                ledger.received(receipt)?;
                continue;
            }
            match phase {
                Phase::HookOffered => {
                    healthy = false;
                    let since = unseen_since.get_or_insert_with(tokio::time::Instant::now);
                    ensure!(
                        since.elapsed() < Duration::from_secs(30),
                        "{}",
                        unsettled(phase)
                    );
                }
                Phase::SteerOffered | Phase::SteerAccepted => {
                    let steer = attempt
                        .steer
                        .as_ref()
                        .context("a steered input has no turn recorded")?;
                    if control::still_running(provider, &thread, &steer.turn).await? {
                        // The turn takes steered input at its next step; until
                        // it ends, a missing receipt proves nothing either way.
                        unseen_since = None;
                    } else {
                        healthy = false;
                        let since = unseen_since.get_or_insert_with(tokio::time::Instant::now);
                        ensure!(
                            since.elapsed() < Duration::from_secs(30),
                            "{}",
                            unsettled(phase)
                        );
                    }
                }
                // An explicit start changes nothing here: its entry is
                // waited on as any queued entry is, and once the entry is
                // gone only the receipt settles it.
                Phase::Prepared
                | Phase::Queued
                | Phase::StartPrepared
                | Phase::StartTransmitted { .. } => {
                    if let Some(id) = receipts::queued(provider, &thread, &attempt).await? {
                        if attempt.queued.as_deref() != Some(&id) {
                            ledger.queued(&id)?;
                        }
                        unseen_since = None;
                        // A verified pending entry belongs to the original TUI's
                        // scheduler. This read-only sidecar cannot prove live idleness:
                        // Codex may reconstruct a still-running turn as "interrupted".
                        // Keep reconciling the same entry, without pausing, resubmitting
                        // or acknowledging it just because time has elapsed.
                    } else {
                        healthy = false;
                        let since = unseen_since.get_or_insert_with(tokio::time::Instant::now);
                        ensure!(
                            since.elapsed() < Duration::from_secs(30),
                            "{}",
                            unsettled(phase)
                        );
                    }
                }
                // Settled above, and named so that a new phase has to be
                // given its place here.
                Phase::Empty | Phase::Received | Phase::ManualRead { .. } => continue,
            }
        } else {
            let fresh = ledger.pristine()
                && remote::fresh_anchor(provider, &ledger.record().binding).await?;
            let available = fresh || availability::check(client, provider, ledger, &agent).await?;
            // The turn that carried the last input still runs: through the
            // shared server it may take the next one by steering, never by
            // another native queue entry.
            let steer_only = !available && ledger.record().binding.control && steering;
            if !available && !steer_only {
                refresh(client, ledger, &mut last_refresh).await?;
                wait_for_hook(hooks, resolve, client, provider, ledger, &origin).await?;
                continue;
            }
            let (messages, uncertain, answers_routed) = queue(client, ledger, Vec::new()).await?;
            if let Some(envelope) = messages.first() {
                match answers::route(
                    provider,
                    &origin,
                    &thread,
                    envelope,
                    &ledger.record().binding.agent,
                    answers_routed && !uncertain.contains(&envelope.id),
                )
                .await?
                {
                    answers::Route::Received(receipt) => {
                        answer_wait = None;
                        ledger.prepare(envelope, None)?;
                        ledger.received(receipt)?;
                        continue;
                    }
                    answers::Route::Waiting => {
                        let since = answer_wait.get_or_insert_with(tokio::time::Instant::now);
                        ensure!(
                            since.elapsed() < Duration::from_secs(30),
                            "human answer is waiting for its exact MCP question receipt; it will not be submitted twice"
                        );
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    answers::Route::Input => {
                        answer_wait = None;
                    }
                }
                ensure!(
                    !uncertain.contains(&envelope.id),
                    "a legacy reader already offered this message; reconcile that receipt before native delivery"
                );
                let anchor = if fresh {
                    None
                } else {
                    receipts::latest_item(provider, &thread).await?
                };
                // Through the shared server, a conversation it has unloaded
                // has nobody to take an offer, though the terminal and this
                // connection stay. Asked as late as possible before each new
                // offer; nothing is prepared, so nothing waits on a receipt.
                if ledger.record().binding.control && !control::loaded(provider, &thread).await? {
                    if !unloaded {
                        report(
                            client,
                            ledger,
                            InputReport::Paused {
                                retained: None,
                                reason: control::UNLOADED.into(),
                            },
                        )
                        .await?;
                        unloaded = true;
                    }
                    // Ready again as soon as it is loaded and healthy.
                    last_refresh = None;
                    wait_for_hook(hooks, resolve, client, provider, ledger, &origin).await?;
                    continue;
                }
                // Through the shared server, a turn running for nobody's
                // answer takes the message now; one waiting on the person
                // takes nothing until it stops waiting. Read from the
                // conversation itself, after the loaded check, last of all.
                let moment = if ledger.record().binding.control
                    && steering
                    && unsteered.as_deref() != Some(envelope.id.as_str())
                {
                    control::moment(provider, &thread).await?
                } else {
                    control::Moment::Queue
                };
                let moment = match moment {
                    control::Moment::Queue if steer_only => control::Moment::Hold,
                    moment => moment,
                };
                match moment {
                    control::Moment::Hold => {}
                    control::Moment::Steer(turn) => {
                        ledger.prepare_steer(envelope, anchor, &turn)?;
                        let attempt = ledger.record().attempt.as_ref().expect("prepared input");
                        let result = provider
                            .request(
                                "turn/steer",
                                json!({"threadId":thread,
                            "expectedTurnId":turn, "clientUserMessageId":attempt.message,
                            "input":[{"type":"text","text":attempt.input,"text_elements":[]}]}),
                            )
                            .await;
                        match result {
                            Ok(value) => {
                                ensure!(
                                    value["turnId"].as_str() == Some(turn.as_str()),
                                    "Codex steering answer named another turn; input retained for receipt reconciliation"
                                );
                                ledger.steer_accepted()?;
                            }
                            Err(error) => {
                                let unserved = super::transport::unserved(&error, "turn/steer");
                                if !unserved
                                    && super::transport::steering_refusal(&error, &turn).is_none()
                                {
                                    return Err(error.context(
                                        "Codex steering is unconfirmed; input retained for receipt reconciliation",
                                    ));
                                }
                                // The server's own word that nothing was
                                // submitted: the turn ended or changed, or
                                // takes no steering. The message stays queued
                                // and goes by the native queue instead.
                                ledger.reject_steer()?;
                                unsteered = Some(envelope.id.to_string());
                                steering &= !unserved;
                                continue;
                            }
                        }
                        unseen_since = None;
                    }
                    control::Moment::Queue => {
                        ledger.prepare(envelope, anchor)?;
                        let attempt = ledger.record().attempt.as_ref().expect("prepared input");
                        let value = provider.request("thread/queue/add", json!({"threadId":thread,
                            "clientUserMessageId":attempt.message,
                            "input":[{"type":"text","text":attempt.input,"text_elements":[]}]})).await
                            .context("native queue submission is unconfirmed; retained for receipt reconciliation")?;
                        let id = receipts::queued_id(&value["queuedSubmission"], attempt)?
                            .context("native queue returned a different submission")?;
                        ledger.queued(&id)?;
                        unseen_since = None;
                    }
                }
            }
        }
        // A reconciliation retry must not briefly clear an unresolved pause.
        // Readiness is refreshed only after the outstanding attempt is proven
        // present, or after the next queue head has passed its ownership checks.
        if healthy {
            unloaded = false;
            refresh(client, ledger, &mut last_refresh).await?;
        }
        wait_for_hook(hooks, resolve, client, provider, ledger, &origin).await?;
    }
}

/// Why delivery pauses on an input that has stood thirty seconds without
/// what would settle it, in the words of the phase it stands in. Each was
/// reached after the exact receipt search found nothing, and none of them
/// is permission to send the input again.
fn unsettled(phase: Phase) -> &'static str {
    match phase {
        Phase::HookOffered => {
            "native hook offer lacks an exact provider receipt; retained without resubmission"
        }
        Phase::SteerOffered => {
            "the steer was not answered and its turn shows no exact receipt; retained for reconciliation, automatic resubmission refused"
        }
        Phase::SteerAccepted => {
            "steered input has no exact receipt in the turn it was steered into; retained for reconciliation, automatic resubmission refused"
        }
        Phase::StartTransmitted { .. } => {
            "an explicit queued start may have been transmitted and has no provider receipt; retained for reconciliation, never started again"
        }
        Phase::Queued | Phase::StartPrepared => {
            "the recorded native queue entry is gone or was changed and no provider receipt was found; retained for reconciliation, automatic resubmission refused"
        }
        Phase::Prepared | Phase::Empty | Phase::Received | Phase::ManualRead { .. } => {
            "input has no native queue entry or provider receipt; retained for reconciliation, automatic resubmission refused"
        }
    }
}

async fn wait_for_hook(
    hooks: &hooks::Listener,
    resolve: &resolve::Listener,
    client: &Client,
    provider: &mut Provider,
    ledger: &mut Ledger,
    origin: &super::mcp_answers::Origin,
) -> Result<()> {
    tokio::select! {
        stream = resolve.accept() => {
            if let Err(error) = resolve::serve(stream?, client, provider, ledger).await {
                eprintln!("Native input recovery retained: {error:#}");
            }
        }
        stream = hooks.accept() => {
            match stream {
                Ok(stream) => if hooks::serve(stream, client, provider, ledger, origin).await.is_err() {
                    // Details belong to the bounded stage log. A provider
                    // error can contain a path or part of the input.
                    eprintln!("Native hook delivery interrupted");
                },
                Err(error) => return Err(error.into()),
            }
        }
        _ = tokio::time::sleep(Duration::from_secs(2)) => (),
    }
    Ok(())
}

async fn refresh(
    client: &Client,
    ledger: &Ledger,
    last: &mut Option<tokio::time::Instant>,
) -> Result<()> {
    if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
        report(client, ledger, InputReport::Ready).await?;
        *last = Some(tokio::time::Instant::now());
    }
    Ok(())
}

pub async fn run(client: Client, socket: Option<PathBuf>, args: Args) -> Result<()> {
    let client = client.with_start_timeout(None);
    let home = dirs::home();
    let mut binding = Binding {
        agent: args.agent,
        provider: ProviderGeneration {
            process: ProcessIdentity {
                pid: args.pid,
                started_at: args.started_at,
            },
            session: args.thread,
            profile: args
                .profile
                .canonicalize()?
                .to_str()
                .context("provider profile is not UTF-8")?
                .into(),
        },
        socket: socket.unwrap_or_else(|| dirs::socket_path(&home)),
        cwd: args.cwd.canonicalize()?,
        executable: args.program.canonicalize()?,
        remote: None,
        control: false,
    };
    if let Some(path) = args.app_server_record {
        binding.remote = Some(remote::describe(&path, &binding)?);
    }
    binding.control = args.control;
    ensure!(
        procinfo::executable_path_of(binding.provider.process.pid)?.canonicalize()?
            == binding.executable,
        "native queue executable differs from the live Codex process"
    );
    identity(&client, &binding).await?;
    if let Some(predecessor) = args.predecessor {
        preflight(&binding).await?;
        resume::handoff(&client, binding, &predecessor).await?;
        // The accepted handoff registered the canonical launch descriptor.
        // Let the daemon start it, rather than competing with its next tick
        // for the retained ledger's lifetime lock.
        return Ok(());
    }
    let agent = identity(&client, &binding).await?;
    let ledger = if agent.awaiting_codex_input && agent.input_binding.is_none() {
        ensure!(
            agent.conversation.as_ref() == Some(&binding.provider.session)
                && binding.remote.is_some()
                && !binding.control,
            "terminal conversation changed"
        );
        Ledger::for_terminal(&home, binding.clone(), agent.retired_codex_input.as_deref())?
    } else {
        Ledger::open(&home, binding.clone(), agent.input_binding.as_ref())?
    };
    let hooks = hooks::Listener::bind(&home, &binding.agent, "hook")?;
    let resolve = resolve::Listener::bind(&home, &binding.agent, "resolve")?;
    // Prove the read-only native queue/history APIs before suppressing legacy
    // delivery. A missing API on an unbound session leaves hooks working. An
    // already bound session retains its queue and reports the incompatibility.
    let checked = async {
        let mut provider = connect_provider(&binding).await?;
        let checked = verify_provider_with_birth(&mut provider, &binding, ledger.pristine()).await;
        let stopped = provider.shutdown().await;
        checked.and(stopped)
    }
    .await;
    if let Err(error) = checked {
        if agent.input_binding.is_some() {
            let _ = report(&client, &ledger, crate::input_status::paused(&error)).await;
        }
        return Err(error);
    }
    let controller = ProcessIdentity {
        pid: std::process::id(),
        started_at: procinfo::start_time(std::process::id())
            .context("controller process birth is unavailable")?,
    };
    let launch = bootstrap::launch(&binding)?;
    let accepted = loop {
        ensure!(alive(&binding), "provider exited before input binding");
        let request = Request::BindInput {
            agent: binding.agent.clone(),
            provider: binding.provider.clone(),
            controller: controller.clone(),
            token: ledger.record().token.clone(),
            launch: Some(launch.clone()),
        };
        match tokio::time::timeout(Duration::from_secs(5), client.call_raw(&request)).await {
            Ok(Ok(Response::InputBound {
                agent,
                binding: accepted,
                ..
            })) => {
                ensure!(
                    agent.as_str() == binding.agent
                        && accepted.provider == binding.provider
                        && accepted.controller == controller,
                    "daemon did not accept exact native queue ownership"
                );
                break accepted;
            }
            Ok(Ok(Response::Error { .. })) => {
                bail!("daemon refused native queue binding; existing ownership is retained")
            }
            Ok(Ok(_)) => bail!("unexpected native queue binding response"),
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
        // The token was persisted before the first attempt. A lost successful
        // reply can safely retry this idempotent bind in the same process.
    };
    let mut ledger = ledger.after_bind(binding.clone(), &accepted)?;
    while alive(&binding) {
        let result = async {
            let mut provider = connect_provider(&binding).await?;
            let result = async {
                verify_provider_with_birth(&mut provider, &binding, ledger.pristine()).await?;
                service(&client, &mut provider, &mut ledger, &hooks, &resolve).await
            }
            .await;
            let shutdown = provider.shutdown().await;
            result.and(shutdown)
        }
        .await;
        if let Err(error) = &result {
            let _ = report(&client, &ledger, crate::input_status::paused(error)).await;
            if let Some(failure) = error.downcast_ref::<crate::provider_status::Failure>()
                && failure.0.kind != agentdocker_core::ProviderIssueKind::Unknown
            {
                let _ = crate::provider_status::report(
                    &client,
                    &agent,
                    agentdocker_core::ProviderReport::Blocked {
                        issue: failure.0.clone(),
                    },
                )
                .await;
            }
            eprintln!("Native Codex input paused: {error}");
        }
        if !alive(&binding) {
            break;
        }
        // Retry read-only reconciliation after a transient disconnect, with
        // the same retained attempt and token. Never repeat queue/add.
        if let Err(error) = resolve::while_paused(&resolve, &client, &mut ledger).await {
            eprintln!("Native input recovery retained: {error:#}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Ok(())
}
