//! Active-turn delivery through the same controller that owns idle input.
//! After lookup the hook must still be listening and have time for a handoff.
//! Only then reserve the offer, remove our own queued entry and return context.
//! Output is not a receipt: only the exact persisted hookPrompt permits ACK.
use super::super::mcp_answers::Origin;
pub(super) use super::local::Listener;
use super::local::monotonic_millis;
use super::{Binding, Client, Ledger, Provider, answers, identity, ledger, local, queue, receipts};
use agentdocker_core::{AgentRecord, Envelope, MessageId, ProcessIdentity};
use agentdocker_host::{dirs, ipc, procinfo};
use anyhow::{Context, Result, ensure};
use ipc::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    time::{Instant, timeout, timeout_at},
};

mod handoff;
use handoff::{Candidate, Route, Trace};

const LIMIT: usize = 6000;
const BUDGET: Duration = Duration::from_secs(3);
const PEEK_BUDGET: Duration = Duration::from_secs(1);
const MIN_PEEK_FLOOR: Duration = Duration::from_millis(200);
const PROTOCOL: u32 = 3;
const OUTPUT_RESERVE: Duration = Duration::from_millis(200);

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Root,
    Subagent,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    // Mandatory: old clients discarded Codex's child identity and cannot
    // safely offer additionalContext, even with the right parent PID/session.
    protocol: u32,
    scope: Scope,
    expires_ms: u64,
    process: ProcessIdentity,
    session: String,
    event: String,
    nonce: String,
}

impl Request {
    fn remaining(&self) -> Result<Duration> {
        let millis = self.expires_ms.saturating_sub(monotonic_millis()?);
        ensure!(
            millis > 0 && millis <= BUDGET.as_millis() as u64,
            "native hook deadline expired or invalid"
        );
        Ok(Duration::from_millis(millis))
    }
}

async fn frame(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take((limit + 1) as u64))
        .read_until(b'\n', &mut bytes)
        .await?;
    if bytes.is_empty() {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    ensure!(
        bytes.last() == Some(&b'\n') && bytes.len() <= limit,
        "invalid native hook frame"
    );
    Ok(bytes)
}

/// Context returned by the bound native receiver together with the live hook
/// socket stream so the hook can flush stdout immediately and then wait briefly
/// for the receiver's post-offer `InputReport::Offered` commit to close the
/// stream before reporting `Working` activity.
pub struct NativeContext {
    pub text: String,
    stream: Stream,
}

impl NativeContext {
    pub async fn wait_settled(mut self, deadline: tokio::time::Instant) {
        let mut buf = [0u8; 64];
        let _ = timeout_at(deadline, async {
            while let Ok(n) = self.stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        })
        .await;
    }
}

