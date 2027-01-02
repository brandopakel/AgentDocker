//! The wait queue, the deadlock check, and what an agent is doing.
//!
//! Three things that turn out to be one thing. Waiting used to be a
//! sleep inside the claim handler: nothing recorded it, so waiters raced
//! when a lease cleared, a ring of agents each holding what the next one
//! wanted could only be broken by TTLs, and "what is this agent doing?"
//! had no better answer than the last line it printed.
//!
//! Recording who waits for what fixes all three. The queue makes waiting
//! fair, the graph over it makes a cycle instantly visible, and an agent
//! in it is blocked on a *named resource held by a named agent* — which
//! is the honest version of the working/blocked/idle a multiplexer has
//! to infer.

use super::*;
use agentdocker_core::status::{self, IdentityStatus, Inputs, Lifecycle};
use agentdocker_core::wait::{self, Priority, Ticket};
use agentdocker_core::{Activity, AgentActivity, Blocked, WaitOutcome};

/// How recently an agent must have acted through the daemon to count as
/// working. Hooks report every tool run and the MCP server every call,
/// so a session that is doing anything touches the daemon far more often
/// than this; a session between turns does not.
const ACTIVE_WINDOW: Duration = Duration::minutes(2);

/// A place in the queue, given up however the wait ends — including when
/// the client simply goes away, which drops the request's future and so
/// this guard with it. Without that, a cancelled claim would sit at the
/// head of a queue forever and starve everyone behind it.
pub(super) struct Waiting<'a> {
    daemon: &'a Daemon,
    ticket: Option<Ticket>,
    resource: ResourceKey,
    requester: AgentId,
}

impl<'a> Waiting<'a> {
    pub(super) fn new(daemon: &'a Daemon, requester: AgentId, resource: ResourceKey) -> Self {
        Self {
            daemon,
            ticket: None,
            resource,
            requester,
        }
    }

    pub(super) fn ticket(&self) -> Option<Ticket> {
        self.ticket
    }

    /// Wait as `requester` instead, before any place is taken: the record
    /// a claim resolved was folded into the one that stays. A record with
    /// a place in a queue is never folded, so there is no ticket to move.
    pub(super) fn follow(&mut self, requester: AgentId) {
        debug_assert!(self.ticket.is_none(), "a waiting record is not folded");
        if self.ticket.is_none() {
            self.requester = requester;
        }
    }

    /// Take a place, announcing where in the queue it landed.
    ///
    /// Takes the lock the caller already holds. The deadlock check and
    /// this join have to happen without letting go of it: the daemon
    /// serves each connection on its own task, so two claims that both
    /// looked before either joined would each see no cycle and both wait
    /// out their deadlines instead of the ring being broken at one.
    pub(super) fn join_locked(&mut self, state: &mut State, mode: LeaseMode, priority: Priority) {
        if self.ticket.is_some() {
            return;
        }
        let ticket = state.waiting.join(
            self.requester.clone(),
            self.resource.clone(),
            mode,
            priority,
            Utc::now(),
        );
        self.ticket = Some(ticket);
        let position = state.waiting.position(ticket).unwrap_or(0);
        state.emit(EventKind::LeaseWaiting {
            resource: self.resource.clone(),
            requester: self.requester.clone(),
            position,
        });
    }

    /// Say that a wait ended without one ever having begun — the
    /// deadlock refusal, which never joins the queue but is still a wait
    /// that ended, and whose outcome subscribers are told to expect.
    pub(super) fn never_started(&self, state: &mut State, outcome: WaitOutcome) {
        state.emit(EventKind::LeaseWaitEnded {
            resource: self.resource.clone(),
            requester: self.requester.clone(),
            outcome,
        });
    }

    /// Give the place up, in the hold that decided the claim's answer.
    ///
    /// Every answer a waiting claim gives — a lease, a timeout, a refusal —
    /// is decided under the state lock, and its place has to go in that
    /// same hold. Given up later, it would stay in the queue after the
    /// claim had its answer, where another claim could pick it as a ring's
    /// victim: a granted claim announced as deadlocked, or a deadlocked
    /// one answering something else. The caller has seen
    /// [`Self::deadlocked`] answer nothing in this hold, so the wait is
    /// still queued and this says it ended. Idempotent, so the guard's
    /// drop cannot count it twice.
    pub(super) fn end_locked(&mut self, state: &mut State, outcome: WaitOutcome) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        // A wait another claim already ended to break a ring was said to
        // end then, and is not said again.
        if state.waiting.leave(ticket).is_none() {
            return;
        }
        // Whoever is now at the head of this queue is asleep until
        // something says otherwise, and this is that something.
        state.emit(EventKind::LeaseWaitEnded {
            resource: self.resource.clone(),
            requester: self.requester.clone(),
            outcome,
        });
    }

    /// The ring this wait was ended to break, when another claim chose it
    /// as the ring's victim. Its place is already gone and its
    /// `lease_wait_ended` already said; this forgets the ticket, so the
    /// claim answers `deadlock` and nothing is said twice.
    pub(super) fn deadlocked(&mut self, state: &mut State) -> Option<Vec<Blocked>> {
        let ticket = self.ticket?;
        let cycle = state.waiting.deadlocked(ticket)?.to_vec();
        state.waiting.leave(ticket);
        self.ticket = None;
        Some(cycle)
    }
}

/// Only a claim that went away without an answer — its client gone, its
/// future dropped — still holds a place here; every answer gives the
/// place up in its own hold ([`Waiting::end_locked`]).
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.ticket.is_none() {
            return;
        }
        let mut state = lock(&self.daemon.state);
        self.end_locked(&mut state, WaitOutcome::Cancelled);
    }
}

/// Where a test may hold one agent's claim (`Daemon::claim_hold`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClaimPoint {
    /// Woken from its wait (or out of time), before the hold that decides
    /// what the wake means.
    Woken,
    /// After that hold, before the claim answers what it decided.
    Decided,
    /// After the hold in which an attempt gave the claim its answer — a
    /// lease, say — before it is returned.
    Answered,
}

/// A test's hold: the point, the agent whose claim stops there, and the
/// barrier it waits at twice — once to say it arrived, once to go on.
#[cfg(test)]
pub(super) type ClaimHold = (ClaimPoint, AgentId, Arc<tokio::sync::Barrier>);

