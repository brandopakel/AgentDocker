//! One supervised Codex conversation, fed by the daemon's ordinary Send queue.
mod availability;
mod config;
mod daemon_io;
mod durable;
pub mod external;
mod file_changes;
mod ledger;
mod mcp_answers;
mod question_events;
mod recovery;
mod requests;
pub mod resolve;
mod review;
mod secret_requests;
mod session_identity;
mod terminal;
pub mod threads;
mod transport;
mod typing_hold;

use crate::client::Client;
use agentdocker_core::{
    ActivityObservation, AgentRecord, Envelope, HUMAN, ReportedActivity, Request, Response,
};
use agentdocker_host::{dirs, procinfo, provider_input};
use anyhow::{Context, Result, bail, ensure};
use ledger::{Binding, Ledger};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf, time::Duration};
use tokio::{
    io::BufReader,
    time::{interval, timeout},
};
use transport::Provider;

/// How often the idle bridge looks at its queue.
const POLL: Duration = Duration::from_millis(500);

#[derive(clap::Args)]
pub struct Args {
    /// Resume this exact persisted Codex thread UUID instead of starting a fresh thread.
    #[arg(help = "UUID of the Codex thread to resume", long_help)]
    #[arg(long)]
    resume: Option<uuid::Uuid>,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

/// The experimental switches as the daemon applies them, with this
/// process's environment on top. A daemon older than the switches, or one
/// that does not answer in time, leaves the defaults.
pub(crate) async fn experimental(client: &Client) -> agentdocker_core::config::ExperimentalConfig {
    let reported =
        match tokio::time::timeout(Duration::from_millis(250), client.call_raw(&Request::Ping))
            .await
        {
            Ok(Ok(Response::Pong {
                experimental: Some(switches),
                ..
            })) => switches,
            _ => Default::default(),
        };
    reported.with_env(|name| std::env::var(name).ok())
}

/// The Codex profile a managed controller is bound to: `CODEX_HOME`, or
/// `~/.codex`, as it already exists.
fn provider_home() -> Result<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".codex")))
        .context("Codex provider profile cannot be located")?
        .canonicalize()
        .context("Codex provider profile must already exist")
}

async fn call(client: &Client, request: Request) -> Result<Response> {
    timeout(Duration::from_secs(5), client.call(&request))
        .await
        .context("AgentDocker input queue did not respond")?
}