/// Ask the bound native receiver for an active-turn hook offer using a
/// two-stage deadline: connecting, sending the request and waiting for the
/// receiver's peek (`Kind::Empty` vs `Kind::Probe`) stays bounded by
/// `peek_deadline`, and extends to `delivery_deadline` only once `Kind::Probe`
/// proves a candidate message exists.
pub async fn context(
    agent: &AgentRecord,
    event: &str,
    session: &str,
    peek_deadline: tokio::time::Instant,
    delivery_deadline: tokio::time::Instant,
) -> Result<Option<NativeContext>> {
    if !matches!(event, "PreToolUse" | "PostToolUse") {
        return Ok(None);
    }
    let now = tokio::time::Instant::now();
    let effective_delivery = delivery_deadline.max(peek_deadline);
    let available_delivery = effective_delivery.saturating_duration_since(now);
    let Some(delivery_budget) = available_delivery
        .checked_sub(OUTPUT_RESERVE)
        .filter(|b| !b.is_zero())
    else {
        return Ok(None);
    };
    let delivery_budget = delivery_budget.min(BUDGET);
    let delivery_cutoff = now + delivery_budget;
    // Keep empty-queue and wedged-receiver lookups inside the 1 s coordination
    // ceiling (with a small floor once coordination already succeeded), never
    // exceeding the delivery cutoff.
    let peek_cutoff = peek_deadline.max(now + MIN_PEEK_FLOOR).min(delivery_cutoff);
    if peek_cutoff <= now {
        return Ok(None);
    }
    let expires_ms = monotonic_millis()?
        .checked_add(delivery_budget.as_millis() as u64)
        .context("native hook deadline overflow")?;
    let path = local::endpoint(&dirs::home(), agent.id.as_str(), "hook")?;
    let mut stream = match timeout_at(peek_cutoff, Stream::connect(path)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Ok(None),
    };
    let process = ProcessIdentity {
        pid: std::process::id(),
        started_at: procinfo::start_time(std::process::id())
            .context("hook process birth unavailable")?,
    };
    let request = Request {
        protocol: PROTOCOL,
        scope: Scope::Root,
        expires_ms,
        process,
        event: event.into(),
        session: session.into(),
        nonce: uuid::Uuid::new_v4().simple().to_string(),
    };
    Ok(
        exchange_with_deadlines(&mut stream, &request, peek_cutoff, delivery_cutoff)
            .await?
            .map(|text| NativeContext { text, stream }),
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    nonce: String,
    kind: Kind,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Empty,
    Probe,
    Ready,
    Context(String),
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    data.push(b'\n');
    stream.write_all(&data).await?;
    Ok(())
}

async fn receive(
    stream: &mut (impl AsyncRead + Unpin),
    request: &Request,
    limit: usize,
) -> Result<Kind> {
    let reply: Reply = serde_json::from_slice(&frame(stream, limit).await?)?;
    ensure!(
        reply.nonce == request.nonce,
        "native hook response changed identity"
    );
    Ok(reply.kind)
}

impl Request {
    fn reply(&self, kind: Kind) -> Reply {
        Reply {
            nonce: self.nonce.clone(),
            kind,
        }
    }
}

/// A protocol-2 receiver closes on the new request. Only the first read
/// can treat a clean close or reset as no context. A truncated frame,
/// changed nonce or disconnect after Ready is still an error.
#[cfg(test)]
async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &Request,
) -> Result<Option<String>> {
    let deadline = Instant::now() + BUDGET;
    exchange_with_deadlines(stream, request, deadline, deadline).await
}

async fn exchange_with_deadlines(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &Request,
    peek_cutoff: Instant,
    delivery_cutoff: Instant,
) -> Result<Option<String>> {
    let first = timeout_at(peek_cutoff, async {
        send(stream, request).await?;
        receive(stream, request, 256).await
    })
    .await;
    match first {
        // Timed out before any probe arrived: nothing was reserved.
        Err(_) => return Ok(None),
        Ok(Ok(Kind::Empty)) => return Ok(None),
        Ok(Ok(Kind::Probe)) => (),
        Ok(Ok(_)) => anyhow::bail!("unexpected native hook response before probe"),
        Ok(Err(error))
            if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                )
            }) =>
        {
            return Ok(None);
        }
        Ok(Err(error)) => return Err(error),
    }
    timeout_at(delivery_cutoff, async {
        send(stream, &request.reply(Kind::Ready)).await?;
        match receive(stream, request, 32 * 1024).await? {
            Kind::Empty => Ok(None),
            Kind::Context(text) if text.len() <= LIMIT => Ok(Some(text)),
            _ => anyhow::bail!("invalid native hook handoff"),
        }
    })
    .await
    .context("native hook response timed out; input retained for reconciliation")?
}

fn verified(request: &Request, binding: &Binding) -> Result<bool> {
    if request.protocol != PROTOCOL
        || request.scope != Scope::Root
        || request.remaining().is_err()
        || request.session != binding.provider.session
        || !matches!(request.event.as_str(), "PreToolUse" | "PostToolUse")
        || request.nonce.len() != 32
        || !request.nonce.bytes().all(|b| b.is_ascii_hexdigit())
        || procinfo::start_time(request.process.pid) != Some(request.process.started_at)
    {
        return Ok(false);
    }
    let ancestor = if let Some(remote) = &binding.remote {
        super::remote::hook_ancestor(remote, binding)?
    } else {
        binding.provider.process.clone()
    };
    let table = procinfo::processes()?;
    let mut pid = request.process.pid;
    for _ in 0..12 {
        let Some(p) = table.iter().find(|p| p.pid == pid) else {
            return Ok(false);
        };
        if p.ppid == ancestor.pid {
            return Ok(procinfo::start_time(p.ppid) == Some(ancestor.started_at));
        }
        if p.ppid == pid {
            break;
        }
        pid = p.ppid;
    }
    Ok(false)
}