#[cfg(test)]
impl Daemon {
    /// Stop here if a test asked this agent's claim to stop at `point`.
    pub(super) async fn claim_pause(&self, point: ClaimPoint, agent: &AgentId) {
        let hold = {
            let mut hold = lock(&self.claim_hold);
            if hold
                .as_ref()
                .is_some_and(|(at, who, _)| *at == point && who == agent)
            {
                hold.take()
            } else {
                None
            }
        };
        if let Some((_, _, barrier)) = hold {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
}

impl State {
    pub(super) fn report_adapter(
        &mut self,
        reference: &str,
        adapter: agentdocker_core::AdapterKind,
        contact: agentdocker_core::AdapterContact,
        now: DateTime<Utc>,
    ) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        let mut record = self.registry.get(&id).expect("resolved agent").clone();
        if !record.status.is_live()
            || record.spec.runtime == agentdocker_core::HUMAN_RUNTIME
            || !contact.current_for(record.process_started_at, now)
            || (adapter == agentdocker_core::AdapterKind::Hooks
                // RuntimeSpec::hooks names a hook configuration file.
                // OpenCode reports the same contact from a server plug-in.
                && record.spec.runtime != "opencode"
                && !agentdocker_core::runtime::RUNTIMES
                    .iter()
                    .any(|runtime| runtime.name == record.spec.runtime && runtime.hooks))
        {
            return Response::error(
                ErrorCode::Invalid,
                "adapter contact has no matching live process or is stale",
            );
        }
        if record
            .adapter_contacts
            .get(&adapter)
            .is_some_and(|previous| {
                previous.process_started_at == contact.process_started_at
                    && contact.observed_at - previous.observed_at < Duration::seconds(30)
            })
        {
            return Response::Ok;
        }
        record.adapter_contacts.insert(adapter, contact.clone());
        let event = agentdocker_core::Event::new(
            agentdocker_core::EventKind::AdapterContactReported {
                agent: id.clone(),
                adapter,
                contact,
            },
            now,
        );
        let _ = self.transition(
            "adapter contact",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(&id).expect("resolved agent") = record.clone();
            },
        );
        self.write_failure().unwrap_or(Response::Ok)
    }