async fn identity(client: &Client, agent: &str, cwd: &std::path::Path) -> Result<AgentRecord> {
    // The supervisor records the child immediately after spawn. Give that one
    // transition a bounded opportunity to finish before proving ownership.
    for _ in 0..20 {
        let Response::Agent { agent } = call(
            client,
            Request::Inspect {
                agent: agent.into(),
            },
        )
        .await?
        else {
            bail!("Codex input owner is unavailable");
        };
        if agent.pid == Some(std::process::id()) {
            ensure!(
                provider_input::is_codex_input(&agent)
                    && agent.status.is_live()
                    && agent.process_started_at.is_some()
                    && agent.process_started_at == procinfo::start_time(std::process::id())
                    && agent
                        .spec
                        .workdir
                        .as_ref()
                        .and_then(|p| p.canonicalize().ok())
                        .as_deref()
                        == Some(cwd),
                "Codex input requires its exact live supervised identity and checkout"
            );
            return Ok(agent);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!("Codex input is not running as the registered supervised process")
}

pub async fn run(client: Client, socket: Option<PathBuf>, args: Args) -> Result<()> {
    ensure!(
        std::env::var(provider_input::CODEX_INPUT_ENV).as_deref() == Ok("1"),
        "launch this controller with agentdocker run --runtime codex --codex-input"
    );
    let client = client.with_start_timeout(None);
    let home = dirs::home();
    let socket = socket.unwrap_or_else(|| dirs::socket_path(&home));
    let cwd = std::env::current_dir()?.canonicalize()?;
    let agent_id =
        std::env::var("AGENTDOCKER_AGENT_ID").context("Codex input has no supervised identity")?;
    let agent = identity(&client, &agent_id, &cwd).await?;
    let result = run_owned(&client, args, home, socket, cwd, &agent).await;
    if let Err(cause) = &result {
        if let Some(failure) = cause.downcast_ref::<crate::provider_status::Failure>() {
            let _ = crate::provider_status::report(
                &client,
                &agent,
                agentdocker_core::ProviderReport::Blocked {
                    issue: failure.0.clone(),
                },
            )
            .await;
        }
        if let Err(error) = crate::input_status::report(
            &client,
            agent.id.as_str(),
            agent.process_started_at,
            crate::input_status::paused(cause),
        )
        .await
        {
            eprintln!("Could not persist paused input status: {error:#}");
        }
    }
    result
}

async fn run_owned(
    client: &Client,
    args: Args,
    home: PathBuf,
    socket: PathBuf,
    cwd: PathBuf,
    agent: &AgentRecord,
) -> Result<()> {
    let provider_home = provider_home()?;
    let mut ledger = Ledger::open(
        &home,
        Binding {
            agent: agent.id.to_string(),
            socket,
            cwd: cwd.clone(),
            provider_home,
        },
    )?;
    requests::recover(client, &mut ledger).await?;
    mcp_answers::acknowledge(client, &mut ledger).await?;
    let arguments = provider_input::codex_arguments(&args.command[1..])?;
    let terminal_mode = terminal::Mode::enter(agent.spec.tty || agent.spec.in_pane)
        .context("cannot prepare managed Codex terminal input")?;
    let mut provider = Provider::start(std::path::Path::new(&args.command[0]), &arguments, &cwd)?;
    provider.record_emissions(
        client.clone(),
        agent.id.to_string(),
        agentdocker_core::usage::emission::Channel::ManagedInput,
    );
    let result = session(
        client,
        agent,
        &mut provider,
        &mut ledger,
        terminal_mode.editing(),
        args.resume,
    )
    .await;
    if let Err(error) = &result {
        eprintln!(
            "Codex input paused: {error:#}. Retained input will not be automatically submitted again."
        );
    }
    let shutdown = provider.shutdown().await;
    if result.is_err() || shutdown.is_err() {
        if let Err(error) = requests::cancel_pending(client, &ledger).await {
            eprintln!("Could not close retained Codex questions: {error:#}");
        }
    }
    result.and(shutdown)
}

async fn queue(
    client: &Client,
    ledger: &Ledger,
    acknowledge: Vec<agentdocker_core::MessageId>,
) -> Result<Vec<Envelope>> {
    match daemon_io::queue(client, &ledger.record().binding.agent, acknowledge).await? {
        Response::Messages { messages } => Ok(messages),
        Response::InputWaiting { .. } => Ok(Vec::new()),
        _ => bail!(
            "daemon does not support the Codex input queue; update it before launching this mode"
        ),
    }
}

async fn acknowledge(client: &Client, ledger: &mut Ledger, agent: &AgentRecord) -> Result<()> {
    let receipts: Vec<_> = ledger
        .record()
        .attempt
        .iter()
        .chain(ledger.record().steering.iter())
        .filter(|attempt| !attempt.acknowledged)
        .filter_map(|attempt| {
            attempt
                .receipt
                .clone()
                .map(|receipt| (attempt.message.clone(), receipt))
        })
        .collect();
    for (message, receipt) in receipts {
        crate::input_status::report(
            client,
            agent.id.as_str(),
            agent.process_started_at,
            agentdocker_core::InputReport::Received {
                input: agentdocker_core::ReceivedInput {
                    messages: vec![message.clone().into()],
                    receipt: agentdocker_core::InputReceipt::Codex {
                        thread: receipt.thread,
                        turn: receipt.turn,
                        item: receipt.item,
                    },
                },
            },
        )
        .await?;
        queue(client, ledger, vec![message.clone().into()]).await?;
        ledger.acknowledge(&message)?;
    }
    if ledger
        .record()
        .steering
        .as_ref()
        .is_some_and(|attempt| attempt.acknowledged)
    {
        ledger.finish_steering()?;
    }
    Ok(())
}

async fn activity(client: &Client, agent: &str, activity: ReportedActivity) -> Result<()> {
    ensure!(
        matches!(
            call(
                client,
                Request::ReportActivity {
                    agent: agent.into(),
                    observation: ActivityObservation {
                        activity,
                        observed_at: chrono::Utc::now(),
                        reason: None,
                        detail: None,
                        source: None,
                        evidence: None,
                        tool: None,
                        turn_end: None,
                    }
                }
            )
            .await?,
            Response::Ok
        ),
        "daemon refused Codex activity"
    );
    Ok(())
}

async fn preflight(provider: &mut Provider, cwd: &std::path::Path) -> Result<Value> {
    // Read the effective provider configuration and hook discovery. Do not
    // rewrite user/project profiles or turn off hooks, MCP, trust or approvals.
    let cwd = cwd.to_str().context("Codex checkout path is not UTF-8")?;
    let config = provider
        .request("config/read", json!({"cwd":cwd,"includeLayers":true}))
        .await?;
    ensure!(
        config.get("config").is_some_and(Value::is_object),
        "Codex effective configuration is unavailable"
    );
    let hooks = provider
        .request("hooks/list", json!({"cwds":[cwd]}))
        .await?;
    let entries = hooks["data"]
        .as_array()
        .context("Codex hook discovery is unavailable")?;
    ensure!(
        entries.len() == 1 && entries[0]["cwd"].as_str() == Some(cwd),
        "Codex hook discovery returned another checkout"
    );
    ensure!(
        entries[0]["errors"].as_array().is_some_and(Vec::is_empty),
        "Codex hook configuration has errors; resolve them before starting queued input"
    );
    Ok(config["config"].clone())
}

async fn session(
    client: &Client,
    agent: &AgentRecord,
    provider: &mut Provider,
    ledger: &mut Ledger,
    terminal_editing: bool,
    resume: Option<uuid::Uuid>,
) -> Result<()> {
    // Checking this before starting a thread keeps old daemons from launching
    // an input mode whose consumer reservation they do not understand.
    queue(client, ledger, Vec::new()).await?;
    let initialized = provider.initialize().await?;
    transport::check_supported(&initialized)?;
    let effective = preflight(provider, &ledger.record().binding.cwd).await?;
    let overrides = config::overrides(
        &effective,
        &ledger.record().binding,
        &dirs::home(),
        &procinfo::executable_path()?,
    )?;
    // Codex does not persist an empty thread's rollout. Only a controller that
    // has never prepared input may replace that unused handle after restart.
    let ledger_resumed = ledger.record().conversation_used();
    if !ledger_resumed {
        ledger.discard_unused_thread()?;
    }
    let expected_resume = resume.map(|id| id.to_string());
    check_ledger_resume_match(
        ledger.record().thread.as_deref(),
        expected_resume.as_deref(),
    )?;
    let (response, resumed_thread) = if let Some(thread) = &ledger.record().thread {
        (
            provider
                .request(
                    "thread/resume",
                    json!({"threadId":thread,"excludeTurns":true,"config":overrides}),
                )
                .await?,
            Some(thread.clone()),
        )
    } else if let Some(requested) = &expected_resume {
        (
            provider
                .request(
                    "thread/resume",
                    json!({"threadId":requested,"excludeTurns":true,"config":overrides}),
                )
                .await?,
            Some(requested.clone()),
        )
    } else {
        (
            provider
                .request(
                    "thread/start",
                    json!({"cwd":ledger.record().binding.cwd,"config":overrides}),
                )
                .await?,
            None,
        )
    };
    let thread = validate_thread_response(
        resumed_thread.as_deref(),
        &response,
        &ledger.record().binding.cwd,
    )?;
    ledger.bind_thread(thread.clone())?;
    let mut session_bound = false;
    if ledger_resumed || resumed_thread.is_some() {
        session_identity::bind(client, agent, &thread).await?;
        session_bound = true;
        if ledger_resumed {
            recovery::recover(provider, client, ledger, agent).await?;
        }
    }
    // Who the person is, looked up: an agent's controller never moves the
    // person's record to where the agent works.
    let human = match call(client, Request::Me { workdir: None }).await? {
        Response::Agent { agent } => agent.id.to_string(),
        _ => bail!("human question routing is unavailable"),
    };
    let mcp_origin = mcp_answers::Origin::from_overrides(human.clone(), &overrides)?;
    let mut question_events = question_events::Events::start(client.clone()).await?;
    activity(client, agent.id.as_str(), ReportedActivity::Idle).await?;
    crate::input_status::report(
        client,
        agent.id.as_str(),
        agent.process_started_at,
        agentdocker_core::InputReport::Ready,
    )
    .await?;
    println!("Codex ready. Send a message here or from AgentDocker.");
    let mut poll = interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat = interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keyboard = terminal::Keyboard::new(
        BufReader::new(tokio::io::stdin()),
        terminal_editing,
        agent.spec.tty || agent.spec.in_pane,
    );
    let mut turn: Option<String> = None;
    let mut turn_failures = availability::TurnFailures::default();
    let mut refused_steering: Option<String> = None;
    let mut request_ids = std::collections::HashSet::new();
    let mut file_reviews = file_changes::Reviews::default();
    let mut secrets = secret_requests::Session::new(agent)?;
    let mut typing = typing_hold::Guard::new(
        human.clone(),
        chrono::Duration::from_std(POLL).expect("a half second"),
        chrono::Utc::now,
    );
    // Interactive routes require the bounded editor to own terminal echo.
    // Non-terminal or unsupported interactive handles keep refusing.
    let secret_input =
        experimental(client).await.secret_input && (!keyboard.open || terminal_editing);
    loop {
        // Lines the person ended, queued in the order they were typed,
        // including any ended while the bridge waited on another call.
        while let Some(text) = keyboard.next_line() {
            ensure!(
                matches!(
                    call(
                        client,
                        Request::Send {
                            from: HUMAN.into(),
                            to: agent.id.to_string(),
                            kind: "chat".into(),
                            payload: json!({"text":text}),
                            reply_to: None,
                            links: Vec::new(),
                            idempotency_key: None
                        }
                    )
                    .await?,
                    Response::Sent { .. }
                ),
                "message was not queued"
            );
        }
        tokio::select! {
            event = question_events.next() => { requests::observe(ledger, &event?)?; }
            _ = heartbeat.tick() => {
                activity(client, agent.id.as_str(), if turn.is_some() {
                    ReportedActivity::Working
                } else { ReportedActivity::Idle }).await?;
                crate::input_status::refresh(client, agent.id.as_str(), agent.process_started_at).await;
            }
            event = provider.next() => {
                let event = event?;
                if event.get("method").is_some() && event.get("id").is_some() {
                    let key = event["id"].to_string();
                    ensure!(request_ids.len() < 10_000 && request_ids.insert(key), "Codex repeated a request ID or exceeded the request history bound");
                    let response = if secret_input && secret_requests::contains_secret(&event) {
                        let response = secrets.open(client, ledger, &human, &thread, turn.as_deref(), &event).await?;
                        keyboard.suspended |= ledger.record().secret_review.is_some();
                        response
                    } else {
                        requests::open(client, ledger, &human, &thread, turn.as_deref(), event, &mut file_reviews).await?
                    };
                    if let Some(response) = response {
                        provider.send(&response).await?;
                    }
                    continue;
                }
                let params = &event["params"];
                if params.get("threadId").and_then(Value::as_str) != Some(&thread) { continue; }
                file_reviews.observe(&event, &thread, turn.as_deref());
                file_reviews.check_current()?;
                match event["method"].as_str() {
                    Some("item/completed") if params["item"]["type"] == "mcpToolCall" => {
                        mcp_answers::observe(client, ledger, &thread, params["turnId"].as_str().unwrap_or_default(), &params["item"]).await?;
                    }
                    Some("serverRequest/resolved") => {
                        secrets.resolved(client, ledger, params).await?;
                        requests::resolved(client, ledger, params).await?;
                    },
                    Some("item/started" | "item/completed") if params["item"]["type"] == "userMessage" => {
                        // Duplicate item/completed notifications can arrive after an
                        // acknowledged steering input has moved into receipt history.
                        if ledger.record().completed.iter().any(|done|
                            params["turnId"].as_str() == Some(&done.receipt.turn)
                                && params["item"]["id"].as_str() == Some(&done.receipt.item)) {
                            continue;
                        }
                        let expected = turn.as_deref().context("Codex supplied an unexpected input receipt")?;
                        let mut matched = None;
                        for attempt in ledger.record().attempt.iter().chain(ledger.record().steering.iter()) {
                            if let Some(receipt) = recovery::receipt(&thread, params["turnId"].as_str().unwrap_or_default(), &params["item"], &attempt.input)? {
                                ensure!(receipt.turn == expected, "Codex input receipt has another turn");
                                matched = Some((attempt.input.clone(), receipt));
                                break;
                            }
                        }
                        let (input, receipt) = matched.context("Codex supplied different input while this controller owned the turn")?;
                        ledger.accept(&input, receipt)?;
                        acknowledge(client, ledger, agent).await?;
                    }
                    Some("item/agentMessage/delta") => {
                        if let Some(delta) = params["delta"].as_str() { print!("{delta}"); std::io::stdout().flush()?; }
                    }
                    Some("turn/completed") => {
                        let id = params["turn"]["id"].as_str().context("Codex completed turn has no ID")?;
                        ensure!(turn.as_deref() == Some(id), "Codex completed an unexpected turn");
                        let status = params["turn"]["status"].as_str().context("Codex completed turn has no status")?;
                        let completed_at = chrono::Utc::now();
                        if status == "failed" {
                            crate::provider_status::report(client, agent, agentdocker_core::ProviderReport::Blocked {
                                issue: turn_failures.observe(id, Some(id), &params["turn"]["error"])
                                    .expect("completed turn identity was checked"),
                            }).await?;
                        }
                        if ledger.record().attempt.iter().chain(ledger.record().steering.iter()).any(|a| a.receipt.is_none()) {
                            recovery::find_receipt(provider, ledger).await?;
                        }
                        acknowledge(client, ledger, agent).await?;
                        ensure!(recovery::terminal(status), "Codex completed notification is not terminal");
                        secrets.turn_ended(client, ledger).await?;
                        requests::turn_ended(client, ledger).await?;
                        mcp_answers::reconcile(provider, client, ledger).await?;
                        ledger.finish(id)?; turn = None;
                        turn_failures.clear();
                        refused_steering = None;
                        file_reviews = file_changes::Reviews::default();
                        if status == "completed" {
                            if let Response::Agent { agent: current } = call(client, Request::Inspect { agent: agent.id.to_string() }).await? {
                                if current.provider_availability.as_ref().is_some_and(|s| s.observed_at <= completed_at) {
                                    crate::provider_status::recovered(client, &current).await?;
                                }
                            }
                        }
                        println!("\nCodex turn {status}.");
                        activity(client, agent.id.as_str(), ReportedActivity::Idle).await?;
                    }
                    Some("error") => {
                        if let Some(issue) = turn.as_deref().and_then(|active|
                            turn_failures.observe(active, params["turnId"].as_str(), &params["error"])) {
                            eprintln!("{}; queued delivery is waiting for recovery.", issue.kind.label());
                            crate::provider_status::report(client, agent, agentdocker_core::ProviderReport::Blocked { issue }).await?;
                        }
                    }
                    _ => (),
                }
            }
            line = keyboard.read(), if keyboard.open => {
                if keyboard.suspended {
                    if line.is_err() { keyboard.open = false; }
                    else if ledger.record().secret_review.is_none() {
                        keyboard.suspended = false;
                        println!("Terminal input resumed; your earlier draft is preserved.");
                    }
                    continue;
                }
                keyboard.take(line);
            }
            _ = poll.tick() => {
                // The terminal is read while these calls are in flight, so a
                // line begun meanwhile is seen by the typing guard below.
                let messages = keyboard.during(async {
                    secrets.poll(client, provider, ledger).await?;
                    requests::poll(client, provider, ledger).await
                }).await?;
                if ledger.record().reviews.is_empty() && ledger.record().secret_review.is_none() {
                if let Some(message) = messages.first() {
                    if let Some(active) = turn.as_deref() {
                        if refused_steering.as_deref() == Some(active)
                            || ledger.record().steering.is_some()
                            || !ledger.record().attempt.as_ref().is_some_and(|a| a.acknowledged) {
                            continue;
                        }
                        // Anyone else's words wait while the person types
                        // here, at the head of the queue, and go once they
                        // stop. Nothing is awaited between this and the steer.
                        if typing.hold(client, &mut keyboard, agent, message).await {
                            continue;
                        }
                        let input = ledger.prepare_steering(message, active)?;
                        let result = provider.request("turn/steer", json!({"threadId":thread,
                            "expectedTurnId":active, "clientUserMessageId":message.id,
                            "input":[{"type":"text","text":input,"text_elements":[]}]})).await;
                        match result {
                            Ok(result) => ensure!(result["turnId"].as_str() == Some(active),
                                "Codex steering response named another turn; input retained"),
                            Err(error) => match transport::steering_refusal(&error, active) {
                                Some(refusal) => {
                                    // Each refusal proves non-submission, so the
                                    // message stays queued without an uncertain receipt.
                                    ledger.reject_steering()?;
                                    if refusal == transport::SteeringRefusal::ChangedTurn {
                                        bail!("Codex has a different active turn; input delivery paused and the message remains queued until conversation recovery");
                                    }
                                    // A just-finished turn may still have its completion
                                    // buffered, and a review or compaction takes no
                                    // steering: do not offer again until this turn's
                                    // completion is observed.
                                    refused_steering = Some(active.to_owned());
                                }
                                None => return Err(error.context("Codex steering is unconfirmed; input retained for receipt recovery")),
                            },
                        }
                        continue;
                    }
                    if ledger.record().attempt.is_some() {
                        if let Err(error) = recovery::recover(provider, client, ledger, agent).await {
                            eprintln!("Retained input still needs inspection: {error:#}");
                            crate::provider_status::report(client, agent, agentdocker_core::ProviderReport::Blocked {
                                issue: agentdocker_core::ProviderIssue::local(agentdocker_core::ProviderIssueKind::Unknown),
                            }).await?;
                        }
                        // Re-read the queue after receipt reconciliation; a
                        // stale queue head may just have been acknowledged.
                        continue;
                    }
                    // A turn started now would print into the person's
                    // unfinished line: anyone else's words wait for them to
                    // stop, checked before the start's own calls and again
                    // after them, with the terminal read throughout.
                    let cwd = ledger.record().binding.cwd.clone();
                    if !typing.ready_to_start(client, &mut keyboard, agent, message,
                        async {
                            preflight(provider, &cwd).await?;
                            activity(client, agent.id.as_str(), ReportedActivity::Working).await
                        },
                        activity(client, agent.id.as_str(), ReportedActivity::Idle),
                    ).await? {
                        continue;
                    }
                    let input = ledger.prepare_bound(message, Some(mcp_origin.clone()))?;
                    let result = match provider.request("turn/start", json!({"threadId":thread,"clientUserMessageId":message.id,
                        "input":[{"type":"text","text":input,"text_elements":[]}]})).await {
                        Ok(result) => result,
                        Err(error) => {
                            // An error reply is the server's word that no turn
                            // started: the prepared input is dropped and the
                            // message stays queued for a later turn. Anything
                            // else (a timeout, a closed pipe) is uncertain and
                            // retained for receipt recovery.
                            if transport::rejected(&error) {
                                ledger.reject_prepared().with_context(|| format!(
                                    "Codex refused turn/start ({error:#}); the refused input could not be cleared and is retained"
                                ))?;
                            }
                            if let Some(failure) = error.downcast_ref::<crate::provider_status::Failure>() {
                                crate::provider_status::report(client, agent, agentdocker_core::ProviderReport::Blocked {
                                    issue: failure.0.clone(),
                                }).await?;
                                eprintln!("{}; input remains queued without a receipt. The provider session is retained.", failure.0.kind.label());
                                continue;
                            }
                            return Err(error);
                        }
                    };
                    turn = Some(result["turn"]["id"].as_str().context("Codex accepted no identifiable turn")?.to_owned());
                    // Bind only after the provider accepts the turn. A daemon
                    // binding error must not strand an input that was never
                    // submitted or give an unused thread a permanent label.
                    // Receipt recovery remains unchanged, and the collector
                    // reconciles any samples scanned before this late binding.
                    if !session_bound {
                        session_identity::bind(client, agent, &thread).await?;
                        session_bound = true;
                    }
                }
                }
            }
        }
    }
}

fn check_ledger_resume_match(ledger_thread: Option<&str>, requested: Option<&str>) -> Result<()> {
    if let (Some(existing), Some(requested)) = (ledger_thread, requested) {
        ensure!(
            existing == requested,
            "Codex input ledger already holds thread {existing}; refusing to resume different thread {requested}"
        );
    }
    Ok(())
}

fn validate_thread_response(
    expected_thread: Option<&str>,
    response: &Value,
    expected_cwd: &std::path::Path,
) -> Result<String> {
    let thread = response["thread"]["id"]
        .as_str()
        .context("Codex returned no conversation ID")?
        .to_owned();
    if let Some(expected) = expected_thread {
        ensure!(
            thread == expected,
            "Codex resumed a different conversation ({thread}) than requested ({expected})"
        );
    }
    ensure!(
        response["thread"]["cwd"]
            .as_str()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .as_deref()
            == Some(expected_cwd),
        "Codex conversation has another checkout"
    );
    Ok(thread)
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn codex_input_resume_validates_ledger_thread_id_and_canonical_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("repo");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let canonical = std::fs::canonicalize(&checkout).unwrap();

        let id = "12345678-1234-4123-8123-123456789abc";
        let wrong = "aaaaaaaa-1234-4123-8123-123456789abc";

        assert!(check_ledger_resume_match(None, Some(id)).is_ok());
        assert!(check_ledger_resume_match(Some(id), Some(id)).is_ok());
        assert!(check_ledger_resume_match(Some(id), Some(wrong)).is_err());

        let good = json!({"thread": {"id": id, "cwd": checkout.display().to_string()}});
        assert_eq!(
            validate_thread_response(Some(id), &good, &canonical).unwrap(),
            id
        );
        let wrong_id = json!({"thread": {"id": wrong, "cwd": checkout.display().to_string()}});
        assert!(validate_thread_response(Some(id), &wrong_id, &canonical).is_err());
        let wrong_cwd = json!({"thread": {"id": id, "cwd": other.display().to_string()}});
        assert!(validate_thread_response(Some(id), &wrong_cwd, &canonical).is_err());
    }
}