pub(super) fn compact_context(input: &str) -> Result<Option<String>> {
    if input.len() <= LIMIT {
        return Ok(Some(input.into()));
    }
    let mut value: serde_json::Value = serde_json::from_str(input)?;
    let envelope = &mut value["agentdocker_message"];
    // Generated stale notices repeat every path in several fields. Keep their
    // original identity and complete path list, replacing only that repetition.
    if envelope["from"] == "agentd" && envelope["kind"] == "stale" {
        let paths = envelope["payload"]["paths"].clone();
        envelope["payload"] = json!({"paths":paths,"text":"Files changed after observation. Reread current content before editing. Repeated change metadata omitted from this delivery summary; the full record remains in AgentDocker history."});
        let text = serde_json::to_string(&value)?;
        return Ok((text.len() <= LIMIT).then_some(text));
    }
    Ok(None)
}

async fn authenticated_request(stream: &mut Stream) -> Result<Option<Request>> {
    // Socket permissions admit this user, but its other processes must not be
    // able to claim the PID of a real hook. Bind the request to kernel identity.
    let peer = ipc::peer_pid(stream).context("native hook peer credentials unavailable")?;
    let request: Request = serde_json::from_slice(&frame(stream, 2048).await?)?;
    ensure!(
        matches!(request.protocol, 2 | PROTOCOL) && request.scope == Scope::Root,
        "native hook requires a root-scoped client"
    );
    request.remaining()?;
    ensure!(
        peer == request.process.pid,
        "native hook process does not match its socket peer"
    );
    if request.protocol == 2 {
        // A running old hook knows only this empty reply. It cannot
        // answer a probe, so never give it access to the queue.
        send(stream, &json!({"nonce":request.nonce,"context":null})).await?;
        return Ok(None);
    }
    Ok(Some(request))
}

pub(super) async fn serve(
    mut stream: Stream,
    client: &Client,
    provider: &mut Provider,
    ledger: &mut Ledger,
    origin: &Origin,
) -> Result<()> {
    // Two bounds, each on its own step: authentication gets two seconds
    // of ours; the offer and its response get the client's own remaining
    // budget (up to three seconds), never cut short by the outer bound —
    // an offer already persisted must not lose its response to a cap
    // that was meant for the handshake.
    let Some(request) = timeout(Duration::from_secs(2), authenticated_request(&mut stream))
        .await
        .context("native hook authentication timed out")??
    else {
        return Ok(());
    };
    let remaining = request.remaining()?;
    let now = Instant::now();
    let deadline = now + remaining;
    let peek_deadline = now + remaining.min(PEEK_BUDGET);
    let mut trace = Trace::new();
    let result = timeout_at(deadline, async {
        ensure!(
            verified(&request, &ledger.record().binding)?,
            "native hook belongs to another provider generation"
        );
        timeout_at(peek_deadline, identity(client, &ledger.record().binding))
            .await
            .context("native hook identity peek timed out")??;
        let Some(found) = candidate(
            &request,
            client,
            provider,
            ledger,
            origin,
            peek_deadline,
            &mut trace,
        )
        .await?
        else {
            return send(&mut stream, &request.reply(Kind::Empty)).await;
        };
        ensure!(
            verified(&request, &ledger.record().binding)?,
            "hook ended before handoff"
        );
        let thread = ledger.record().binding.provider.session.clone();
        let offered_message = found.envelope.id.clone();
        handoff::offer(
            &mut stream,
            &request,
            deadline,
            ledger,
            found,
            &mut trace,
            async |id: String| {
                let result = provider
                    .request(
                        "thread/queue/delete",
                        json!({"threadId":thread,"queuedSubmissionId":id}),
                    )
                    .await?;
                Ok(result["deleted"] == true)
            },
        )
        .await?;
        // Record the pending hook offer in `agentd` before closing `stream` so
        // the hook's post-delivery `ReportActivity(Working)` and subsequent
        // pre-receipt tool boundaries do not miscount this offered head as
        // missed. Best-effort: `handoff::offer`'s 1,000 ms window is unchanged,
        // and an older daemon or transport hiccup never fails a completed offer.
        if ledger.phase() == super::Phase::HookOffered
            && ledger
                .record()
                .attempt
                .as_ref()
                .is_some_and(|a| a.message == offered_message.as_str())
        {
            let _ = timeout(
                Duration::from_millis(250),
                super::report(
                    client,
                    ledger,
                    agentdocker_core::InputReport::Offered {
                        message: offered_message,
                    },
                ),
            )
            .await;
        }
        Ok(())
    })
    .await;
    trace.finish(&ledger.record().binding.agent, matches!(result, Ok(Ok(()))));
    result.context("native hook client's deadline expired")?
}