    pub(super) fn report_pty_channel(
        &mut self,
        reference: &str,
        process_started_at: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        report: agentdocker_core::PtyChannelReport,
        token: Option<&str>,
        now: DateTime<Utc>,
    ) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        // External PTY channel reports (Surface B) must always authenticate
        // with the bound controller's token (`F2`); Surface A calls
        // `apply_pty_channel_report` internally from `supervisor.rs`.
        match self.binding_for(&id, token) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Response::error(
                    ErrorCode::Forbidden,
                    "this agent has no bound input controller; a bound controller token is required",
                );
            }
            Err(refusal) => return *refusal,
        }
        self.apply_pty_channel_report(&id, process_started_at, observed_at, report, now)
    }

    pub(super) fn apply_pty_channel_report(
        &mut self,
        id: &AgentId,
        process_started_at: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        mut report: agentdocker_core::PtyChannelReport,
        now: DateTime<Utc>,
    ) -> Response {
        use agentdocker_core::pty_channel::{
            PtyChannelRecord, PtyChannelReport, PtyTurnEnd, derive_hook_gates,
            latest_completed_turn,
        };
        let Some(mut record) = self.registry.get(id).cloned() else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        if !record.status.is_live()
            || record.process_started_at != Some(process_started_at)
            || record.spec.runtime != "antigravity"
        {
            return Response::error(
                ErrorCode::Invalid,
                "pty channel report has no matching live Antigravity process",
            );
        }
        if observed_at > now + Duration::seconds(5)
            || now - observed_at >= Duration::minutes(5)
            || record
                .pty_channel
                .as_ref()
                .is_some_and(|pty| observed_at < pty.reported_at)
        {
            return Response::error(
                ErrorCode::Invalid,
                "pty channel report is stale or in the future",
            );
        }
        if let PtyChannelReport::State {
            typing_until: Some(until),
            ..
        } = &report
            && !agentdocker_core::typing::plausible(*until, observed_at)
        {
            return Response::error(
                ErrorCode::Invalid,
                "a hold for typing must end within one quiet window of its observation",
            );
        }
        if let PtyChannelReport::State {
            idle_since: Some(since),
            ..
        } = &report
            && *since > observed_at
        {
            return Response::error(
                ErrorCode::Invalid,
                "an idle composer cannot have stood since after its own observation",
            );
        }
        let surface = match &report {
            PtyChannelReport::State { surface, .. }
            | PtyChannelReport::WakeInjected { surface, .. }
            | PtyChannelReport::WakeTimedOut { surface, .. } => *surface,
        };
        let mut woken_for_timeout: Option<Vec<MessageId>> = None;
        if let PtyChannelReport::WakeInjected { messages, .. } = &mut report {
            let queued = self.inboxes.get(id);
            messages.retain(|msg_id| {
                queued.is_some_and(|queue| {
                    queue
                        .iter()
                        .any(|envelope| &envelope.id == msg_id && envelope.kind != "stale")
                })
            });
            self.remember_pty_wake_senders(id, messages);
        } else if matches!(report, PtyChannelReport::WakeTimedOut { .. }) {
            woken_for_timeout = record
                .pty_channel
                .as_ref()
                .and_then(|pty| pty.wake_in_flight.as_ref())
                .map(|wake| wake.messages.clone());
        }

        let blocked = agentdocker_core::provider_block(&record, self.registry.all()).is_some();
        let (lifecycle, turn_end) = derive_hook_gates(&record, blocked, observed_at);
        let idle_gates_open = lifecycle.allows_wake()
            && matches!(turn_end, PtyTurnEnd::Allow | PtyTurnEnd::CancelQuiet { .. });
        let clean_turn_after = latest_completed_turn(&record);

        let mut pty = record
            .pty_channel
            .clone()
            .filter(|pty| pty.for_generation(Some(process_started_at)))
            .unwrap_or_else(|| PtyChannelRecord::new(process_started_at, surface, observed_at));
        pty.apply_report(report, observed_at, idle_gates_open, clean_turn_after);
        if record.pty_channel.as_ref() == Some(&pty) {
            return Response::Ok;
        }
        record.pty_channel = Some(pty.clone());
        let event = Event::new(
            EventKind::AgentPtyChannelUpdated {
                agent: id.clone(),
                pty_channel: pty,
            },
            now,
        );
        let committed = self.transition(
            "pty channel report",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(id).expect("resolved agent") = record.clone();
            },
        );
        if committed == Persisted::Committed
            && let Some(unread) = woken_for_timeout
            && !unread.is_empty()
        {
            self.notify_pty_wake_unread(id, &unread, now);
        }
        self.write_failure().unwrap_or(Response::Ok)
    }

    pub(super) fn settle_pty_wake_ack(
        &mut self,
        id: &AgentId,
        acknowledged: &[MessageId],
        now: DateTime<Utc>,
    ) {
        use agentdocker_core::pty_channel::WakeAckOutcome;
        let Some(mut record) = self.registry.get(id).cloned() else {
            return;
        };
        let Some(mut pty) = record
            .pty_channel
            .clone()
            .filter(|pty| pty.for_generation(record.process_started_at))
        else {
            return;
        };
        let outcome = pty.note_acknowledged(acknowledged, now);
        if outcome == WakeAckOutcome::Ordinary {
            return;
        }
        record.pty_channel = Some(pty.clone());
        let event = Event::new(
            EventKind::AgentPtyChannelUpdated {
                agent: id.clone(),
                pty_channel: pty,
            },
            now,
        );
        let committed = self.transition(
            "pty wake acknowledgement",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(id).expect("resolved agent") = record.clone();
            },
        );
        if committed != Persisted::Committed {
            return;
        }
        match outcome {
            WakeAckOutcome::Ordinary => {}
            WakeAckOutcome::CompletedInFlight => {
                if let Some(known) = self.standbys.pty_senders.get_mut(id) {
                    for msg_id in acknowledged {
                        known.remove(msg_id);
                    }
                    if known.is_empty() {
                        self.standbys.pty_senders.remove(id);
                    }
                }
            }
            WakeAckOutcome::CompletedLate { messages } => {
                self.notify_pty_wake_read_late(id, &messages, now);
            }
        }
    }

    pub(super) fn report_input(
        &mut self,
        reference: &str,
        process_started_at: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        report: agentdocker_core::InputReport,
        token: Option<&str>,
        now: DateTime<Utc>,
    ) -> Response {
        use agentdocker_core::{InputDelivery, InputReceipt, InputReport};
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        // While a controller is bound, only it reports: readiness and
        // receipts for this queue are its evidence, nobody else's.
        let bound = match self.binding_for(&id, token) {
            Ok(binding) => binding.is_some(),
            Err(refusal) => return *refusal,
        };
        let mut record = self.registry.get(&id).expect("resolved agent").clone();
        let codex = agentdocker_host::provider_input::is_codex_input(&record);
        let claude = record.container.is_none() && record.spec.runtime == "claude-code";
        if !record.status.is_live()
            || record.process_started_at != Some(process_started_at)
            || (!codex && !claude && !bound)
        {
            return Response::error(
                ErrorCode::Invalid,
                "input report has no matching live provider process",
            );
        }
        if observed_at > now
            || now - observed_at >= Duration::minutes(5)
            || record
                .input_delivery
                .as_ref()
                .is_some_and(|d| observed_at < d.reported_at)
        {
            return Response::error(ErrorCode::Invalid, "input report is stale or in the future");
        }
        let mut held = None;
        let mut delivery = record.input_delivery.clone().unwrap_or(InputDelivery {
            retained: None,
            process_started_at,
            paused: false,
            pause_reason: None,
            reported_at: observed_at,
            received: None,
            received_at: None,
            typing_until: None,
        });
        let previous = delivery.retained_for(Some(process_started_at)).cloned();
        delivery.retained = previous.clone();
        let previous_offered = record.offered_input.clone();
        let mut offered = record
            .offered_input
            .clone()
            .filter(|o| o.process_started_at == process_started_at);
        let mut received = false;
        match report {
            InputReport::Received { mut input } => {
                let provider_matches = bound
                    || match input.receipt {
                        InputReceipt::Codex { .. } => codex,
                        InputReceipt::ClaudeChannel => claude,
                    };
                if !input.valid() || !provider_matches {
                    return Response::error(ErrorCode::Invalid, "invalid provider input receipt");
                }
                // Preserve ACK idempotence, including a batch that repeats an
                // older receipt alongside a newly received queue head. Unknown
                // IDs are no-ops and can never create provider evidence.
                let queued = self.inboxes.get(&id);
                input.messages.retain(|message| {
                    queued.is_some_and(|queue| queue.iter().any(|envelope| &envelope.id == message))
                });
                if input.messages.is_empty() {
                    return Response::Ok;
                }
                received = previous
                    .as_ref()
                    .is_some_and(|old| input.messages.contains(&old.message));
                if offered
                    .as_ref()
                    .is_some_and(|o| input.messages.contains(&o.message))
                {
                    offered = None;
                }
                if delivery.received.as_ref() != Some(&input) {
                    delivery.received_at = Some(now);
                    delivery.received = Some(input);
                }
                delivery.paused = false;
                delivery.pause_reason = None;
                // What was held has gone in.
                delivery.typing_until = None;
            }
            // A heartbeat says nothing about the person's typing: a hold
            // in force lasts until its own time.
            InputReport::Ready => {
                delivery.paused = false;
                delivery.pause_reason = None;
                if offered.as_ref().is_some_and(|o| {
                    !self
                        .inboxes
                        .get(&id)
                        .is_some_and(|q| q.iter().any(|m| m.id == o.message))
                }) {
                    offered = None;
                }
            }
            InputReport::Offered { message } => {
                let Some(head) = self.pending_head_for_bound_receiver(
                    &id,
                    &record,
                    bound,
                    process_started_at,
                    &delivery,
                    &message,
                ) else {
                    return Response::error(
                        ErrorCode::Invalid,
                        "offered input must name this bound receiver's pending head",
                    );
                };
                offered = Some(agentdocker_core::agent::OfferedInput {
                    process_started_at,
                    message: head.id,
                });
            }
            InputReport::Paused { reason, retained } => {
                if reason.trim().is_empty()
                    || reason.len() > agentdocker_core::input::PAUSE_REASON_BYTES
                    || reason.chars().any(char::is_control)
                {
                    return Response::error(
                        ErrorCode::Invalid,
                        "pause reason must be plain text, 1 to 2048 bytes",
                    );
                }
                if let Some(message) = retained {
                    let Some(head) = self.pending_head_for_bound_receiver(
                        &id,
                        &record,
                        bound,
                        process_started_at,
                        &delivery,
                        &message,
                    ) else {
                        return Response::error(
                            ErrorCode::Invalid,
                            "retained input must name this bound receiver's pending head",
                        );
                    };
                    delivery.retained = Some(agentdocker_core::input::RetainedInput {
                        message,
                        from: head.from.clone(),
                    });
                }
                offered = None;
                delivery.paused = true;
                delivery.pause_reason = Some(reason);
                delivery.typing_until = None;
            }
            // Only a hold the rule could have made: over after it was
            // observed and within one quiet window of it. It is no evidence
            // that a pause is over.
            InputReport::HeldForTyping { until } => {
                if !agentdocker_core::typing::plausible(until, observed_at) {
                    return Response::error(
                        ErrorCode::Invalid,
                        "a hold for typing must end within one quiet window of its observation",
                    );
                }
                held = Some(until);
                delivery.typing_until = Some(until);
            }
        }
        if !delivery.paused {
            // A heartbeat cannot undo a retained offer. A provider receipt
            // arrives before ACK. A manual readback ACKs the exact head
            // first and only then allows delivery to report ready.
            if let Some(old) = &previous
                && !received
                && self
                    .inboxes
                    .get(&id)
                    .is_some_and(|q| q.iter().any(|m| m.id == old.message))
            {
                return Response::error(
                    ErrorCode::Conflict,
                    "retained input is still waiting for review",
                );
            }
            delivery.retained = None;
        }
        delivery.process_started_at = process_started_at;
        delivery.reported_at = observed_at;
        if record.input_delivery.as_ref() == Some(&delivery) && previous_offered == offered {
            return Response::Ok;
        }
        if record
            .input_delivery
            .as_ref()
            .is_some_and(|previous| observed_at == previous.reported_at)
        {
            return Response::error(
                ErrorCode::Invalid,
                "input report conflicts with another observation at the same time",
            );
        }
        record.input_delivery = Some(delivery.clone());
        record.offered_input = offered;
        let changed = delivery.retained != previous;
        let kind = match (&delivery.retained, &previous, held) {
            (Some(head), _, _) if changed => EventKind::InputRetained {
                agent: id.clone(),
                message: head.message.clone(),
                from: head.from.clone(),
            },
            (None, Some(head), _) => EventKind::InputRetentionCleared {
                agent: id.clone(),
                message: head.message.clone(),
                received,
            },
            (_, _, Some(until)) => EventKind::InputHeldForTyping {
                agent: id.clone(),
                until,
            },
            _ => EventKind::InputDeliveryReported {
                agent: id.clone(),
                delivery: delivery.clone(),
            },
        };
        let event = agentdocker_core::Event::new(kind, now);
        let _ = self.transition(
            "input delivery report",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(&id).expect("resolved agent") = record.clone();
            },
        );
        if let Some(error) = self.write_failure() {
            return error;
        }
        self.clear_settled_missed_delivery(&id, now);
        if changed {
            if let Some(head) = &previous {
                self.retained_notices(&record, head, Some(received));
            }
            if let Some(head) = &delivery.retained {
                self.retained_notices(&record, head, None);
            }
        }
        Response::Ok
    }

    /// Validate that `message` names this bound receiver's unsettled pending
    /// head — either the ordered head or the first deliverable ordinary
    /// message in `order_inbox_for_read` (a committed lifecycle notice may
    /// move ahead of an already-offered ordinary head).
    fn pending_head_for_bound_receiver(
        &self,
        id: &AgentId,
        record: &AgentRecord,
        bound: bool,
        process_started_at: DateTime<Utc>,
        delivery: &agentdocker_core::InputDelivery,
        message: &MessageId,
    ) -> Option<Envelope> {
        self.inboxes
            .get(id)
            .and_then(|queue| {
                let ordered = agentdocker_core::message::order_inbox_for_read(queue, |msg_id| {
                    self.held_answers.contains_key(msg_id)
                });
                let ordered_head = ordered.first().cloned();
                let ordinary_head = ordered
                    .into_iter()
                    .find(|envelope| !envelope.is_lifecycle_notice());
                ordered_head
                    .into_iter()
                    .chain(ordinary_head)
                    .find(|candidate| &candidate.id == message)
            })
            .filter(|head| {
                bound
                    // A receipt precedes its ACK. The head can still be queued
                    // when it is already settled.
                    && !delivery
                        .received
                        .as_ref()
                        .is_some_and(|r| r.messages.contains(&head.id))
                    && !self.held_answers.contains_key(&head.id)
                    && record.input_binding.as_ref().is_some_and(|binding| {
                        binding.provider.process.started_at == process_started_at
                            && Some(binding.provider.process.pid) == record.pid
                            && !binding.uncertain.contains(message)
                    })
            })
    }

    /// Front unoffered waiting message in `record`'s ordered delivery queue
    /// whose `sent_at <= as_of`, together with the earliest `sent_at` among
    /// all currently unoffered waiting messages.
    pub(super) fn unoffered_waiting_head(
        &self,
        record: &AgentRecord,
        as_of: DateTime<Utc>,
    ) -> Option<(Envelope, DateTime<Utc>)> {
        let queue = self.inboxes.get(&record.id)?;
        let ordered = agentdocker_core::message::order_inbox_for_read(queue, |msg_id| {
            self.held_answers.contains_key(msg_id)
        });
        let received_for_run = |msg_id: &MessageId| {
            record.input_delivery.as_ref().is_some_and(|d| {
                Some(d.process_started_at) == record.process_started_at
                    && d.received
                        .as_ref()
                        .is_some_and(|r| r.messages.contains(msg_id))
            })
        };
        let offered_for_run = |msg_id: &MessageId| {
            record.offered_input.as_ref().is_some_and(|o| {
                Some(o.process_started_at) == record.process_started_at && &o.message == msg_id
            })
        };
        let offered_to_opencode = |msg_id: &MessageId| {
            record.spec.runtime == "opencode" && record.legacy_offers.contains_key(msg_id)
        };
        let mut head: Option<Envelope> = None;
        let mut oldest: Option<DateTime<Utc>> = None;
        for envelope in ordered {
            if envelope.sent_at > as_of
                || received_for_run(&envelope.id)
                || offered_for_run(&envelope.id)
                || offered_to_opencode(&envelope.id)
            {
                continue;
            }
            oldest = Some(oldest.map_or(envelope.sent_at, |prev| prev.min(envelope.sent_at)));
            if head.is_none() {
                head = Some(envelope);
            }
        }
        Some((head?, oldest?))
    }

    /// Clear `record.missed_delivery` and emit `InputBoundaryCleared` once its
    /// tracked message has been acknowledged, received, or handed to OpenCode.
    pub(super) fn clear_settled_missed_delivery(&mut self, id: &AgentId, now: DateTime<Utc>) {
        let Some(mut record) = self.registry.get(id).cloned() else {
            return;
        };
        let Some(missed) = &record.missed_delivery else {
            return;
        };
        let still_waiting = self
            .unoffered_waiting_head(&record, now)
            .is_some_and(|(head, _)| head.id == missed.message);
        if still_waiting {
            return;
        }
        record.missed_delivery = None;
        let event = Event::new(EventKind::InputBoundaryCleared { agent: id.clone() }, now);
        let _ = self.transition(
            "clear missed boundary",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                *state.registry.get_mut(id).expect("resolved agent") = record.clone();
            },
        );
    }

    pub(super) fn report_activity(
        &mut self,
        reference: &str,
        observation: agentdocker_core::ActivityObservation,
        now: DateTime<Utc>,
    ) -> Response {
        // A client reports what it saw itself; who else observed is the
        // daemon's to say, and only the daemon reads herdr and Codex's
        // shared server.
        if observation.source.is_some() {
            return Response::error(
                ErrorCode::Invalid,
                "an activity report names no source: only the daemon observes for an agent",
            );
        }
        if observation.current(now).is_none() {
            return Response::error(
                ErrorCode::Invalid,
                "activity observation is stale or in the future",
            );
        }
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        self.record_activity(&id, observation, now)
    }

    /// Record an observation of `id`'s activity — its adapter's, or one the
    /// daemon made — and say so with `agent_activity_reported`. One older
    /// than the record's is ignored, and so is one that a current
    /// observation from a source outranking its own keeps off
    /// (`ActivityObservation::keeps_off`: Codex's shared server over herdr).
    pub(super) fn record_activity(
        &mut self,
        id: &AgentId,
        observation: agentdocker_core::ActivityObservation,
        now: DateTime<Utc>,
    ) -> Response {
        if observation.current(now).is_none() {
            return Response::error(
                ErrorCode::Invalid,
                "activity observation is stale or in the future",
            );
        }
        let Some(record) = self.registry.get(id) else {
            return Response::error(ErrorCode::NotFound, "no such agent");
        };
        let id = id.clone();
        let mut record = record.clone();
        if !record.status.is_live() {
            return Response::error(
                ErrorCode::Invalid,
                "cannot report activity for a finished agent",
            );
        }
        if record.reported_activity.as_ref().is_some_and(|previous| {
            previous.observed_at >= observation.observed_at || previous.keeps_off(&observation, now)
        }) {
            return Response::Ok;
        }
        // A wait's detail is kept only as one bounded, printable line that
        // reads like no secret, whoever sent it; and a plain repeat of a
        // detailed wait keeps what the first said.
        let observation = observation.settled(record.reported_activity.as_ref());
        // Preserve the observation's age. Using receipt time here would let a
        // delayed idle report fall back to "working" after its own expiry.
        // What another observer saw is not the agent's own contact.
        if observation.source.is_none() {
            record.last_seen = record.last_seen.max(observation.observed_at);
        }
        // A first-hand word is remembered apart from the observation a
        // weaker one may later replace, and takes off for good a judgment
        // of a screen read before it: nothing weaker that follows brings
        // the judgment back, and a call still out for such a screen is
        // refused when it returns (`ScreenJudgment::superseded_on`).
        if observation.evidence() == status::Evidence::Strong {
            record.first_hand_at =
                Some(record.first_hand_at.map_or(observation.observed_at, |at| {
                    at.max(observation.observed_at)
                }));
        }
        let superseded = record
            .judged
            .as_ref()
            .is_some_and(|judged| judged.superseded_by(&observation));
        if superseded {
            record.judged = None;
        }
        record.reported_activity = Some(observation.clone());
        let mut boundary_event = None;
        if observation.source.is_none() && record.spec.runtime != agentdocker_core::HUMAN_RUNTIME {
            let blocked = agentdocker_core::provider_block(&record, self.registry.all()).is_some();
            if observation.activity != agentdocker_core::ReportedActivity::Working
                || observation.turn_end.is_some()
                || blocked
            {
                if record.missed_delivery.take().is_some() {
                    boundary_event = Some(EventKind::InputBoundaryCleared { agent: id.clone() });
                }
            } else if let Some((head, oldest_waiting_at)) =
                self.unoffered_waiting_head(&record, observation.observed_at)
            {
                let consecutive = match &record.missed_delivery {
                    Some(prev)
                        if prev.process_started_at == record.process_started_at
                            && prev.message == head.id =>
                    {
                        prev.consecutive.saturating_add(1)
                    }
                    _ => 1,
                };
                record.missed_delivery = Some(agentdocker_core::agent::MissedDelivery {
                    process_started_at: record.process_started_at,
                    message: head.id.clone(),
                    kind: head.kind.clone(),
                    oldest_waiting_at,
                    consecutive,
                    last_missed_at: observation.observed_at,
                });
                boundary_event = Some(EventKind::InputBoundaryMissed {
                    agent: id.clone(),
                    message: head.id,
                    kind: head.kind,
                    consecutive,
                });
            } else if record.missed_delivery.take().is_some() {
                boundary_event = Some(EventKind::InputBoundaryCleared { agent: id.clone() });
            }
        }
        let mut events = vec![Event::new(
            EventKind::AgentActivityReported {
                agent: id.clone(),
                observation,
            },
            now,
        )];
        if superseded {
            events.push(Event::new(
                EventKind::AgentJudgmentCleared {
                    agent: id.clone(),
                    reason: agentdocker_core::judgment::ClearReason::Superseded
                        .as_str()
                        .to_owned(),
                },
                now,
            ));
        }
        if let Some(kind) = boundary_event {
            events.push(Event::new(kind, now));
        }
        let _ = self.commit(
            "activity report",
            events,
            |store, events| store.agent_transition_events(&record, events),
            |state, _, ()| {
                *state.registry.get_mut(&id).expect("resolved agent") = record.clone();
            },
        );
        self.write_failure().unwrap_or(Response::Ok)
    }

    /// Whether it is this waiter's turn. A claim with no ticket has not
    /// waited yet and may always try. For a resource with `free_slots` open
    /// slots (`1` for ordinary single-holder resources), the top
    /// `free_slots` waiters in queue order may attempt.
    pub(super) fn may_attempt(&self, ticket: Option<Ticket>, free_slots: usize) -> bool {
        ticket.is_none_or(|ticket| {
            free_slots > 0
                && self
                    .waiting
                    .position(ticket)
                    .is_some_and(|position| position < free_slots)
        })
    }

    /// Would waiting for this close a cycle? Built from the two tables
    /// the daemon already keeps, so there is no separate graph to keep
    /// in step with them.
    pub(super) fn deadlock(
        &self,
        requester: &AgentId,
        resource: &ResourceKey,
        build_slots: usize,
    ) -> Option<Vec<Blocked>> {
        let holders: Vec<(ResourceKey, AgentId)> = self
            .leases
            .all()
            .into_iter()
            .map(|lease| (lease.resource.clone(), lease.holder.clone()))
            .collect();
        let waits: Vec<(AgentId, ResourceKey)> = self
            .waiting
            .all()
            .iter()
            .map(|w| (w.agent.clone(), w.resource.clone()))
            .collect();
        let mut capacities = HashMap::new();
        if build_slots > 1 {
            capacities.insert(
                ResourceKey::new(agentdocker_core::config::BUILD_SLOT_RESOURCE),
                build_slots,
            );
        }
        wait::deadlock_with_capacities(requester, resource, &holders, &waits, &capacities)
    }

    /// Before a claim agrees to wait: break every ring its wait would
    /// close, each at the wait `wait::victim` picks — the lowest priority,
    /// the youngest among equals, this claim counting as the youngest of
    /// all. An older wait it picks is ended here (`lease_deadlock` naming
    /// it, then its `lease_wait_ended {outcome: deadlock}`), and its claim
    /// answers `deadlock` when it wakes; then this claim looks again, since
    /// another ring may remain. Each pass ends one queued wait, so it
    /// stops. The ring is returned when this claim is the victim; nothing
    /// for it is said yet but `lease_deadlock`.
    ///
    /// Called under the same hold of the state lock as the join that
    /// follows it, so a ring is broken exactly once.
    pub(super) fn break_rings(
        &mut self,
        requester: &AgentId,
        resource: &ResourceKey,
        priority: Priority,
        build_slots: usize,
    ) -> Option<Vec<Blocked>> {
        while let Some(cycle) = self.deadlock(requester, resource, build_slots) {
            let victim = wait::victim(&cycle, priority, self.waiting.all());
            let ended = victim
                .ticket
                .and_then(|ticket| self.waiting.break_ring(ticket, cycle.clone()));
            let step = if ended.is_some() { victim.step } else { 0 };
            self.emit(EventKind::LeaseDeadlock {
                cycle: cycle.clone(),
                victim: cycle.get(step).cloned(),
            });
            let Some(waiter) = ended else {
                return Some(cycle);
            };
            warn!(
                agent = %waiter.agent.short(),
                resource = %waiter.resource,
                by = %requester.short(),
                "wait ended to break a deadlock"
            );
            self.emit(EventKind::LeaseWaitEnded {
                resource: waiter.resource,
                requester: waiter.agent,
                outcome: WaitOutcome::Deadlock,
            });
        }
        None
    }

    /// What one agent is doing, from what the daemon recorded — and,
    /// where the opt-in judge read its quiet screen as waiting on the
    /// person, raised to that. A judgment only raises working, idle or
    /// unknown; it never stands over anything else.
    pub(super) fn activity_of(&self, record: &AgentRecord, now: DateTime<Utc>) -> Activity {
        let recorded = self.recorded_activity_of(record, now);
        match record.judged.as_ref().filter(|j| j.stands_for(record)) {
            Some(judgment) => agentdocker_core::judgment::raise(recorded, judgment),
            None => recorded,
        }
    }

    /// What one agent is doing, from what the daemon recorded rather
    /// than from anything it printed.
    pub(super) fn recorded_activity_of(
        &self,
        record: &AgentRecord,
        now: DateTime<Utc>,
    ) -> Activity {
        if !record.status.is_live() {
            return Activity::Finished;
        }
        if record.status == AgentStatus::Created {
            return Activity::Starting;
        }
        if let Some(waiter) = self.waiting.waiting_for(&record.id) {
            return Activity::Blocked {
                resource: waiter.resource.clone(),
                held_by: self
                    .leases
                    .holders_of(&waiter.resource)
                    .into_iter()
                    .map(|lease| lease.holder.clone())
                    .collect(),
                since: waiter.since,
            };
        }
        if let Some(observation) = counting_observation(record, now) {
            return observation.current(now).unwrap_or(Activity::Unknown);
        }
        if recent_contact(record, now) {
            Activity::Working {
                since: record.last_seen,
            }
        } else {
            Activity::Unknown
        }
    }

    /// The askers of questions still open at `now`, by id.
    fn asking(&self, now: DateTime<Utc>) -> HashSet<String> {
        self.questions
            .values()
            .filter(|question| !question.expired(now))
            .map(|question| question.from.clone())
            .collect()
    }

    /// The three-part answer to what one agent is up to
    /// ([`agentdocker_core::status`]), from the same facts as
    /// [`Self::activity_of`]: its lifecycle, its place in the lease queue,
    /// a question of its the person has not answered (`asking`, the open
    /// questions' askers, gathered once for many records), the observation
    /// that counts for it, a judgment that still stands, and contact. None
    /// for a person's own record: a person has no turns to report.
    fn identity_status_of(
        &self,
        record: &AgentRecord,
        now: DateTime<Utc>,
        asking: &HashSet<String>,
    ) -> Option<IdentityStatus> {
        if humans::is_human(record) {
            return None;
        }
        Some(status::derive(&Inputs {
            lifecycle: Lifecycle::from(&record.status),
            blocked: self.waiting.waiting_for(&record.id).is_some(),
            open_question: asking.contains(record.id.as_str()),
            observation: counting_observation(record, now),
            judgment: record.judged.as_ref().filter(|j| j.stands_for(record)),
            contact: recent_contact(record, now),
            now,
        }))
    }

    /// With the answer for every agent [`Self::refresh_statuses`] follows
    /// remembered as already said — every live one, and every one that has
    /// ended while a question of its stays open — so the first
    /// announcements after a start are of changes, and closing such a
    /// question after a restart is still said.
    pub(super) fn seeded(mut self, now: DateTime<Utc>) -> Self {
        let asking = self.asking(now);
        self.statuses = self
            .registry
            .all()
            .filter(|record| record.status.is_live() || asking.contains(record.id.as_str()))
            .filter_map(|record| {
                self.identity_status_of(record, now, &asking)
                    .map(|status| (record.id.clone(), status))
            })
            .collect();
        self
    }

    /// Say `agent_status_changed` for every agent whose answer differs
    /// from the one last said: every live agent, and an agent that has
    /// ended for its last answer — and again when a question of its that
    /// outlived it closes. Nothing for one that is as it was. Run after
    /// every committed change and on the tick, so an expiry is noticed
    /// too. Not run again from inside its own announcements, which change
    /// nothing it reads, and not run while writes cannot land: what it
    /// would say is said once they can.
    pub(super) fn refresh_statuses(&mut self, now: DateTime<Utc>) {
        if self.refreshing_statuses || self.fenced() || self.storage_error.is_some() {
            return;
        }
        let registry = &self.registry;
        self.statuses
            .retain(|agent, _| registry.get(agent).is_some());
        let asking = self.asking(now);
        let changes: Vec<(AgentId, Option<ProjectId>, bool, IdentityStatus)> = self
            .registry
            .all()
            .filter(|record| {
                record.status.is_live()
                    || self.statuses.contains_key(&record.id)
                    || asking.contains(record.id.as_str())
            })
            .filter_map(|record| {
                let status = self.identity_status_of(record, now, &asking)?;
                (self.statuses.get(&record.id) != Some(&status)).then(|| {
                    (
                        record.id.clone(),
                        record.project.as_ref().map(ProjectRef::id),
                        record.status.is_live(),
                        status,
                    )
                })
            })
            .collect();
        self.refreshing_statuses = true;
        for (agent, project, live, status) in changes {
            let said = self.transition(
                "status change",
                Event::new(
                    EventKind::AgentStatusChanged {
                        agent: agent.clone(),
                        project,
                        state: status.state,
                        status: status.status,
                        waiting_for: status.waiting_for,
                        evidence: status.evidence,
                    },
                    now,
                ),
                |store, event| store.append_event(event),
                |_| {},
            );
            if said != Persisted::Committed {
                // Said when writes land again.
                break;
            }
            // A live agent is remembered as said; so is one that has ended
            // while a question of its stays open, until that closes. Any
            // other that has ended is said once, for its last answer, and
            // then forgotten.
            if live || status.waiting_for != status::WaitingFor::None {
                self.statuses.insert(agent, status);
            } else {
                self.statuses.remove(&agent);
            }
        }
        self.refreshing_statuses = false;
    }
}

