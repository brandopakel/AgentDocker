//! The last round trip before an irreversible offer. Nothing that crosses
//! the socket before Ready identifies the message or contains its text.
use super::super::hook_receipts::Snapshot;
use super::*;
use std::io::Write;

// Reserve a full second after the probe, even on a fresh offer. A durable
// publication is synchronous and cannot be interrupted safely. Check the
// deadline again afterwards, before starting a delete or returning text.
const PUBLISH: Duration = Duration::from_millis(250);
const DELETE: Duration = Duration::from_millis(500);
const RESPONSE: Duration = Duration::from_millis(150);
const MARGIN: Duration = Duration::from_millis(100);

pub(super) enum Route {
    Native(String),
    Fresh(Option<String>),
}

pub(super) struct Candidate {
    pub envelope: Envelope,
    pub context: String,
    pub transcript: Snapshot,
    pub route: Route,
}

pub(super) async fn offer(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &Request,
    deadline: Instant,
    ledger: &mut Ledger,
    candidate: Candidate,
    trace: &mut Trace,
    delete: impl AsyncFnOnce(String) -> Result<bool>,
) -> Result<()> {
    let window = PUBLISH + DELETE + RESPONSE + MARGIN;
    if deadline.saturating_duration_since(Instant::now()) <= window {
        trace.mark("too_late");
        return send(stream, &request.reply(Kind::Empty)).await;
    }
    let cutoff = deadline - window;
    trace.mark("probe");
    timeout_at(cutoff, send(stream, &request.reply(Kind::Probe))).await??;
    let ready = timeout_at(cutoff, receive(stream, request, 256)).await;
    if Instant::now() >= cutoff || ready.is_err() {
        trace.mark("late_probe");
        return send(stream, &request.reply(Kind::Empty)).await;
    }
    ensure!(
        matches!(ready??, Kind::Ready),
        "native hook readiness expected"
    );

    // The non-repeating side of the boundary. From here on, failure
    // leaves HookOffered intact for exact receipt reconciliation.
    let Candidate {
        envelope,
        context,
        transcript,
        route,
    } = candidate;
    trace.mark("reserve");
    match route {
        Route::Fresh(anchor) => ledger.prepare_hook(
            &envelope,
            anchor,
            ledger::HookOffer {
                request: request.nonce.clone(),
                context: context.clone(),
                transcript: Some(transcript),
            },
        )?,
        Route::Native(id) => {
            ledger.offer_hook(&request.nonce, context.clone(), Some(transcript))?;
            trace.mark("delete");
            let latest = deadline - (RESPONSE + MARGIN);
            ensure!(Instant::now() < latest, "native delete window elapsed");
            let removed = timeout_at(latest.min(Instant::now() + DELETE), delete(id))
                .await
                .context("native delete timed out")??;
            ensure!(removed, "native input handoff was not confirmed");
        }
    }
    trace.mark("response");
    let latest = deadline - MARGIN;
    ensure!(Instant::now() < latest, "native response window elapsed");
    timeout_at(
        latest.min(Instant::now() + RESPONSE),
        send(stream, &request.reply(Kind::Context(context))),
    )
    .await
    .context("native response timed out")?
}

const LOG_LIMIT: u64 = 64 * 1024;

/// Keep stage timings in memory during the exchange. Never log the
/// request, reply or provider error, even for a lost response.
pub(super) struct Trace {
    start: Instant,
    message: Option<MessageId>,
    lines: String,
}

impl Trace {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            message: None,
            lines: String::new(),
        }
    }

    pub(super) fn begin(&mut self, message: &MessageId) {
        // Only the daemon's generated IDs can enter a diagnostic line.
        if message.as_str().len() == 16 && message.as_str().bytes().all(|c| c.is_ascii_hexdigit()) {
            self.message = Some(message.clone());
            self.mark("lookup");
        }
    }

    fn mark(&mut self, stage: &'static str) {
        use std::fmt::Write;
        if let Some(id) = &self.message {
            let _ = writeln!(
                &mut self.lines,
                "{} message={} elapsed_ms={} stage={}",
                chrono::Utc::now().to_rfc3339(),
                id,
                self.start.elapsed().as_millis(),
                stage
            );
        }
    }

    pub(super) fn finish(&mut self, agent: &str, ok: bool) {
        if self.message.is_none() {
            return;
        }
        self.mark(if ok { "end" } else { "interrupted" });
        // Logging cannot change delivery or turn a completed offer into a retry.
        if let Ok(dir) = ledger::directory(&dirs::home(), agent) {
            let _ = self.append(&dir);
        }
    }

    fn append(&self, directory: &Path) -> Result<()> {
        let mut file = dirs::private_file(&directory.join("hook.log"), true, true)?;
        if file.metadata()?.len() + self.lines.len() as u64 > LOG_LIMIT {
            file.set_len(0)?;
        }
        file.write_all(self.lines.as_bytes())?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