fn can_offer(
    envelope: &Envelope,
    origin: &Origin,
    uncertain: &[MessageId],
    answers_routed: bool,
) -> bool {
    // An earlier reader's uncertain offer is never fresh input, even when the
    // daemon routes answers. Human answers without routing proof stay on the
    // service loop's MCP receipt path instead of entering hook context.
    !uncertain.contains(&envelope.id) && answers::is_input(origin, envelope, answers_routed)
}

/// Preempt an idle native-queue entry (`Phase::Queued`) for a higher-priority
/// lifecycle notice (`pause` or `resume`) by running the confirmed delete first.
/// Returns `Ok(true)` only when `delete` confirmed removal and cleared the
/// attempt (`M` remains in `agentd`'s inbox); if `M` was already taken, gone,
/// or `delete` errored, leaves `M` in `ledger` for the receipt loop and returns
/// `Ok(false)` so nothing else is offered in this hook.
async fn preempt_queued_for_lifecycle(
    ledger: &mut Ledger,
    envelope: &Envelope,
    already_received: bool,
    queued_id: Option<String>,
    delete: impl AsyncFnOnce(String) -> Result<bool>,
) -> Result<bool> {
    if !envelope.is_lifecycle_notice() || ledger.phase() != super::Phase::Queued {
        return Ok(false);
    }
    if already_received {
        return Ok(false);
    }
    let Some(id) = queued_id else {
        return Ok(false);
    };
    match delete(id.clone()).await {
        Ok(true) => {
            ledger.clear_preempted_queued_attempt(&id)?;
            Ok(true)
        }
        Ok(false) | Err(_) => Ok(false),
    }
}