/// The observation that counts for `record` at `now`, current or not: its
/// own adapter's, herdr's or Codex's shared server's. A provider whose
/// lifecycle hooks have run in this process reports its own turns and
/// says when the next one starts. Contact between them is its MCP server
/// polling for messages, which is presence, not work: counting it turned
/// every idle report into "working" within seconds, and a finished turn
/// was never seen to finish. The same holds while herdr, watching its
/// terminal, or Codex's shared server, hosting its conversation, says what
/// it is doing: that observation stands over contact until it expires, and
/// past it contact counts again, since the source is no longer saying. An
/// expired observation that counts says only that nothing fresh is known.
pub(super) fn counting_observation(
    record: &AgentRecord,
    now: DateTime<Utc>,
) -> Option<&agentdocker_core::ActivityObservation> {
    let reports_turns = reports_turns(record);
    record.reported_activity.as_ref().filter(|observation| {
        reports_turns
            || (observation.source.is_some() && observation.current(now).is_some())
            || record.last_seen <= observation.observed_at
            || record.last_seen == record.created_at
    })
}

/// Whether contact through the daemon is the one sign of work there is:
/// no observation counts, its hooks have not run in this process, and it
/// acted within the activity window. Adoption and registration prove
/// presence, not work; nor does silence prove idleness, since MCP calls
/// are optional and hooks may be disconnected.
pub(super) fn recent_contact(record: &AgentRecord, now: DateTime<Utc>) -> bool {
    !reports_turns(record)
        && counting_observation(record, now).is_none()
        && record.last_seen > record.created_at
        && now - record.last_seen < ACTIVE_WINDOW
}