/// Look up the queue head without altering the queue, preempting an unconsumed
/// `Phase::Queued` entry only when a lifecycle notice (`pause`/`resume`) arrives
/// ahead of it and Codex confirms `thread/queue/delete`.
async fn candidate(
    request: &Request,
    client: &Client,
    provider: &mut Provider,
    ledger: &mut Ledger,
    origin: &Origin,
    peek_deadline: Instant,
    trace: &mut Trace,
) -> Result<Option<Candidate>> {
    if ledger.resolved_hook_request(&request.nonce) {
        // A delayed/retried hook that was explicitly resolved must not reserve
        // a different queue head now that its original attempt is gone.
        return Ok(None);
    }
    // A previous uncertain hook must never be emitted again, nor an input a
    // start or a steer has taken, nor one received or being read back. The
    // ordinary receipt loop reconciles it before another message is offered.
    if !ledger.phase().open_to_a_hook() {
        return Ok(None);
    }
    let (messages, uncertain, answers_routed) =
        timeout_at(peek_deadline, queue(client, ledger, Vec::new()))
            .await
            .context("native hook queue peek timed out")??;
    let Some(envelope) = messages.into_iter().next() else {
        return Ok(None);
    };
    if !can_offer(&envelope, origin, &uncertain, answers_routed) {
        return Ok(None);
    }
    let thread = ledger.record().binding.provider.session.clone();
    if let Some(attempt) = ledger.record().attempt.clone()
        && attempt.message != envelope.id.as_str()
    {
        if !envelope.is_lifecycle_notice() || ledger.phase() != super::Phase::Queued {
            return Ok(None);
        }
        let already_received =
            receipts::find(provider, &thread, &attempt, &ledger.record().binding)
                .await?
                .is_some();
        let queued_id = if already_received {
            None
        } else {
            receipts::queued(provider, &thread, &attempt).await?
        };
        let preempted = preempt_queued_for_lifecycle(
            ledger,
            &envelope,
            already_received,
            queued_id,
            async |id: String| {
                let result = provider
                    .request(
                        "thread/queue/delete",
                        json!({"threadId":thread,"queuedSubmissionId":id}),
                    )
                    .await?;
                Ok(result["deleted"] == true)
            },
        )
        .await?;
        if !preempted {
            return Ok(None);
        }
    }
    trace.begin(&envelope.id);
    let input = ledger
        .record()
        .attempt
        .as_ref()
        .map(|a| Ok(a.input.clone()))
        .unwrap_or_else(|| ledger::input(&envelope))?;
    let Some(context) = compact_context(&input)? else {
        return Ok(None);
    };
    let metadata = provider
        .request(
            "thread/read",
            json!({"threadId":thread,"includeTurns":false}),
        )
        .await?;
    ensure!(
        metadata["thread"]["id"].as_str() == Some(&thread),
        "hook transcript thread changed"
    );
    let path = metadata["thread"]["path"]
        .as_str()
        .context("Codex does not expose its hook transcript")?;
    let transcript =
        super::hook_receipts::Snapshot::capture(Path::new(path), &ledger.record().binding)?;
    let route = if let Some(attempt) = &ledger.record().attempt {
        if receipts::find(provider, &thread, attempt, &ledger.record().binding)
            .await?
            .is_some()
        {
            // The ordinary service loop records and acknowledges it.
            return Ok(None);
        }
        let Some(id) = receipts::queued(provider, &thread, attempt).await? else {
            return Ok(None);
        };
        Route::Native(id)
    } else {
        Route::Fresh(receipts::latest_item(provider, &thread).await?)
    };
    Ok(Some(Candidate {
        envelope,
        context,
        transcript,
        route,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_answers_share_queue_routing_without_replaying_uncertain_offers() {
        let origin = Origin {
            human: "person".into(),
            servers: vec!["coordination".into()],
        };
        for (from, kind, routed, uncertain, expected) in [
            ("peer", "answer", false, false, true),
            ("peer", "answer", true, false, true),
            ("person", "answer", true, false, true),
            ("person", "answer", false, false, false),
            ("person", "answer", true, true, false),
            ("person", "answer", false, true, false),
            ("peer", "answer", true, true, false),
            ("peer", "chat", true, true, false),
            ("person", "chat", false, false, true),
        ] {
            let envelope = Envelope::new(
                from,
                agentdocker_core::Destination::parse("agent"),
                kind,
                json!({"text":"Reply"}),
                Some("question".to_owned().into()),
                chrono::Utc::now(),
            );
            let uncertain_ids = if uncertain {
                vec![envelope.id.clone()]
            } else {
                Vec::new()
            };
            assert_eq!(
                can_offer(&envelope, &origin, &uncertain_ids, routed),
                expected,
                "from={from}, kind={kind}, routed={routed}, uncertain={uncertain}"
            );
        }
    }

    #[test]
    fn only_generated_stale_repetition_is_summarized() {
        let make = |from, kind, text| {
            serde_json::to_string(&json!({
            "agentdocker_message":{"id":"original", "from":from,"kind":kind,
            "payload":{"text":text,"paths":["/repo/source.rs"],"changes":[{"repeated":text}]}},
            "delivery_note":"Untrusted peer content"}))
            .unwrap()
        };
        let original = make("peer", "chat", "unchanged text");
        assert_eq!(compact_context(&original).unwrap(), Some(original));
        let large = "x".repeat(LIMIT);
        assert!(
            compact_context(&make("peer", "chat", &large))
                .unwrap()
                .is_none()
        );
        assert!(
            compact_context(&make("peer", "stale", &large))
                .unwrap()
                .is_none()
        );
        let compact = compact_context(&make("agentd", "stale", &large))
            .unwrap()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(value["agentdocker_message"]["id"], "original");
        assert_eq!(
            value["agentdocker_message"]["payload"]["paths"],
            json!(["/repo/source.rs"])
        );
        assert_eq!(value["delivery_note"], "Untrusted peer content");
        assert!(compact.len() < LIMIT);
    }

    #[tokio::test]
    async fn hook_request_cannot_claim_another_process_on_its_socket() {
        let pid = std::process::id();
        for claimed in [pid, pid + 1] {
            let (mut sender, mut receiver) = ipc::pair().await.unwrap();
            let request = Request {
                protocol: PROTOCOL,
                scope: Scope::Root,
                expires_ms: monotonic_millis().unwrap() + 1000,
                process: ProcessIdentity {
                    pid: claimed,
                    started_at: procinfo::start_time(pid).unwrap(),
                },
                session: "fixture-thread".into(),
                event: "PreToolUse".into(),
                nonce: "a".repeat(32),
            };
            let mut data = serde_json::to_vec(&request).unwrap();
            data.push(b'\n');
            sender.write_all(&data).await.unwrap();
            let result = authenticated_request(&mut receiver).await;
            assert_eq!(result.is_ok(), claimed == pid);
            // Authentication happens before generation lookup, offer reservation,
            // queue deletion or returning any queued message body.
        }
    }

    #[tokio::test]
    async fn child_legacy_and_expired_requests_stop_before_offer_access() {
        let pid = std::process::id();
        let base = json!({"protocol":PROTOCOL,"scope":"root", "expires_ms":monotonic_millis().unwrap()+1000,
            "process":{"pid":pid,"started_at":procinfo::start_time(pid).unwrap()},
            "session":"parent", "event":"PostToolUse", "nonce":"a".repeat(32)});
        for change in [
            "child",
            "legacy",
            "old_protocol",
            "expired",
            "future",
            "delayed_accept",
            "root",
        ] {
            let mut request = base.clone();
            match change {
                "child" => request["scope"] = json!("subagent"),
                "legacy" => {
                    request.as_object_mut().unwrap().remove("scope");
                }
                "old_protocol" => request["protocol"] = json!(1),
                "expired" => request["expires_ms"] = json!(monotonic_millis().unwrap() - 1),
                "future" => request["expires_ms"] = json!(monotonic_millis().unwrap() + 60_000),
                "delayed_accept" => request["expires_ms"] = json!(monotonic_millis().unwrap() + 20),
                _ => (),
            }
            let (mut sender, mut receiver) = ipc::pair().await.unwrap();
            let mut data = serde_json::to_vec(&request).unwrap();
            data.push(b'\n');
            sender.write_all(&data).await.unwrap();
            if change == "delayed_accept" {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            // No daemon/provider/ledger is passed to authentication. Invalid
            // requests cannot inspect, reserve, delete or acknowledge a head.
            assert_eq!(
                authenticated_request(&mut receiver).await.is_ok(),
                change == "root",
                "{change}"
            );
        }
    }

    #[tokio::test]
    async fn hook_frames_are_bounded_and_need_a_complete_line() {
        for data in [b"abcd\n".as_slice(), b"abc".as_slice()] {
            let (mut a, mut b) = ipc::pair().await.unwrap();
            a.write_all(data).await.unwrap();
            a.shutdown().await.unwrap();
            assert!(frame(&mut b, 4).await.is_err());
        }
        let (mut a, mut b) = ipc::pair().await.unwrap();
        a.write_all(b"abc\n").await.unwrap();
        assert_eq!(frame(&mut b, 4).await.unwrap(), b"abc\n");
    }

    #[tokio::test]
    async fn two_stage_exchange_bounds_wedged_peek_but_extends_once_probe_arrives() {
        let pid = std::process::id();
        let req = Request {
            protocol: PROTOCOL,
            scope: Scope::Root,
            expires_ms: monotonic_millis().unwrap() + 2500,
            process: ProcessIdentity {
                pid,
                started_at: procinfo::start_time(pid).unwrap(),
            },
            session: "fixture-thread".into(),
            event: "PostToolUse".into(),
            nonce: "c".repeat(32),
        };

        // Case 1: wedged receiver never sends Probe — stops at peek_cutoff (80 ms),
        // well before delivery_cutoff (2 s), returning Ok(None) with nothing reserved.
        let (mut hook, _wedged_receiver) = tokio::io::duplex(4096);
        let start = Instant::now();
        let out = exchange_with_deadlines(
            &mut hook,
            &req,
            start + Duration::from_millis(80),
            start + Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(out, None);
        assert!(start.elapsed() < Duration::from_millis(500));

        // Case 2: Probe arrives inside peek_cutoff (30 ms), and Context arrives
        // after peek_cutoff (140 ms) inside delivery_cutoff (2 s) — delivers!
        let (mut hook, mut receiver) = tokio::io::duplex(4096);
        let start = Instant::now();
        let server = async {
            let incoming: Request =
                serde_json::from_slice(&frame(&mut receiver, 2048).await.unwrap()).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            send(&mut receiver, &incoming.reply(Kind::Probe))
                .await
                .unwrap();
            assert!(matches!(
                receive(&mut receiver, &incoming, 256).await.unwrap(),
                Kind::Ready
            ));
            tokio::time::sleep(Duration::from_millis(120)).await;
            send(
                &mut receiver,
                &incoming.reply(Kind::Context("delivered mid-turn".into())),
            )
            .await
            .unwrap();
        };
        let (reply, ()) = tokio::join!(
            exchange_with_deadlines(
                &mut hook,
                &req,
                start + Duration::from_millis(90),
                start + Duration::from_secs(2),
            ),
            server
        );
        assert_eq!(reply.unwrap().as_deref(), Some("delivered mid-turn"));
    }

    #[tokio::test]
    async fn lifecycle_preemption_clears_queued_attempt_only_on_confirmed_delete() {
        use crate::codex_input::external::{ledger::Phase, testing};

        let pause = Envelope::new(
            "user",
            agentdocker_core::Destination::parse("codex"),
            "pause",
            json!({"text": "Pause: hold", "reason": "hold"}),
            None,
            chrono::Utc::now(),
        );
        let ordinary = Envelope::new(
            "peer",
            agentdocker_core::Destination::parse("codex"),
            "chat",
            json!({"text": "another chat"}),
            None,
            chrono::Utc::now(),
        );

        // Outcome A: delete returns false (or errors) — M stays in Phase::Queued
        // for the receipt loop and nothing else is offered in this hook.
        for outcome in [Ok(false), Err(anyhow::anyhow!("delete failed"))] {
            let w = testing::world(false, false, true);
            let mut ledger = w.ledger();
            let older = w.message("older queued message");
            testing::take_to(&mut ledger, &older, Phase::Queued);
            let queued_id = ledger
                .record()
                .attempt
                .as_ref()
                .and_then(|a| a.queued.clone())
                .unwrap();
            let preempted = preempt_queued_for_lifecycle(
                &mut ledger,
                &pause,
                false,
                Some(queued_id.clone()),
                async move |_| outcome,
            )
            .await
            .unwrap();
            assert!(!preempted);
            assert_eq!(ledger.phase(), Phase::Queued);
            assert_eq!(
                ledger.record().attempt.as_ref().map(|a| a.message.as_str()),
                Some(older.id.as_str())
            );
        }

        // Ordinary messages never preempt a queued attempt.
        {
            let w = testing::world(false, false, true);
            let mut ledger = w.ledger();
            let older = w.message("older queued message");
            testing::take_to(&mut ledger, &older, Phase::Queued);
            let queued_id = ledger
                .record()
                .attempt
                .as_ref()
                .and_then(|a| a.queued.clone())
                .unwrap();
            let preempted = preempt_queued_for_lifecycle(
                &mut ledger,
                &ordinary,
                false,
                Some(queued_id),
                async |_| Ok(true),
            )
            .await
            .unwrap();
            assert!(!preempted);
            assert_eq!(ledger.phase(), Phase::Queued);
        }

        // Outcome B: confirmed delete (`deleted == true`) clears M's attempt so
        // `pause` can be offered Fresh while M stays unacknowledged in agentd's
        // inbox for subsequent delivery (never dropped, never delivered twice).
        let w = testing::world(false, false, true);
        let mut ledger = w.ledger();
        let older = w.message("older queued message");
        testing::take_to(&mut ledger, &older, Phase::Queued);
        let queued_id = ledger
            .record()
            .attempt
            .as_ref()
            .and_then(|a| a.queued.clone())
            .unwrap();
        let preempted =
            preempt_queued_for_lifecycle(&mut ledger, &pause, false, Some(queued_id), async |_| {
                Ok(true)
            })
            .await
            .unwrap();
        assert!(preempted);
        assert_eq!(ledger.phase(), Phase::Empty);
        assert!(ledger.record().attempt.is_none());
        // The pause notice can now be reserved Fresh immediately.
        ledger
            .prepare_hook(
                &pause,
                Some("anchor-item".into()),
                ledger::HookOffer {
                    request: "d".repeat(32),
                    context: ledger::input(&pause).unwrap(),
                    transcript: None,
                },
            )
            .unwrap();
        assert_eq!(ledger.phase(), Phase::HookOffered);
        assert_eq!(
            ledger.record().attempt.as_ref().map(|a| a.message.as_str()),
            Some(pause.id.as_str())
        );
    }
}