/// Whether the agent's lifecycle hooks have run in its current process, so
/// that it reports its own turns.
pub(super) fn reports_turns(record: &AgentRecord) -> bool {
    record
        .adapter_contacts
        .get(&agentdocker_core::AdapterKind::Hooks)
        .is_some_and(|hooks| Some(hooks.process_started_at) == record.process_started_at)
}

impl State {
    /// The activity read spans projects and pages. Bound the work under
    /// the lock, and omit the optional facts rather than give a partial
    /// count when too many candidates exist.
    pub(super) fn held_cards(&self, now: DateTime<Utc>) -> HashMap<AgentId, Vec<wait::HeldCard>> {
        use agentdocker_core::hold::{Claim, Hold};

        const LIMIT: usize = 128;
        let mut held = HashMap::<AgentId, Vec<wait::HeldCard>>::new();
        let ids: Vec<_> = self
            .leases
            .all()
            .into_iter()
            .filter(|l| {
                l.mode == LeaseMode::Exclusive && !l.is_expired(now) && l.resource.kind() == "task"
            })
            .map(|l| l.resource.value())
            .take(LIMIT + 1)
            .collect();
        if ids.is_empty() || ids.len() > LIMIT || self.storage_error.is_some() {
            return held;
        }
        // An optional read must not take activity or coordination down.
        let Ok(cards) = self.store.leased_cards(&ids) else {
            return held;
        };
        for card in cards {
            if let Claim::Held { holder, until } =
                Hold::of(&card, &self.evidence_of(&card).at(now)).claim
            {
                let agent = self.registry.canonical_id(&holder);
                held.entry(agent.clone()).or_default().push(wait::HeldCard {
                    key: card.handle(),
                    id: card.id,
                    until,
                });
            }
        }
        for cards in held.values_mut() {
            cards.sort_by(|a, b| (&a.key, &a.id).cmp(&(&b.key, &b.id)));
        }
        held
    }
}

impl Daemon {
    pub(super) async fn activity(
        self: &Arc<Self>,
        agent: Option<String>,
        project: Option<String>,
        all: bool,
    ) -> Response {
        let project = match project {
            Some(reference) => match self.resolve_project(&reference).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let only = match agent.as_deref() {
            Some(reference) => match state.resolve(reference) {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let now = Utc::now();
        // What is answered here is what the stream has said.
        state.refresh_statuses(now);
        let asking = state.asking(now);
        let records: Vec<AgentRecord> = state
            .registry
            .all()
            .filter(|a| all || a.status.is_live())
            .filter(|a| only.as_ref().is_none_or(|id| a.id == *id))
            .filter(|a| {
                project
                    .as_ref()
                    .is_none_or(|p| a.project.as_ref().is_some_and(|own| own.id() == *p))
            })
            .cloned()
            .collect();
        let mut held = state.held_cards(now);
        let mut activity: Vec<AgentActivity> = records
            .iter()
            .map(|record| {
                let queue = state.inboxes.get(&record.id);
                // A receipt from the current process covers the messages it
                // names; what it does not name is still waiting.
                let receipted = record
                    .input_delivery
                    .as_ref()
                    .filter(|d| d.received_for(record.process_started_at, now))
                    .and_then(|d| d.received.as_ref())
                    .map(|r| r.messages.as_slice())
                    .unwrap_or(&[]);
                let current_act = state.activity_of(record, now);
                let tool = matches!(current_act, Activity::Working { .. })
                    .then(|| {
                        counting_observation(record, now)
                            .filter(|obs| obs.current(now).is_some())
                            .and_then(|obs| obs.tool.clone())
                    })
                    .flatten();
                let activity = AgentActivity {
                    agent: record.id.clone(),
                    name: record.spec.name.clone(),
                    project: record.project.as_ref().map(ProjectRef::id),
                    activity: current_act,
                    held_cards: held.remove(&record.id).unwrap_or_default(),
                    queued_inputs: Some(queue.map_or(0, |queue| queue.len())),
                    awaiting_receipt: Some(queue.map_or(0, |queue| {
                        queue.iter().filter(|m| !receipted.contains(&m.id)).count()
                    })),
                    state: None,
                    status: None,
                    waiting_for: None,
                    evidence: None,
                    tool,
                };
                match state.identity_status_of(record, now, &asking) {
                    Some(identity) => activity.with_identity(identity),
                    None => activity,
                }
            })
            .collect();
        // Waiting on the person and blocked first, because those are the
        // ones somebody has to do something about; then working, then the
        // quiet ones.
        activity.sort_by_key(|a| {
            (
                match a.activity {
                    Activity::Waiting { .. } | Activity::Blocked { .. } => 0,
                    Activity::Working { .. } => 1,
                    Activity::Starting => 2,
                    Activity::Idle { .. } => 3,
                    Activity::Unknown => 4,
                    Activity::Finished => 5,
                },
                a.name.clone(),
            )
        });
        Response::Activity { activity }
    }

    pub(super) fn waiting(self: &Arc<Self>) -> Response {
        Response::Waiting {
            waiting: lock(&self.state).waiting.all().to_vec(),
        }
    }

    /// Snapshot of hook gates and deliverable messages for a supervised TTY
    /// Antigravity session (`Surface A` in `supervisor.rs`).
    pub(crate) fn supervised_pty_snapshot(
        &self,
        id: &AgentId,
        process_started_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<SupervisedPtySnapshot> {
        use agentdocker_core::pty_channel::derive_hook_gates;
        let state = lock(&self.state);
        if state.fenced() || state.storage_error.is_some() {
            return None;
        }
        let record = state.registry.get(id)?;
        if !record.status.is_live()
            || record.process_started_at != Some(process_started_at)
            || record.spec.runtime != "antigravity"
        {
            return None;
        }
        let blocked = agentdocker_core::provider_block(record, state.registry.all()).is_some();
        let (lifecycle, turn_end) = derive_hook_gates(record, blocked, now);
        let pty = record
            .pty_channel
            .as_ref()
            .filter(|pty| pty.for_generation(Some(process_started_at)));
        let paused = pty.is_some_and(|pty| pty.paused.is_some());
        let wake_in_flight = pty
            .and_then(|pty| pty.wake_in_flight.as_ref())
            .map(|w| w.injected_at);
        let deliverable_messages = if blocked {
            Vec::new()
        } else {
            state
                .inboxes
                .get(id)
                .map(|queue| {
                    agentdocker_core::message::order_inbox_for_read(queue, |msg_id| {
                        state.held_answers.contains_key(msg_id)
                    })
                    .into_iter()
                    .filter(|m| m.kind != "stale")
                    .map(|m| m.id.clone())
                    .collect()
                })
                .unwrap_or_default()
        };
        Some(SupervisedPtySnapshot {
            lifecycle,
            turn_end,
            paused,
            wake_in_flight,
            deliverable_messages,
        })
    }

    pub(crate) fn is_supervised_antigravity(
        &self,
        id: &AgentId,
        process_started_at: DateTime<Utc>,
    ) -> bool {
        let state = lock(&self.state);
        state.registry.get(id).is_some_and(|record| {
            record.status.is_live()
                && record.process_started_at == Some(process_started_at)
                && record.spec.runtime == "antigravity"
        })
    }

    pub(crate) fn report_supervised_pty_channel(
        &self,
        id: &AgentId,
        process_started_at: DateTime<Utc>,
        observed_at: DateTime<Utc>,
        report: agentdocker_core::PtyChannelReport,
    ) {
        let mut state = lock(&self.state);
        if state.fenced() || state.storage_error.is_some() {
            return;
        }
        let _ =
            state.apply_pty_channel_report(id, process_started_at, observed_at, report, Utc::now());
    }
}

pub(crate) struct SupervisedPtySnapshot {
    pub lifecycle: agentdocker_core::pty_channel::PtyLifecycle,
    pub turn_end: agentdocker_core::pty_channel::PtyTurnEnd,
    pub paused: bool,
    pub wake_in_flight: Option<DateTime<Utc>>,
    pub deliverable_messages: Vec<MessageId>,
}
