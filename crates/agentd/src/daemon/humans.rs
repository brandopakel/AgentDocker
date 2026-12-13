//! The human as an agent: `me`, `ask`, `answer`, and the notification
//! that makes a question visible.
//!
//! Orchestration needs an escalation path, and the cheapest correct place
//! for it is inside the model that already exists. The person at the
//! keyboard registers as an agent named `user` with runtime `human`. From
//! then on they are addressable like anything else — messages queue in
//! their inbox, `watch` streams them, the journal keeps their cursor —
//! and the one thing that is genuinely different, that a person is not
//! polling a socket, is handled by a desktop notification.
//!
//! `ask` is the blocking half. An agent that needs a decision sends a
//! `question` and waits on the same connection until an `answer` naming
//! it comes back, or until it gives up. The daemon keeps the outstanding
//! questions because an answer names a question by id, and only the
//! question knows who is waiting on it.

use std::time::Duration as StdDuration;

use super::*;
use agentdocker_core::{
    AnswerRoute, HUMAN, HUMAN_RUNTIME, Question, QuestionAnswer, QuestionForm,
    QuestionPresentation, StaleAction,
};
use agentdocker_host::notify::{self, Notification};

/// Enough outstanding questions that a busy fleet is never refused, few
/// enough that a client looping on `ask` cannot grow the daemon without
/// bound. Expired questions are dropped before this is consulted, and a
/// new question is refused rather than an old one evicted: entries may
/// have a caller blocked on them or reconnecting after a restart. Dropping
/// one would prevent its answer from finding the caller.
pub(super) const MAX_QUESTIONS: usize = 512;

/// One notification per sender per minute. A person being told something
/// is told it once; the message itself is never dropped, only the
/// interruption.
const NOTIFY_EVERY: StdDuration = StdDuration::from_secs(60);

/// How much of a message a notification shows.
const NOTICE_CHARS: usize = 180;

/// Who a stale question's default answer is from. The daemon speaks
/// without a record, as it does for its notices; an `ask` that gets an
/// answer from this sender knows nobody chose it.
pub const DEFAULT_ANSWERER: &str = "agentd";

/// How many replies a waiting `ask` keeps while the closure that names its
/// answer is awaited; the answer itself is never lost to this bound.
const MAX_ANSWER_CANDIDATES: usize = 16;

/// The replies a waiting `ask` has seen, by id, until the committed closure
/// names its answer. Bounded: past [`MAX_ANSWER_CANDIDATES`] a reply is not
/// kept unless the closure already names it, and an answer the closure names
/// that was not kept is recovered from the asker's queue, where it is stored
/// before the closure is published. Whichever arrives first, the closure or
/// the reply, the answer is the one the closure names.
#[derive(Default)]
struct AnswerCandidates {
    seen: HashMap<MessageId, Envelope>,
    accepted: Option<MessageId>,
}

impl AnswerCandidates {
    fn offer(&mut self, envelope: Envelope) {
        if self.accepted.as_ref() == Some(&envelope.id) || self.seen.len() < MAX_ANSWER_CANDIDATES {
            self.seen.entry(envelope.id.clone()).or_insert(envelope);
        }
    }

    fn accept(&mut self, answer: MessageId) {
        self.accepted = Some(answer);
    }

    /// The answer, once the closure has named it: as seen, else as
    /// `recover` finds it.
    fn take(&mut self, recover: impl FnOnce(&MessageId) -> Option<Envelope>) -> Option<Envelope> {
        let id = self.accepted.as_ref()?;
        self.seen.remove(id).or_else(|| recover(id))
    }
}

/// A pending notification. Built under the state lock and handed off
/// without blocking; posting it is another thread's problem.
#[derive(Clone, Debug)]
pub struct Notice {
    pub from: String,
    pub kind: String,
    pub text: String,
    pub target: agentdocker_core::NotificationTarget,
}

impl State {
    fn open_question(
        &mut self,
        from: String,
        to: Destination,
        text: String,
        presentation: Option<QuestionPresentation>,
        timeout: StdDuration,
        form: QuestionForm,
    ) -> Response {
        if text.trim().is_empty() {
            return Response::error(ErrorCode::Invalid, "a question needs some text");
        }
        if presentation.as_ref().is_some_and(|p| !p.valid_for(&text)) {
            return Response::error(
                ErrorCode::Invalid,
                "question controls must match the complete question text",
            );
        }
        if let Err(reason) = form.validate(timeout.as_secs()) {
            return Response::error(ErrorCode::Invalid, reason);
        }
        if presentation.is_some() && !form.options.is_empty() {
            return Response::error(
                ErrorCode::Invalid,
                "a question offers its options once: as controls or as options, not both",
            );
        }
        if !matches!(
            to,
            Destination::Agent(_) | Destination::Project(_) | Destination::Broadcast
        ) {
            return Response::error(
                ErrorCode::Invalid,
                "ask needs one agent, a project, or `all`; a question has to reach somebody who can answer it",
            );
        }
        let asked_at = Utc::now();
        let question = Question {
            id: MessageId::generate(),
            from: from.clone(),
            to: to.clone(),
            text,
            presentation,
            asked_at,
            expires_at: asked_at + Duration::from_std(timeout).unwrap_or_else(|_| Duration::zero()),
            form,
            stale_since: None,
        };
        // The message says what the question is in words a reader with no
        // notion of options can act on: the numbered list under the text.
        // The typed fields ride beside it for readers that have one.
        let mut payload = json!({"text": question.prompt()});
        if let (Some(payload), Some(Value::Object(typed))) = (
            payload.as_object_mut(),
            serde_json::to_value(&question.form).ok(),
        ) {
            payload.extend(typed);
        }
        let mut envelope = Envelope::new(from, to, "question", payload, None, asked_at);
        envelope.id = question.id.clone();
        self.publish_question(envelope, Some(question))
    }

    /// A message was routed. If any recipient is a person, ask for a
    /// notification — `try_send` so a full or absent channel costs
    /// nothing and never blocks the state lock.
    pub(super) fn notify_humans(&self, envelope: &Envelope, recipients: &[AgentId]) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        if !recipients
            .iter()
            .any(|id| self.registry.get(id).is_some_and(is_human))
        {
            return;
        }
        let _ = notifier.try_send(Notice {
            from: self.display_name(&envelope.from),
            kind: envelope.kind.clone(),
            text: message_text(&envelope.payload),
            target: agentdocker_core::NotificationTarget {
                review_delivery: false,
                message: envelope.id.clone(),
                agent: AgentId::from(envelope.from.as_str()),
                project: match &envelope.to {
                    Destination::Channel(id) => self.channels.get(id).map(|c| c.project.clone()),
                    Destination::Project(id) => Some(id.clone()),
                    _ => self
                        .registry
                        .get(&AgentId::from(envelope.from.as_str()))
                        .and_then(|a| a.project.as_ref())
                        .map(ProjectRef::id),
                },
                channel: match &envelope.to {
                    Destination::Channel(id) => Some(id.clone()),
                    _ => None,
                },
            },
        });
    }

    /// An agent's name where it has one, else whatever the sender called
    /// itself: `agentd` and `user` also send, and neither is looked up.
    pub(super) fn display_name(&self, from: &str) -> String {
        self.registry
            .get(&AgentId::from(from))
            .map(|a| a.spec.name.clone())
            .unwrap_or_else(|| from.to_owned())
    }

    pub(super) fn expire_questions(&mut self, now: DateTime<Utc>) {
        self.close_expired_questions(now);
        self.stale_questions(now);
    }

    /// Close every question whose time ran out, each with the held
    /// message it carries, in one commit.
    fn close_expired_questions(&mut self, now: DateTime<Utc>) {
        let mut expired: Vec<_> = self
            .questions
            .values()
            .filter(|question| question.expired(now))
            .map(|question| question.id.clone())
            .collect();
        if expired.is_empty() || self.storage_error.is_some() {
            return;
        }
        expired.sort();
        let mut closing = super::closing::Closing::default();
        for question in &expired {
            closing.end(
                question,
                self.held_messages.get(question),
                super::closing::Ending::Closed(agentdocker_core::CloseReason::Expired),
                super::inbound::EXPIRY,
            );
        }
        let _ = self.close("question expiration", Vec::new(), closing, now);
    }

    /// What became of a stale default answer on this sweep, said so that
    /// a default refused tick after tick is one warning rather than one a
    /// second: the first refusal at warn with its reason, the rest at
    /// debug, and the moment it goes through at info.
    fn note_default(&mut self, question: &MessageId, outcome: Result<(), String>) {
        match outcome {
            // The answer's own closing cleared a refusal and said so.
            Ok(()) => {}
            Err(reason) => {
                if self.blocked_defaults.insert(question.clone()) {
                    warn!(%question, %reason, "stale default answer could not be published; the question stays open and the default is tried again on every sweep");
                } else {
                    debug!(%question, %reason, "stale default answer is still refused");
                }
            }
        }
    }

    /// Questions whose stale window has passed unanswered go stale, once
    /// each, in one commit with whatever their asker's stale action does:
    /// keeping waiting stores the mark with its `question_stale` event;
    /// the default answer goes through the publish path every answer
    /// takes, from `agentd`, its stale event in the answer's transaction;
    /// withdrawing closes the question as expiry does, both events in one
    /// transaction. A refused or failed step leaves the question unmarked,
    /// so the next sweep tries it again. Runs after expiry on every sweep,
    /// so an expired question is never also made stale, and each question
    /// is read afresh before it is acted on: publishing a default answer
    /// does not run the sweep again, and nothing already stale or gone is
    /// touched twice.
    pub(super) fn stale_questions(&mut self, now: DateTime<Utc>) {
        if self.storage_error.is_some() {
            return;
        }
        let mut due: Vec<MessageId> = self
            .questions
            .values()
            .filter(|question| {
                question.stale_since.is_none()
                    && !question.expired(now)
                    && question.stale_at().is_some_and(|at| now >= at)
            })
            .map(|question| question.id.clone())
            .collect();
        due.sort();
        for id in due {
            let Some(question) = self
                .questions
                .get(&id)
                .filter(|question| question.stale_since.is_none())
                .cloned()
            else {
                continue;
            };
            match &question.form.stale_action {
                StaleAction::KeepWaiting => {
                    let mut marked = question.clone();
                    marked.stale_since = Some(now);
                    let event = Event::new(
                        EventKind::QuestionStale {
                            question: question.id.clone(),
                            action: StaleAction::KeepWaiting,
                        },
                        now,
                    );
                    let _ = self.transition(
                        "question stale",
                        event,
                        |store, event| {
                            store.put_document_with_event(
                                "question",
                                question.id.as_str(),
                                &marked,
                                event,
                            )
                        },
                        |state| {
                            state.questions.insert(marked.id.clone(), marked.clone());
                        },
                    );
                }
                StaleAction::AnswerDefault { label } => {
                    let outcome = match QuestionAnswer::resolve(
                        &question.form,
                        label,
                        std::slice::from_ref(label),
                        None,
                        None,
                    )
                    .or_else(|_| QuestionAnswer::resolve(&question.form, label, &[], None, None))
                    {
                        Ok(mut answer) => {
                            answer.default = true;
                            let envelope = Envelope::new(
                                DEFAULT_ANSWERER,
                                Destination::Agent(AgentId::from(question.from.as_str())),
                                "answer",
                                answer.payload(),
                                Some(question.id.clone()),
                                now,
                            );
                            match self.publish_default_answer(envelope, &question.id) {
                                Response::Error { message, .. } => Err(message),
                                _ => Ok(()),
                            }
                        }
                        Err(reason) => Err(format!(
                            "{label:?} is not an answer the question takes: {reason}"
                        )),
                    };
                    self.note_default(&question.id, outcome);
                }
                StaleAction::Withdraw => {
                    let mut closing = super::closing::Closing::default();
                    closing.end(
                        &question.id,
                        self.held_messages.get(&question.id),
                        super::closing::Ending::Closed(agentdocker_core::CloseReason::Withdrawn),
                        super::closing::WITHDRAWAL,
                    );
                    let stale = EventKind::QuestionStale {
                        question: question.id.clone(),
                        action: StaleAction::Withdraw,
                    };
                    let _ = self.close("question withdrawal", vec![stale], closing, now);
                }
            }
            if self.storage_error.is_some() {
                return;
            }
        }
    }

    /// The questions still waiting, newest first.
    fn open_questions(&mut self, agent: Option<&AgentId>) -> Vec<Question> {
        let now = Utc::now();
        self.expire_questions(now);
        let mut questions: Vec<Question> = self
            .questions
            .values()
            .filter(|q| !q.expired(now))
            .filter(|q| agent.is_none_or(|id| self.put_to(q, id)))
            .cloned()
            .collect();
        questions.sort_by_key(|q| std::cmp::Reverse(q.asked_at));
        questions
    }

    /// Whether `who` may take `question` as put to them: directly, as
    /// one of everyone, or as an agent of the project it was put to. The
    /// person may answer a project's question too, as they may anyone's
    /// put to everyone.
    pub(super) fn put_to(&self, question: &Question, who: &AgentId) -> bool {
        let record = self.registry.get(who);
        let project = record.and_then(|r| r.project.as_ref().map(ProjectRef::id));
        question.addressed_to(who, project.as_ref())
            || (record.is_some_and(is_human) && matches!(question.to, Destination::Project(_)))
    }
}

/// Whether a record is a person rather than a program.
pub fn is_human(record: &AgentRecord) -> bool {
    record.spec.runtime == HUMAN_RUNTIME
}

/// The text of a message payload. `{"text": "..."}` is the convention;
/// anything else is shown as the JSON it is.
fn message_text(payload: &Value) -> String {
    match payload.get("text").and_then(Value::as_str) {
        Some(text) => text.to_owned(),
        None => payload.to_string(),
    }
}

/// The title a notification carries, given who sent it and what kind of
/// message it was.
fn title(from: &str, kind: &str) -> String {
    match kind {
        "question" => format!("{from} asks"),
        "stale" => format!("{from}: your context is stale"),
        "handoff" => format!("{from} handed over"),
        "delivery" => format!("{from} needs a delivery review"),
        _ => format!("{from} says"),
    }
}

/// A synchronous `ask` waiting on its connection. While it lives, an
/// answer to its question is held for it; when it ends, whatever is still
/// held is released to the asker's queue. Dropped on every exit from
/// `ask`, including a client that went away.
///
/// Dropping it takes the state lock, so it must never be dropped by a
/// holder of a state guard: it is made after the hold that opened the
/// question ends and dropped, explicitly, before the hold that follows
/// the wait.
struct Waiter {
    daemon: Arc<Daemon>,
    question: MessageId,
}

impl Waiter {
    /// The ask has the answer: the offer and the route are recorded before
    /// the reply goes out. False means they could not be, and the answer
    /// is still held.
    fn hand_over(&mut self, asker: &str, answer: &MessageId) -> bool {
        lock(&self.daemon.state).answer_handed_over(asker, &self.question, answer)
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        lock(&self.daemon.state).waiter_ended(&self.question);
    }
}

impl State {
    /// The waiting ask took its answer. The daemon wrote a reply, which is
    /// not a receipt: the client may be gone before it reads it, so the
    /// row stays queued and is recorded as offered, like any message a
    /// non-receipting path may have put in front of the model. A bound
    /// controller sees it flagged `uncertain` and settles it against the
    /// provider's own record of the tool call; a legacy reader gets it
    /// again, which is the duplicate that has always been safer than the
    /// loss. An answer nobody held stays where it is.
    fn answer_handed_over(
        &mut self,
        asker: &str,
        question: &MessageId,
        answer: &MessageId,
    ) -> bool {
        if !self.held_answers.contains_key(answer) {
            return true;
        }
        // Stored first: the offer, then the route; only then does the
        // answer become visible. A store that takes neither leaves it
        // held, to go to the queue when the wait ends.
        let Ok(id) = self.resolve(asker) else {
            return false;
        };
        self.note_legacy_offers(&id, std::slice::from_ref(answer), Utc::now());
        if self.storage_error.is_some() {
            return false;
        }
        self.emit(EventKind::AnswerRouted {
            question: question.clone(),
            answer: answer.clone(),
            route: AnswerRoute::ToolResult,
        });
        if self.storage_error.is_some() {
            return false;
        }
        self.held_answers.remove(answer);
        true
    }

    /// The ask is over. Anything still held for its question is the
    /// queue's now.
    fn waiter_ended(&mut self, question: &MessageId) {
        self.question_waiters.remove(question);
        let released: Vec<MessageId> = self
            .held_answers
            .iter()
            .filter(|(_, q)| *q == question)
            .map(|(answer, _)| answer.clone())
            .collect();
        for answer in released {
            self.held_answers.remove(&answer);
            self.emit(EventKind::AnswerRouted {
                question: question.clone(),
                answer,
                route: AnswerRoute::Queue,
            });
        }
    }
}

/// Post notifications off the state lock, at most one per sender per
/// minute. Runs until the daemon drops its sender.
pub async fn notifier(mut notices: mpsc::Receiver<Notice>, home: PathBuf, socket: PathBuf) {
    let mut last: HashMap<String, Instant> = HashMap::new();
    while let Some(notice) = notices.recv().await {
        let now = Instant::now();
        // A delivery review has its own bound, once per retained head.
        // A recent chat with the receiver must not hide this decision.
        if !notice.target.review_delivery {
            if last
                .get(&notice.from)
                .is_some_and(|at| now.duration_since(*at) < NOTIFY_EVERY)
            {
                continue;
            }
            last.insert(notice.from.clone(), now);
        }
        // Forget senders that have gone quiet, so a long-lived daemon does
        // not keep an entry for every agent that ever spoke.
        last.retain(|_, at| now.duration_since(*at) < NOTIFY_EVERY * 10);

        let notification = notification(notice, &home, &socket);
        // Posting spawns a process and waits for it; keep that off the
        // runtime's worker threads.
        let posted = tokio::task::spawn_blocking(move || notify::post(&notification)).await;
        if let Ok(Err(reason)) = posted {
            warn!(%reason, "desktop notification unavailable; message remains in inbox");
        }
    }
}

/// What the person is shown for a message. A question has a notification
/// of its own, which the window takes back once it is answered; anything
/// else replaces its sender's last.
fn notification(notice: Notice, home: &Path, socket: &Path) -> Notification {
    Notification {
        title: title(&notice.from, &notice.kind),
        body: notify::summarise(&notice.text, NOTICE_CHARS),
        tag: if notice.target.review_delivery {
            Some(format!(
                "delivery.{}.{}",
                notice.target.agent, notice.target.message
            ))
        } else {
            (notice.kind == "question")
                .then(|| notify::question_tag(notice.target.message.as_str()))
        },
        action: Some(notify::Action {
            home: home.to_path_buf(),
            socket: socket.to_path_buf(),
            target: notice.target,
        }),
    }
}

impl Daemon {
    /// `me`: register the person at the keyboard, or hand back the record
    /// they already have. Idempotent, because it is what a shell profile
    /// or an app launch runs every time.
    pub(super) async fn me(self: &Arc<Self>, workdir: Option<PathBuf>) -> Response {
        let existing = {
            let state = lock(&self.state);
            state
                .registry
                .live()
                .find(|a| is_human(a))
                .map(|a| a.id.clone())
        };
        let Some(id) = existing else {
            let spec = AgentSpec {
                name: HUMAN.to_owned(),
                runtime: HUMAN_RUNTIME.to_owned(),
                workdir,
                ..AgentSpec::default()
            };
            // No pid: a person is not a process, so liveness has nothing
            // to check and the record is never expired.
            let registered = self.register(spec, None, None, None).await;
            // Registering is not atomic with the look-up above — it does
            // project discovery in between — so two `me` calls can both
            // find nobody and both try. The second is refused for the
            // name, and the right answer to an idempotent call is the
            // record that won, not an error.
            if matches!(
                registered,
                Response::Error {
                    code: ErrorCode::NameTaken,
                    ..
                }
            ) {
                let state = lock(&self.state);
                if let Some(record) = state.registry.live().find(|a| is_human(a)) {
                    return Response::Agent {
                        agent: record.clone(),
                    };
                }
            }
            return registered;
        };
        // Follow the person to wherever they are now. A human moves
        // between projects far more often than an agent does, and the
        // journal digest they are shown depends on which project it is.
        //
        // Except to nowhere. The filesystem root is what a client that
        // has no working directory reports — an app started from a Dock
        // or a launcher inherits it — and taking it at face value moves
        // the person out of whatever project they were in and into a
        // "project" that is the whole disk. Keeping the record they had
        // is the better wrong answer of the two.
        let workdir = workdir.filter(|dir| dir.parent().is_some());
        if let Some(workdir) = workdir {
            let project = self.project_for(Some(workdir.clone()), true).await;
            let vcs = Self::vcs_for(Some(workdir.clone())).await;
            let mut state = lock(&self.state);
            if let Some(mut record) = state.registry.get(&id).cloned() {
                record.spec.workdir = Some(workdir.clone());
                record.project = project;
                record.vcs = vcs;
                record.last_seen = Utc::now();
                let event = Event::new(
                    EventKind::HumanLocationChanged {
                        agent: id.clone(),
                        workdir,
                        project: record.project.clone(),
                        vcs: record.vcs.clone(),
                    },
                    Utc::now(),
                );
                let committed = state.transition(
                    "human location",
                    event,
                    |store, event| store.agent_transition(&record, event),
                    |state| {
                        *state.registry.get_mut(&id).expect("human retained") = record.clone();
                    },
                );
                if committed != Persisted::Committed {
                    return state
                        .write_failure()
                        .expect("refused human location has a reason");
                }
            }
        }
        let mut state = lock(&self.state);
        if let Some(error) = state.storage_failure().or_else(|| state.transferring()) {
            return error;
        }
        state.registry.touch(&id, Utc::now());
        match state.registry.get(&id) {
            Some(record) => Response::Agent {
                agent: record.clone(),
            },
            None => Response::error(ErrorCode::NotFound, "the human agent is gone"),
        }
    }

    /// `ask`: send a question and wait on this connection for its answer.
    ///
    /// The answer is an ordinary message, so it also reaches the asker's
    /// inbox. That is deliberate: an `ask` that timed out still leaves the
    /// answer somewhere the asker can read it later.
    pub(super) async fn ask(
        self: &Arc<Self>,
        from: String,
        to: String,
        question: String,
        timeout_secs: u64,
        form: QuestionForm,
    ) -> Response {
        if question.trim().is_empty() {
            return Response::error(ErrorCode::Invalid, "a question needs some text");
        }
        let timeout = StdDuration::from_secs(timeout_secs.clamp(1, 24 * 60 * 60));
        let inbound = match self.inbound_ruling(&from, &to).await {
            Ok(ruling) => ruling,
            Err(response) => return *response,
        };
        let (from, to) = match self.endpoints(from, &to).await {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
        // A held question does not wait: the person decides whether it is
        // put at all, and if released it reaches its recipient as a
        // message, with nobody blocked on it.
        if let Some(ruling) = inbound {
            let envelope = Envelope::new(
                from,
                to,
                "question",
                json!({"text": question}),
                None,
                Utc::now(),
            );
            return lock(&self.state).hold_message(envelope, ruling);
        }
        // Subscribe before sending, so an answer that arrives while the
        // question is still being routed cannot be missed; and register as
        // the waiter under the same guard, so an answer can never be
        // published between the question and the wait for it.
        let (mut answers, mut events, sent) = {
            let mut state = lock(&self.state);
            let sent = state.open_question(from.clone(), to.clone(), question, None, timeout, form);
            if let Response::Sent { message, .. } = &sent {
                state.question_waiters.insert(message.clone());
            }
            (state.bus.subscribe(), state.events.subscribe(), sent)
        };
        let Response::Sent { message, .. } = sent else {
            return sent;
        };
        let mut waiter = Waiter {
            daemon: self.clone(),
            question: message.clone(),
        };

        // The question is durable; from here this request only waits for
        // its answer, and an offer must not wait with it.
        self.done_writing();
        let waited = tokio::time::timeout(timeout, async {
            // Every reply that could be the answer, by id: the one the
            // committed closure names is handed over, whichever arrived
            // first, so a reply that closes nothing (one sent in the
            // daemon's name, say) never stands in front of the answer.
            let mut candidates = AnswerCandidates::default();
            loop {
                if let Some(envelope) = candidates.take(|id| {
                    lock(&self.state)
                        .inboxes
                        .get(&AgentId::from(from.as_str()))
                        .and_then(|queue| queue.iter().find(|m| m.id == *id).cloned())
                }) {
                    // Handed over here, and only here, once the offer is
                    // stored: an answer whose bookkeeping failed stays held
                    // and goes to the queue when this wait ends, so it is
                    // never returned unrecorded.
                    if !waiter.hand_over(&from, &envelope.id) {
                        return Response::error(
                            ErrorCode::StorageUnavailable,
                            "the answer could not be recorded as delivered; it remains queued",
                        );
                    }
                    let answer = QuestionAnswer::from_payload(&envelope.payload);
                    return Response::Answer { message: envelope.id.clone(), from: envelope.from.clone(), text: answer.text, choices: answer.choices, other: answer.other, note: answer.note, default: answer.default };
                }
                tokio::select! {
                answer = answers.recv() => match answer {
                    Ok(Posted { envelope, .. }) if envelope.reply_to.as_ref() == Some(&message)
                        && matches!(&envelope.to, Destination::Agent(id) if id.as_str() == from)
                        && (envelope.from == DEFAULT_ANSWERER || match &to { Destination::Agent(id) => id.as_str() == envelope.from, Destination::Project(_) | Destination::Broadcast => true, _ => false }) => {
                        // A reply can arrive after cancellation. Only the
                        // exact committed question-closure event accepts it.
                        candidates.offer(envelope);
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => return Response::error(ErrorCode::EventHistoryLost, "answer stream lost messages; the answer remains in the inbox"),
                    Err(broadcast::error::RecvError::Closed) => return Response::error(ErrorCode::Unavailable, "the message bus closed"),
                },
                event = events.recv() => match event {
                    Ok(Event { kind: EventKind::QuestionCancelled { question, .. }, .. }) if question == message =>
                        return Response::error(ErrorCode::Cancelled, "the asker cancelled this question"),
                    Ok(Event { kind: EventKind::QuestionClosed { question, answer, reason }, .. }) if question == message => {
                        let Some(answer) = answer else { return closed_unanswered(reason); };
                        candidates.accept(answer);
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => return Response::error(ErrorCode::EventHistoryLost, "question stream lost events; no answer can be confirmed"),
                    Err(broadcast::error::RecvError::Closed) => return Response::error(ErrorCode::Unavailable, "the event bus closed"),
                }
                }
            }
        })
        .await;

        // Whatever happened, the wait is over: an answer still held goes
        // to the queue.
        drop(waiter);
        lock(&self.state).expire_questions(Utc::now());
        match waited {
            Ok(response) => response,
            Err(_) => Response::error(
                ErrorCode::Timeout,
                format!("nobody answered {message} within {timeout_secs}s"),
            ),
        }
    }

    pub(super) async fn post_question(
        self: &Arc<Self>,
        from: String,
        to: String,
        question: String,
        presentation: Option<QuestionPresentation>,
        timeout_secs: u64,
        form: QuestionForm,
    ) -> Response {
        if question.trim().is_empty() {
            return Response::error(ErrorCode::Invalid, "a question needs some text");
        }
        if presentation
            .as_ref()
            .is_some_and(|p| !p.valid_for(&question))
        {
            return Response::error(
                ErrorCode::Invalid,
                "question controls must match the complete question text",
            );
        }
        let inbound = match self.inbound_ruling(&from, &to).await {
            Ok(ruling) => ruling,
            Err(response) => return *response,
        };
        let (from, to) = match self.endpoints(from, &to).await {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
        if let Some(ruling) = inbound {
            let envelope = Envelope::new(
                from,
                to,
                "question",
                json!({"text": question}),
                None,
                Utc::now(),
            );
            return lock(&self.state).hold_message(envelope, ruling);
        }
        lock(&self.state).open_question(
            from,
            to,
            question,
            presentation,
            StdDuration::from_secs(timeout_secs.clamp(1, 24 * 60 * 60)),
            form,
        )
    }

    pub(super) fn cancel_question(&self, agent: &str, message: &MessageId) -> Response {
        let mut state = lock(&self.state);
        let agent = match state.resolve(agent) {
            Ok(agent) => agent,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let Some(question) = state.questions.get(message) else {
            return Response::Ok;
        };
        if question.from != agent.as_str() {
            return Response::error(
                ErrorCode::Forbidden,
                "only the asker can cancel this question",
            );
        }
        // A held message's card withdrawn by its sender takes the message
        // with it: nobody asked for it to be delivered.
        let mut closing = super::closing::Closing::default();
        closing.end(
            message,
            state.held_messages.get(message),
            super::closing::Ending::Cancelled(agent.clone()),
            agent.as_str(),
        );
        let _ = state.close("question cancellation", Vec::new(), closing, Utc::now());
        state.write_failure().unwrap_or(Response::Ok)
    }

    /// `answer`: reply to a question by its id. Who to reply to comes
    /// from the remembered question, not from the caller, so answering is
    /// the same one-argument act whether a person or an agent does it.
    pub(super) async fn answer(
        self: &Arc<Self>,
        from: Option<String>,
        message: MessageId,
        text: String,
        choices: Vec<String>,
        other: Option<String>,
        note: Option<String>,
    ) -> Response {
        let question = lock(&self.state)
            .questions
            .get(&message)
            .cloned()
            .filter(|question| !question.expired(Utc::now()));
        let Some(question) = question else {
            return Response::error(
                ErrorCode::NotFound,
                format!("no question {message} is waiting for an answer"),
            );
        };
        if lock(&self.state).holds_message(&message) {
            return self.decide_held(from, message, &text).await;
        }
        let (from, to) = match self
            .endpoints(from.unwrap_or_else(|| HUMAN.to_owned()), &question.from)
            .await
        {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
        let mut state = lock(&self.state);
        state.expire_questions(Utc::now());
        if let Some(error) = state.write_failure() {
            return error;
        }
        if !state.questions.contains_key(&message) {
            return Response::error(ErrorCode::NotFound, "the question was answered or expired");
        }
        let sender = AgentId::from(from.as_str());
        if !state.put_to(&question, &sender) {
            return Response::error(
                ErrorCode::Forbidden,
                "this question was addressed to another recipient",
            );
        }
        if state.registry.get(&sender).is_some() {
            let action = format!("send:{to}");
            let ruling = state.permits(&sender, &action);
            if !ruling.is_allowed() {
                return state.refuse(&sender, &action, ruling);
            }
        }
        // What was chosen, by label: a number becomes its option, a
        // choice outside the options is refused unless Other is allowed,
        // and a free-text question takes the words as they are.
        let answer = match QuestionAnswer::resolve(
            &question.form,
            &text,
            &choices,
            other.as_deref(),
            note.as_deref(),
        ) {
            Ok(answer) => answer,
            Err(reason) => return Response::error(ErrorCode::Invalid, reason),
        };
        // The route is chosen where the question closes, in the send path
        // shared with `send --reply-to`.
        state.send(
            from,
            to,
            "answer".to_owned(),
            answer.payload(),
            Some(message),
        )
    }

    /// The answer to a held message's card is the person's decision about
    /// the message, not a word back to its sender: `Release` sends it as it
    /// was, `Drop` discards it. Only the person decides; anything but the
    /// two words is refused, so an agent's reply cannot release it by
    /// accident.
    async fn decide_held(
        self: &Arc<Self>,
        from: Option<String>,
        question: MessageId,
        text: &str,
    ) -> Response {
        let by = from.unwrap_or_else(|| HUMAN.to_owned());
        let mut state = lock(&self.state);
        let by = match state.registry.resolve(&by) {
            Ok(id) => id,
            Err(RegistryError::NotFound(_)) if by == HUMAN => AgentId::from(HUMAN),
            Err(err) => return registry_error(err),
        };
        if !state.is_human_id(&by) {
            return Response::error(
                ErrorCode::Forbidden,
                "only the person releases or drops a held message",
            );
        }
        let Some(decision) = agentdocker_core::HeldDecision::parse(text) else {
            return Response::error(
                ErrorCode::Invalid,
                format!(
                    "a held message is answered `{}` or `{}`",
                    agentdocker_core::message::RELEASE,
                    agentdocker_core::message::DROP
                ),
            );
        };
        state.settle_held(&question, decision, by.as_str())
    }

    /// `questions`: what is waiting, for whoever wants to answer it.
    pub(super) fn questions(self: &Arc<Self>, agent: Option<String>) -> Response {
        let mut state = lock(&self.state);
        let agent = match agent.as_deref() {
            Some(reference) => match state.resolve(reference) {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        Response::Questions {
            questions: state.open_questions(agent.as_ref()),
        }
    }
}

/// `ask`'s answer when its question closed with none: `timeout`, as
/// before, with `details.closed` saying which ending it was where the
/// daemon knows (`expired` or `withdrawn`), so a caller tells them apart
/// without reading the words. Its own wait running out has no `closed`:
/// nothing closed the question.
fn closed_unanswered(reason: Option<agentdocker_core::CloseReason>) -> Response {
    use agentdocker_core::CloseReason;
    let (message, closed) = match reason {
        Some(CloseReason::Expired) => ("the question expired", Some("expired")),
        Some(CloseReason::Withdrawn) => (
            "the question went stale and was withdrawn",
            Some("withdrawn"),
        ),
        _ => ("the question closed without an answer", None),
    };
    Response::Error {
        code: ErrorCode::Timeout,
        message: message.to_owned(),
        details: closed.map(|closed| json!({ "closed": closed })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A daemon with nothing in it, for the pure parts of this module.
    fn state(dir: &TempDir) -> Arc<Daemon> {
        let home = dir.path().to_path_buf();
        Arc::new(Daemon::open(home.clone(), home.join("sock")).unwrap())
    }

    /// A question's notification carries its own tag, so the window can
    /// take it back without touching a newer one from the same agent; any
    /// other message keeps replacing its sender's last.
    #[test]
    fn a_question_is_notified_under_its_own_tag() {
        let notice = |kind: &str| Notice {
            from: "asker".into(),
            kind: kind.into(),
            text: "Continue?".into(),
            target: agentdocker_core::NotificationTarget {
                review_delivery: false,
                message: MessageId::from("0123456789abcdef".to_owned()),
                agent: AgentId::from("asker"),
                project: None,
                channel: None,
            },
        };
        let home = Path::new("/fixture/home");
        let socket = Path::new("/fixture/home/agentd.sock");
        assert_eq!(
            notification(notice("question"), home, socket)
                .tag
                .as_deref(),
            Some("question.0123456789abcdef")
        );
        assert_eq!(notification(notice("message"), home, socket).tag, None);
    }

    fn question(seconds: i64) -> Question {
        let now = Utc::now();
        Question {
            presentation: None,
            id: MessageId::generate(),
            from: "asker".to_owned(),
            to: Destination::Broadcast,
            text: "?".to_owned(),
            asked_at: now,
            expires_at: now + Duration::seconds(seconds),
            form: Default::default(),
            stale_since: None,
        }
    }

    fn remember(state: &mut State, question: Question) -> bool {
        let mut envelope = Envelope::new(
            question.from.clone(),
            question.to.clone(),
            "question",
            json!({"text": question.text}),
            None,
            question.asked_at,
        );
        envelope.id = question.id.clone();
        matches!(
            state.publish_question(envelope, Some(question)),
            Response::Sent { .. }
        )
    }

    async fn register(daemon: &Arc<Daemon>, name: &str) -> AgentRecord {
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: name.into(),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await
        else {
            panic!("registration failed")
        };
        agent
    }

    #[tokio::test]
    async fn refused_human_move_preserves_location_and_heartbeat() {
        for fenced in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("original");
            let moved = dir.path().join("moved");
            std::fs::create_dir(&original).unwrap();
            std::fs::create_dir(&moved).unwrap();
            let daemon =
                Arc::new(Daemon::open(dir.path().join("state"), dir.path().join("sock")).unwrap());
            let Response::Agent { agent: before } = daemon.me(Some(original)).await else {
                panic!("registration failed")
            };
            let (seq, mut events) = {
                let mut state = lock(&daemon.state);
                if fenced {
                    state.offer_transfer(1).unwrap();
                } else {
                    state.store.reject_event_for_test("human_location_changed");
                }
                (state.next_seq, state.events.subscribe())
            };
            let result = daemon.me(Some(moved)).await;
            assert!(matches!(result, Response::Error { .. }), "{result:?}");
            let state = lock(&daemon.state);
            assert_eq!(
                serde_json::to_value(state.registry.get(&before.id).unwrap()).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            let durable = state
                .store
                .load_agents()
                .unwrap()
                .into_iter()
                .find(|a| a.id == before.id)
                .unwrap();
            assert_eq!(
                serde_json::to_value(durable).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(state.next_seq, seq);
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn structured_questions_reject_mismatch_and_survive_restart_with_the_same_answer_route() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let presentation = QuestionPresentation::CodexCommand {
            command: "printf hello".into(),
            cwd: "/owned".into(),
            reason: "Print fixture text".into(),
            for_session: false,
        };
        assert!(matches!(
            daemon
                .post_question(
                    "user".into(),
                    "all".into(),
                    "A different command".into(),
                    Some(presentation.clone()),
                    300,
                    Default::default()
                )
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        assert_eq!(lock(&daemon.state).registry.live().count(), 0);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                presentation.text(),
                Some(presentation.clone()),
                300,
                Default::default(),
            )
            .await
        else {
            panic!("question was not posted");
        };
        drop(daemon);
        let daemon = state(&dir);
        assert_eq!(
            lock(&daemon.state).questions[&message]
                .presentation
                .as_ref(),
            Some(&presentation)
        );
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: "Allow".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer was not queued");
        };
        let state = lock(&daemon.state);
        let queued = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .unwrap();
        assert_eq!(queued.reply_to.as_ref(), Some(&message));
        assert_eq!(queued.payload["text"], "Allow");
        assert!(!state.questions.contains_key(&message));
    }

    #[tokio::test]
    async fn mcp_url_questions_survive_restart_and_reject_extra_input_before_storage() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let presentation = QuestionPresentation::McpUrl {
            server: "example-tools".into(),
            elicitation_id: "one".into(),
            message: "Connect the example account.".into(),
            url: "https://example.com/consent".into(),
        };
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                presentation.text(),
                Some(presentation.clone()),
                300,
                Default::default(),
            )
            .await
        else {
            panic!("not posted");
        };
        drop(daemon);
        let daemon = state(&dir);
        assert_eq!(
            lock(&daemon.state).questions[&message]
                .presentation
                .as_ref(),
            Some(&presentation)
        );
        for payload in [
            json!({"text":"private input"}),
            json!({"text":"Accept","secret":"private input"}),
        ] {
            let mut state = lock(&daemon.state);
            let before = state.next_seq;
            let response = state.send(
                recipient.id.to_string(),
                Destination::Agent(asker.id.clone()),
                "chat".into(),
                payload,
                Some(message.clone()),
            );
            assert!(matches!(
                response,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ));
            assert_eq!(state.next_seq, before);
            assert!(state.questions.contains_key(&message));
            assert!(state.inboxes.get(&asker.id).is_none_or(|q| q.is_empty()));
        }
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: "Decline".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("not answered");
        };
        drop(daemon);
        let daemon = state(&dir);
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let queued = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .unwrap();
        assert_eq!(queued.payload, json!({"text":"Decline"}));
        assert_eq!(queued.reply_to, Some(message));
    }

    #[tokio::test]
    async fn mcp_form_questions_validate_complete_content_before_storage_and_after_restart() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let presentation = QuestionPresentation::McpForm {
            server: "fixture".into(),
            message: "Choose a number.".into(),
            schema: json!({"type":"object","required":["n"],"properties":{"n":{"type":"integer","minimum":1,"maximum":3}}}),
        };
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                presentation.text(),
                Some(presentation.clone()),
                300,
                Default::default(),
            )
            .await
        else {
            panic!("not posted");
        };
        drop(daemon);
        let daemon = state(&dir);
        assert_eq!(
            lock(&daemon.state).questions[&message]
                .presentation
                .as_ref(),
            Some(&presentation)
        );
        for payload in [
            json!({"text":"{\"n\":4}"}),
            json!({"text":"{\"n\":2,\"extra\":true}"}),
            json!({"text":"{}"}),
            json!({"text":"Accept","secret":"private input"}),
        ] {
            let mut state = lock(&daemon.state);
            let before = state.next_seq;
            let response = state.send(
                recipient.id.to_string(),
                Destination::Agent(asker.id.clone()),
                "chat".into(),
                payload,
                Some(message.clone()),
            );
            assert!(matches!(
                response,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ));
            assert_eq!(state.next_seq, before);
            assert!(state.questions.contains_key(&message));
            assert!(state.inboxes.get(&asker.id).is_none_or(|q| q.is_empty()));
        }
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: "{\"n\":2}".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("not answered");
        };
        drop(daemon);
        let daemon = state(&dir);
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let queued = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .unwrap();
        assert_eq!(queued.payload, json!({"text":"{\"n\":2}"}));
        assert_eq!(queued.reply_to, Some(message));
    }

    #[tokio::test]
    async fn an_empty_question_does_not_register_a_human_or_publish_state() {
        for wait in [false, true] {
            let dir = TempDir::new().unwrap();
            let daemon = state(&dir);
            let response = if wait {
                daemon
                    .ask(
                        "user".into(),
                        "all".into(),
                        " \n ".into(),
                        1,
                        Default::default(),
                    )
                    .await
            } else {
                daemon
                    .post_question(
                        "user".into(),
                        "all".into(),
                        " \n ".into(),
                        None,
                        1,
                        Default::default(),
                    )
                    .await
            };
            assert!(matches!(
                response,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ));
            assert_eq!(lock(&daemon.state).registry.live().count(), 0);
            assert!(daemon.recent_events(10).is_empty());
            assert!(lock(&state(&dir).state).questions.is_empty());
        }
    }

    #[tokio::test]
    async fn posted_question_answers_use_the_shared_queue_and_only_the_addressed_recipient_closes_it()
     {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        register(&daemon, "peer").await;
        let Response::Sent { message, .. } = daemon
            .handle(Request::PostQuestion {
                presentation: None,
                from: "asker".into(),
                to: "recipient".into(),
                question: "Continue?".into(),
                timeout_secs: 300,
                form: Default::default(),
            })
            .await
        else {
            panic!("question was not posted");
        };
        assert!(matches!(
            daemon
                .handle(Request::Answer {
                    from: Some("peer".into()),
                    message: message.clone(),
                    text: "Allow".into(),
                    choices: Vec::new(),
                    note: None,
                    other: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        assert!(matches!(
            daemon
                .handle(Request::Send {
                    from: "peer".into(),
                    to: "asker".into(),
                    kind: "chat".into(),
                    payload: json!({"text":"a peer comment"}),
                    reply_to: Some(message.clone()),
                    links: Vec::new(),
                    idempotency_key: None
                })
                .await,
            Response::Sent { .. }
        ));
        assert!(lock(&daemon.state).questions.contains_key(&message));
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: "Allow".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("recipient could not answer");
        };
        let before = lock(&daemon.state).next_seq;
        assert!(matches!(
            daemon
                .handle(Request::CancelQuestion {
                    agent: "asker".into(),
                    message: message.clone()
                })
                .await,
            Response::Ok
        ));
        assert_eq!(lock(&daemon.state).next_seq, before);
        drop(daemon);
        let daemon = state(&dir);
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let queue = &state.inboxes[&asker.id];
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[1].id, answer);
        assert_eq!(queue[1].reply_to, Some(message));
    }

    #[tokio::test]
    async fn only_the_asker_can_cancel_and_cancellation_finishes_the_wait_durably_once() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::Ask {
                        from: "asker".into(),
                        to: "recipient".into(),
                        question: "Still needed?".into(),
                        timeout_secs: 300,
                        form: Default::default(),
                    })
                    .await
            }
        });
        let pending = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(question) = lock(&daemon.state).questions.values().next().cloned() {
                    break question;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            daemon
                .handle(Request::CancelQuestion {
                    agent: "recipient".into(),
                    message: pending.id.clone()
                })
                .await,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        assert!(!waiting.is_finished());
        let cancel = || Request::CancelQuestion {
            agent: "asker".into(),
            message: pending.id.clone(),
        };
        assert!(matches!(daemon.handle(cancel()).await, Response::Ok));
        assert!(matches!(
            tokio::time::timeout(StdDuration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap(),
            Response::Error {
                code: ErrorCode::Cancelled,
                ..
            }
        ));
        let before = lock(&daemon.state).next_seq;
        assert!(matches!(daemon.handle(cancel()).await, Response::Ok));
        assert_eq!(lock(&daemon.state).next_seq, before);
        drop(daemon);
        let daemon = state(&dir);
        assert!(!lock(&daemon.state).questions.contains_key(&pending.id));
        assert_eq!(lock(&daemon.state).inboxes[&recipient.id][0].id, pending.id);
        assert!(matches!(
            daemon
                .handle(Request::Answer {
                    from: Some("recipient".into()),
                    message: pending.id.clone(),
                    text: "Too late".into(),
                    choices: Vec::new(),
                    note: None,
                    other: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ));
        assert_eq!(
            daemon
                .recent_events(20)
                .iter()
                .filter(|event| matches!(&event.kind,
            EventKind::QuestionCancelled { question, .. } if question == &pending.id))
                .count(),
            1
        );
    }

    /// One answer travels one way at a time. While a synchronous ask waits
    /// the queue never shows its answer; once handed over the row stays as
    /// an offer, since the reply is not a receipt; an answer nobody waits
    /// for is the queue's, and so is one held for an ask that ends without
    /// it.
    #[tokio::test]
    async fn an_answer_reaches_the_waiting_ask_or_the_queue_never_both() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let inbox = |daemon: Arc<Daemon>| async move {
            match daemon
                .handle(Request::Inbox {
                    agent: "asker".into(),
                    drain: false,
                })
                .await
            {
                Response::Messages { messages } => messages,
                other => panic!("{other:?}"),
            }
        };
        let routes = |daemon: &Arc<Daemon>| {
            daemon
                .recent_events(50)
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::AnswerRouted {
                        question,
                        answer,
                        route,
                    } => Some((question, answer, route)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        // A waiting ask.
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::Ask {
                        from: "asker".into(),
                        to: "recipient".into(),
                        question: "Which colour?".into(),
                        timeout_secs: 300,
                        form: Default::default(),
                    })
                    .await
            }
        });
        let pending = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(question) = lock(&daemon.state).questions.values().next().cloned() {
                    break question;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(lock(&daemon.state).question_waiters.contains(&pending.id));
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: pending.id.clone(),
                text: "Blue".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer failed");
        };
        let handed = tokio::time::timeout(StdDuration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(&handed, Response::Answer { message, text, .. } if *message == answer && text == "Blue"),
            "{handed:?}"
        );
        // Handed over: the row stays, recorded as offered, because the
        // written reply is not a receipt.
        let visible = inbox(daemon.clone()).await;
        assert!(visible.iter().any(|m| m.id == answer), "{visible:?}");
        assert!(
            lock(&daemon.state)
                .registry
                .get(&asker.id)
                .unwrap()
                .legacy_offers
                .contains_key(&answer)
        );
        assert!(lock(&daemon.state).held_answers.is_empty());
        assert!(!lock(&daemon.state).question_waiters.contains(&pending.id));
        assert_eq!(
            routes(&daemon),
            vec![(pending.id.clone(), answer.clone(), AnswerRoute::ToolResult)]
        );

        // Nobody waiting: the queue's, said so at once.
        let Response::Sent {
            message: posted, ..
        } = daemon
            .handle(Request::PostQuestion {
                from: "asker".into(),
                to: "recipient".into(),
                question: "And the size?".into(),
                presentation: None,
                timeout_secs: 300,
                form: Default::default(),
            })
            .await
        else {
            panic!("post failed");
        };
        let Response::Sent {
            message: queued, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: posted.clone(),
                text: "Large".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer failed");
        };
        let visible = inbox(daemon.clone()).await;
        assert!(visible.iter().any(|m| m.id == queued), "{visible:?}");
        assert_eq!(
            routes(&daemon).last(),
            Some(&(posted.clone(), queued.clone(), AnswerRoute::Queue))
        );

        // A plain send with reply_to that closes the question is the
        // answer, whichever request carried it: normalised to kind answer,
        // and held the same way while an ask waits.
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::Ask {
                        from: "asker".into(),
                        to: "recipient".into(),
                        question: "Which font?".into(),
                        timeout_secs: 300,
                        form: Default::default(),
                    })
                    .await
            }
        });
        let font = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(question) = lock(&daemon.state)
                    .questions
                    .values()
                    .find(|q| q.text == "Which font?")
                    .cloned()
                {
                    break question;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let Response::Sent { message: reply, .. } = daemon
            .handle(Request::Send {
                from: "recipient".into(),
                to: "asker".into(),
                kind: "chat".into(),
                payload: serde_json::json!({ "text": "Mono" }),
                reply_to: Some(font.id.clone()),
                links: Vec::new(),
                idempotency_key: None,
            })
            .await
        else {
            panic!("send failed");
        };
        assert!(matches!(
            tokio::time::timeout(StdDuration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap(),
            Response::Answer { message, text, .. } if message == reply && text == "Mono"
        ));
        let stored = lock(&daemon.state).inboxes[&asker.id]
            .iter()
            .find(|m| m.id == reply)
            .cloned()
            .expect("the reply stays queued as an offer");
        assert_eq!(
            stored.kind, "answer",
            "normalised where the question closed"
        );
        assert_eq!(
            routes(&daemon).last(),
            Some(&(font.id.clone(), reply.clone(), AnswerRoute::ToolResult))
        );

        // Held for an ask that ends without it: released to the queue.
        let Response::Sent {
            message: late_question,
            ..
        } = daemon
            .handle(Request::PostQuestion {
                from: "asker".into(),
                to: "recipient".into(),
                question: "Ship it?".into(),
                presentation: None,
                timeout_secs: 300,
                form: Default::default(),
            })
            .await
        else {
            panic!("post failed");
        };
        lock(&daemon.state)
            .question_waiters
            .insert(late_question.clone());
        let Response::Sent { message: held, .. } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: late_question.clone(),
                text: "Yes".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer failed");
        };
        assert!(
            !inbox(daemon.clone()).await.iter().any(|m| m.id == held),
            "held while the ask waits"
        );
        assert!(
            lock(&daemon.state).inboxes[&asker.id]
                .iter()
                .any(|m| m.id == held),
            "but durable"
        );
        // Nothing behind it is shown either: the queue keeps its order
        // for an answer that comes back to it.
        let Response::Sent { message: later, .. } = daemon
            .handle(Request::Send {
                from: "recipient".into(),
                to: "asker".into(),
                kind: "chat".into(),
                payload: serde_json::json!({ "text": "by the way" }),
                reply_to: None,
                links: Vec::new(),
                idempotency_key: None,
            })
            .await
        else {
            panic!("send failed");
        };
        assert!(
            !inbox(daemon.clone()).await.iter().any(|m| m.id == later),
            "behind the held answer"
        );
        // A hand-over whose bookkeeping cannot be stored does not happen:
        // the answer stays held, to go to the queue when the wait ends.
        {
            let mut state = lock(&daemon.state);
            state.storage_error = Some("disk gone".to_owned());
            assert!(!state.answer_handed_over("asker", &late_question, &held));
            assert!(state.held_answers.contains_key(&held));
            state.storage_error = None;
        }
        assert!(
            !inbox(daemon.clone()).await.iter().any(|m| m.id == held),
            "still held"
        );
        lock(&daemon.state).waiter_ended(&late_question);
        let visible: Vec<MessageId> = inbox(daemon.clone())
            .await
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            visible.ends_with(&[held.clone(), later]),
            "released to the queue, in order: {visible:?}"
        );
        assert_eq!(
            routes(&daemon).last(),
            Some(&(late_question, held, AnswerRoute::Queue))
        );
        assert!(lock(&daemon.state).held_answers.is_empty());
    }

    /// An asker with a bound controller keeps a handed-over answer in the
    /// queue as uncertain: the reply the daemon wrote is not a receipt, and
    /// the controller reconciles it against the provider's record of the
    /// tool call before it delivers or acknowledges it.
    #[tokio::test]
    async fn a_bound_asker_keeps_a_handed_over_answer_as_uncertain() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        register(&daemon, "recipient").await;
        let mut spec = AgentSpec {
            name: "asker".into(),
            runtime: "custom".into(),
            ..Default::default()
        };
        spec.labels.insert("session_id".into(), "thread-1".into());
        let Response::Agent { agent: asker } = daemon
            .handle(Request::Register {
                spec,
                pid: Some(std::process::id()),
                session: None,
            })
            .await
        else {
            panic!("register failed");
        };
        let me = std::process::id();
        let identity = agentdocker_core::ProcessIdentity {
            pid: me,
            started_at: agentdocker_host::procinfo::start_time(me).unwrap(),
        };
        const TOKEN: &str = "0123456789abcdef0123456789abcdef";
        assert!(matches!(
            daemon
                .handle(Request::BindInput {
                    agent: asker.id.to_string(),
                    provider: agentdocker_core::ProviderGeneration {
                        process: identity.clone(),
                        session: "thread-1".into(),
                        profile: "/etc/hosts".into(),
                    },
                    controller: identity,
                    token: TOKEN.into(),
                    launch: None,
                })
                .await,
            Response::InputBound { .. }
        ));
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::Ask {
                        from: "asker".into(),
                        to: "recipient".into(),
                        question: "Which colour?".into(),
                        timeout_secs: 300,
                        form: Default::default(),
                    })
                    .await
            }
        });
        let pending = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(question) = lock(&daemon.state).questions.values().next().cloned() {
                    break question;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: pending.id.clone(),
                text: "Blue".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("answer failed");
        };
        // Held: the controller's read shows nothing while the ask waits.
        let batch = daemon
            .handle(Request::ProviderInbox {
                agent: asker.id.to_string(),
                acknowledge: Vec::new(),
                token: Some(TOKEN.into()),
            })
            .await;
        assert!(
            matches!(&batch, Response::InputBatch { messages, answers_routed: true, .. } if messages.is_empty()),
            "{batch:?}"
        );
        assert!(matches!(
            tokio::time::timeout(StdDuration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap(),
            Response::Answer { .. }
        ));
        // Handed over: in the queue, flagged, for the controller to settle.
        let batch = daemon
            .handle(Request::ProviderInbox {
                agent: asker.id.to_string(),
                acknowledge: Vec::new(),
                token: Some(TOKEN.into()),
            })
            .await;
        assert!(
            matches!(&batch, Response::InputBatch { messages, uncertain, answers_routed: true, .. }
                if messages.iter().map(|m| &m.id).eq([&answer]) && *uncertain == vec![answer.clone()]),
            "{batch:?}"
        );
        assert!(daemon.recent_events(20).iter().any(|e| matches!(&e.kind,
            EventKind::AnswerRouted { answer: a, route: AnswerRoute::ToolResult, .. } if *a == answer)));
    }

    #[tokio::test]
    async fn a_cancelled_wait_never_accepts_a_later_queued_reply() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        for _ in 0..32 {
            let mut asking = Box::pin(daemon.ask(
                "asker".into(),
                "recipient".into(),
                "Continue?".into(),
                5,
                Default::default(),
            ));
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(asking.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            let pending = lock(&daemon.state)
                .questions
                .values()
                .next()
                .unwrap()
                .id
                .clone();
            assert!(matches!(
                daemon.cancel_question("asker", &pending),
                Response::Ok
            ));
            assert!(matches!(
                lock(&daemon.state).send(
                    recipient.id.to_string(),
                    Destination::Agent(asker.id.clone()),
                    "answer".into(),
                    json!({"text":"Allow"}),
                    Some(pending)
                ),
                Response::Sent { .. }
            ));
            assert!(matches!(
                asking.await,
                Response::Error {
                    code: ErrorCode::Cancelled,
                    ..
                }
            ));
        }
        assert_eq!(lock(&daemon.state).inboxes[&asker.id].len(), 32);
    }

    #[tokio::test]
    async fn failed_cancellation_keeps_the_question_and_emits_no_completion() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let Response::Sent { message, .. } = daemon
            .handle(Request::PostQuestion {
                presentation: None,
                from: "asker".into(),
                to: "recipient".into(),
                question: "Continue?".into(),
                timeout_secs: 300,
                form: Default::default(),
            })
            .await
        else {
            panic!("question was not posted");
        };
        let mut events = daemon.subscribe_events();
        lock(&daemon.state)
            .store
            .reject_event_for_test("question_cancelled");
        assert!(matches!(
            daemon
                .handle(Request::CancelQuestion {
                    agent: "asker".into(),
                    message: message.clone()
                })
                .await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert!(events.try_recv().is_err());
        drop(daemon);
        assert!(lock(&state(&dir).state).questions.contains_key(&message));
    }

    #[tokio::test]
    async fn disconnected_questions_survive_restart_and_accept_exactly_one_answer() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::Ask {
                        from: "asker".into(),
                        to: "recipient".into(),
                        question: "continue after restart?".into(),
                        timeout_secs: 300,
                        form: Default::default(),
                    })
                    .await
            }
        });
        let pending = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(question) = lock(&daemon.state).questions.values().next().cloned() {
                    break question;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        waiting.abort();
        let _ = waiting.await;
        drop(daemon);

        let daemon = state(&dir);
        assert_eq!(
            lock(&daemon.state).open_questions(None),
            vec![pending.clone()]
        );
        let request = || Request::Answer {
            from: Some("recipient".into()),
            message: pending.id.clone(),
            text: "continue".into(),
            choices: Vec::new(),
            note: None,
            other: None,
        };
        let (first, second) = tokio::join!(daemon.handle(request()), daemon.handle(request()));
        assert_eq!(
            [&first, &second]
                .iter()
                .filter(|response| matches!(response, Response::Sent { .. }))
                .count(),
            1
        );
        assert_eq!(
            [&first, &second]
                .iter()
                .filter(|response| matches!(
                    response,
                    Response::Error {
                        code: ErrorCode::NotFound,
                        ..
                    }
                ))
                .count(),
            1
        );
        drop(daemon);

        let daemon = state(&dir);
        let state = lock(&daemon.state);
        assert!(state.questions.is_empty());
        assert!(
            state
                .store
                .documents::<Question>("question", None)
                .unwrap()
                .is_empty()
        );
        let replies = state.inboxes.get(&asker.id).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].reply_to, Some(pending.id));
        assert_eq!(replies[0].payload["text"], "continue");
    }

    #[tokio::test]
    async fn failed_question_publication_leaves_no_inbox_route_or_live_event() {
        for rejected in ["message_sent", "question_opened"] {
            let dir = TempDir::new().unwrap();
            let daemon = state(&dir);
            let recipient = register(&daemon, "recipient").await;
            let mut events = daemon.subscribe_events();
            let mut messages = lock(&daemon.state).bus.subscribe();
            let mut state = lock(&daemon.state);
            let before = state.store.max_event_seq().unwrap();
            state.store.reject_event_for_test(rejected);
            let mut pending = question(300);
            pending.to = Destination::Agent(recipient.id);
            assert!(!remember(&mut state, pending));
            assert!(state.write_failure().is_some());
            assert!(state.questions.is_empty());
            assert!(state.inboxes.values().all(VecDeque::is_empty));
            assert!(state.store.load_inboxes().unwrap().is_empty());
            assert!(
                state
                    .store
                    .documents::<Question>("question", None)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(state.store.max_event_seq().unwrap(), before);
            assert!(events.try_recv().is_err());
            assert!(messages.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn failed_answer_preserves_route_and_does_not_queue_an_uncommitted_reply() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let mut pending = question(300);
        pending.from = asker.id.to_string();
        assert!(remember(&mut lock(&daemon.state), pending.clone()));
        lock(&daemon.state)
            .store
            .reject_event_for_test("question_closed");
        let response = daemon
            .handle(Request::Answer {
                from: None,
                message: pending.id.clone(),
                text: "reply".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await;
        assert!(matches!(
            response,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        drop(daemon);
        let daemon = state(&dir);
        let state = lock(&daemon.state);
        assert!(state.questions.contains_key(&pending.id));
        assert!(state.inboxes.get(&asker.id).is_none_or(VecDeque::is_empty));
    }

    #[test]
    fn expiration_is_durable_and_storage_failure_does_not_forget_the_route() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let pending = question(300);
        assert!(remember(&mut lock(&daemon.state), pending.clone()));
        {
            let mut state = lock(&daemon.state);
            state.store.reject_event_for_test("question_closed");
            state.expire_questions(pending.expires_at);
            assert!(state.write_failure().is_some());
            assert!(state.questions.contains_key(&pending.id));
            assert_eq!(
                state.store.documents::<Question>("question", None).unwrap(),
                vec![pending.clone()]
            );
        }
        drop(daemon);
        let daemon = state(&dir);
        lock(&daemon.state).expire_questions(pending.expires_at);
        assert!(lock(&daemon.state).questions.is_empty());
        drop(daemon);
        assert!(lock(&state(&dir).state).questions.is_empty());
    }

    #[test]
    fn restart_expires_old_questions_once() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let pending = question(-1);
        assert!(remember(&mut lock(&daemon.state), pending.clone()));
        drop(daemon);
        let daemon = state(&dir);
        assert!(lock(&daemon.state).questions.is_empty());
        let count = daemon
            .recent_events(10)
            .iter()
            .filter(|event| {
                matches!(&event.kind,
            EventKind::QuestionClosed { question, answer: None, .. } if question == &pending.id)
            })
            .count();
        assert_eq!(count, 1);
        drop(daemon);
        let daemon = state(&dir);
        assert_eq!(
            daemon
                .recent_events(10)
                .iter()
                .filter(|event| matches!(&event.kind,
            EventKind::QuestionClosed { question, answer: None, .. } if question == &pending.id))
                .count(),
            1
        );
    }

    /// A full table refuses rather than evicts. Every entry has a caller
    /// blocked on it, and dropping one would leave that caller waiting
    /// out its whole timeout for an answer nobody can deliver.
    #[test]
    fn a_full_table_refuses_instead_of_dropping_somebody_elses_question() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let mut state = lock(&daemon.state);
        for _ in 0..MAX_QUESTIONS {
            assert!(remember(&mut state, question(300)));
        }
        let refused = question(300);
        assert!(!remember(&mut state, refused.clone()));
        assert_eq!(state.questions.len(), MAX_QUESTIONS);
        assert!(!state.questions.contains_key(&refused.id));
    }

    /// Expired questions are nobody's business, so they make room.
    #[test]
    fn expired_questions_make_room_for_new_ones() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let mut state = lock(&daemon.state);
        for _ in 0..MAX_QUESTIONS {
            assert!(remember(&mut state, question(-1)));
        }
        let fresh = question(300);
        assert!(remember(&mut state, fresh.clone()));
        assert_eq!(state.questions.len(), 1);
        assert!(state.questions.contains_key(&fresh.id));
    }

    fn colours(stale_after_secs: Option<u64>, stale_action: StaleAction) -> QuestionForm {
        QuestionForm {
            options: vec![
                agentdocker_core::QuestionOption {
                    label: "Blue".into(),
                    description: "the current theme".into(),
                },
                agentdocker_core::QuestionOption {
                    label: "Green".into(),
                    description: String::new(),
                },
            ],
            stale_after_secs,
            stale_action,
            ..QuestionForm::default()
        }
    }

    fn typed(seconds: i64, form: QuestionForm) -> Question {
        Question {
            form,
            ..question(seconds)
        }
    }

    fn stale_events(daemon: &Arc<Daemon>, id: &MessageId) -> usize {
        daemon
            .recent_events(50)
            .iter()
            .filter(|event| {
                matches!(&event.kind, EventKind::QuestionStale { question, .. } if question == id)
            })
            .count()
    }

    /// Poll a blocking ask once, so its question is open and its waiter
    /// registered, and hand back the question's id.
    async fn open_ask(
        asking: &mut std::pin::Pin<Box<impl std::future::Future<Output = Response>>>,
        daemon: &Arc<Daemon>,
    ) -> MessageId {
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(asking.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        lock(&daemon.state)
            .questions
            .values()
            .next()
            .expect("the ask opened its question")
            .id
            .clone()
    }

    /// A form that does not hold is refused before anything is stored; one
    /// that does is stored with the question, numbered under its words in
    /// the message, kept across a restart, and answered by number as by
    /// label, the answer carrying the labels chosen.
    #[tokio::test]
    async fn typed_questions_are_validated_stored_and_answered_by_number() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let refused = |form: QuestionForm, presentation: Option<QuestionPresentation>| {
            let daemon = daemon.clone();
            async move {
                matches!(
                    daemon
                        .post_question(
                            "asker".into(),
                            "recipient".into(),
                            "Which theme?".into(),
                            presentation,
                            300,
                            form,
                        )
                        .await,
                    Response::Error {
                        code: ErrorCode::Invalid,
                        ..
                    }
                )
            }
        };
        let mut twice = colours(None, StaleAction::KeepWaiting);
        twice.options[1].label = "Blue".into();
        assert!(refused(twice, None).await, "a repeated label");
        assert!(
            refused(colours(Some(300), StaleAction::Withdraw), None).await,
            "stale no earlier than expiry"
        );
        assert!(
            refused(
                colours(
                    Some(10),
                    StaleAction::AnswerDefault {
                        label: "Red".into()
                    }
                ),
                None
            )
            .await,
            "a default outside the options"
        );
        let presentation = QuestionPresentation::Choices {
            question: "Which theme?".into(),
            options: colours(None, StaleAction::KeepWaiting).options,
        };
        assert!(
            matches!(
                daemon
                    .post_question(
                        "asker".into(),
                        "recipient".into(),
                        presentation.text(),
                        Some(presentation),
                        300,
                        colours(None, StaleAction::KeepWaiting),
                    )
                    .await,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "choices are offered once"
        );
        assert!(lock(&daemon.state).questions.is_empty());

        let mut form = colours(Some(60), StaleAction::KeepWaiting);
        form.kind = agentdocker_core::QuestionKind::Permission;
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                "Which theme?".into(),
                None,
                300,
                form.clone(),
            )
            .await
        else {
            panic!("the typed question was not posted");
        };
        let delivered = lock(&daemon.state).inboxes[&recipient.id]
            .iter()
            .find(|m| m.id == message)
            .cloned()
            .expect("the question reached its recipient");
        let text = delivered.payload["text"].as_str().unwrap();
        assert!(
            text.starts_with("Which theme?\n\nChoose one, by number or label:\n1. Blue — the current theme\n2. Green\nOther:"),
            "{text}"
        );
        assert_eq!(delivered.payload["kind"], "permission");
        assert_eq!(delivered.payload["options"][1]["label"], "Green");
        drop(daemon);
        let daemon = state(&dir);
        {
            let state = lock(&daemon.state);
            let stored = &state.questions[&message];
            assert_eq!(stored.form, form);
            assert_eq!(stored.text, "Which theme?");
            assert_eq!(stored.stale_since, None);
        }
        assert!(
            matches!(
                daemon
                    .handle(Request::Answer {
                        from: Some("recipient".into()),
                        message: message.clone(),
                        text: String::new(),
                        choices: vec!["1".into(), "2".into()],
                        note: None,
                        other: None,
                    })
                    .await,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "one choice unless multi_select"
        );
        assert!(lock(&daemon.state).questions.contains_key(&message));
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: "2".into(),
                choices: Vec::new(),
                note: Some("the mock-ups won".into()),
                other: None,
            })
            .await
        else {
            panic!("the answer was refused");
        };
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let reply = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .cloned()
            .expect("the answer reached the asker");
        assert_eq!(reply.kind, "answer");
        assert_eq!(reply.payload["text"], "Green — the mock-ups won");
        assert_eq!(reply.payload["choices"], json!(["Green"]));
        assert_eq!(reply.payload["note"], "the mock-ups won");
        assert!(reply.payload.get("default").is_none());
    }

    /// A reply through Send closes a typed question under the same rules
    /// as `answer`: a choice outside the options is refused when Other is
    /// not allowed, a number is normalised to its label, and the question
    /// stays open until a reply fits.
    #[tokio::test]
    async fn a_send_reply_is_held_to_the_options_like_an_answer() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let mut form = colours(None, StaleAction::KeepWaiting);
        form.allow_other = false;
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                "Which theme?".into(),
                None,
                300,
                form,
            )
            .await
        else {
            panic!("the typed question was not posted");
        };
        let reply = |text: &str| {
            lock(&daemon.state).send(
                recipient.id.to_string(),
                Destination::Agent(asker.id.clone()),
                "chat".into(),
                json!({"text": text}),
                Some(message.clone()),
            )
        };
        assert!(
            matches!(
                reply("Red"),
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "outside the options, no Other"
        );
        assert!(lock(&daemon.state).questions.contains_key(&message));
        assert!(
            matches!(
                daemon
                    .handle(Request::Answer {
                        from: Some("recipient".into()),
                        message: message.clone(),
                        text: "Red".into(),
                        choices: Vec::new(),
                        note: None,
                        other: None,
                    })
                    .await,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "the same through answer"
        );
        let Response::Sent {
            message: answer, ..
        } = reply("2")
        else {
            panic!("a number is a choice");
        };
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let accepted = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .expect("the reply reached the asker");
        assert_eq!(accepted.kind, "answer");
        assert_eq!(accepted.payload["text"], "Green", "normalised to its label");
        assert_eq!(accepted.payload["choices"], json!(["Green"]));
    }

    /// A reply that closes a question without options is its words: the
    /// `choices`, `other` and `default` it claims are dropped, so no
    /// recipient's reply reaches the asker as the daemon's default.
    #[tokio::test]
    async fn a_reply_to_a_plain_question_claims_no_choices_and_no_default() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let Response::Sent { message, .. } = daemon
            .post_question(
                "asker".into(),
                "recipient".into(),
                "Ship it?".into(),
                None,
                300,
                QuestionForm::default(),
            )
            .await
        else {
            panic!("the question was not posted");
        };
        let Response::Sent {
            message: answer, ..
        } = lock(&daemon.state).send(
            recipient.id.to_string(),
            Destination::Agent(asker.id.clone()),
            "chat".into(),
            json!({"text": "yes", "default": true, "choices": ["Deny"], "other": "no"}),
            Some(message.clone()),
        )
        else {
            panic!("the reply closes the question");
        };
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&message));
        let accepted = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == answer)
            .expect("the reply reached the asker");
        assert_eq!(accepted.kind, "answer");
        assert_eq!(accepted.payload, json!({"text": "yes"}));
        let read = QuestionAnswer::from_payload(&accepted.payload);
        assert!(!read.default);
        assert!(read.choices.is_empty());
        assert_eq!(read.other, None);
    }

    /// A reply sent in the daemon's name that closes nothing (the question
    /// was put to somebody else) is not the answer: it reaches the asker's
    /// queue as a message, and the waiting `ask` hands over the reply its
    /// committed closure names, whichever came first.
    #[tokio::test]
    async fn a_reply_in_the_daemons_name_does_not_stand_in_front_of_the_answer() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let mut asking = Box::pin(daemon.ask(
            "asker".into(),
            "recipient".into(),
            "Which theme?".into(),
            300,
            QuestionForm::default(),
        ));
        let pending = open_ask(&mut asking, &daemon).await;
        let Response::Sent {
            message: impostor, ..
        } = lock(&daemon.state).send(
            DEFAULT_ANSWERER.to_owned(),
            Destination::Agent(asker.id.clone()),
            "chat".into(),
            json!({"text": "Blue", "default": true}),
            Some(pending.clone()),
        )
        else {
            panic!("a reply from a sender the question was not put to is an ordinary message");
        };
        assert!(
            lock(&daemon.state).questions.contains_key(&pending),
            "it closed nothing"
        );
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: pending.clone(),
                text: "Green".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("the recipient answers");
        };
        let Response::Answer {
            message,
            from,
            text,
            default,
            ..
        } = asking.await
        else {
            panic!("the ask did not get the answer");
        };
        assert_eq!(message, answer);
        assert_ne!(message, impostor);
        assert_eq!(from, recipient.id.to_string());
        assert_eq!(text, "Green");
        assert!(!default);
    }

    fn reply(id: &str) -> Envelope {
        let mut envelope = Envelope::new(
            "recipient",
            Destination::Agent("asker".into()),
            "answer",
            json!({"text": id}),
            Some(MessageId::from("q".to_owned())),
            Utc::now(),
        );
        envelope.id = MessageId::from(id.to_owned());
        envelope
    }

    /// The closure names the answer whichever came first, the reply or the
    /// closure, and the bound on kept replies never loses it: a reply the
    /// closure already names is kept past the bound, and one not kept is
    /// recovered from where the daemon stored it.
    #[test]
    fn the_answer_the_closure_names_is_handed_over_in_either_order_and_past_the_bound() {
        let none = |_: &MessageId| None;
        // The reply first, then the closure.
        let mut candidates = AnswerCandidates::default();
        candidates.offer(reply("impostor"));
        candidates.offer(reply("real"));
        assert!(candidates.take(none).is_none(), "nothing named yet");
        candidates.accept(MessageId::from("real".to_owned()));
        assert_eq!(
            candidates.take(none).map(|e| e.id.to_string()),
            Some("real".to_owned())
        );
        // The closure first, then the reply, the bound already reached.
        let mut candidates = AnswerCandidates::default();
        for n in 0..MAX_ANSWER_CANDIDATES {
            candidates.offer(reply(&format!("impostor-{n}")));
        }
        candidates.accept(MessageId::from("real".to_owned()));
        candidates.offer(reply("real"));
        assert_eq!(
            candidates.take(none).map(|e| e.id.to_string()),
            Some("real".to_owned())
        );
        // The reply first but not kept, the bound reached before it; the
        // closure then finds it where it is stored.
        let mut candidates = AnswerCandidates::default();
        for n in 0..MAX_ANSWER_CANDIDATES {
            candidates.offer(reply(&format!("impostor-{n}")));
        }
        candidates.offer(reply("real"));
        candidates.accept(MessageId::from("real".to_owned()));
        assert!(candidates.take(none).is_none(), "not kept, not found");
        let recovered = candidates.take(|id| (id.as_str() == "real").then(|| reply("real")));
        assert_eq!(recovered.map(|e| e.id.to_string()), Some("real".to_owned()));
        // The closure first and the reply never seen on the bus.
        let mut candidates = AnswerCandidates::default();
        candidates.accept(MessageId::from("real".to_owned()));
        let recovered = candidates.take(|id| (id.as_str() == "real").then(|| reply("real")));
        assert_eq!(recovered.map(|e| e.id.to_string()), Some("real".to_owned()));
    }

    /// More non-closing replies in the daemon's name than the ask keeps,
    /// then the recipient's answer: the ask still gets the answer, from
    /// the asker's queue where it was stored with its closure.
    #[tokio::test]
    async fn a_flood_of_replies_in_the_daemons_name_does_not_lose_the_answer() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let mut asking = Box::pin(daemon.ask(
            "asker".into(),
            "recipient".into(),
            "Which theme?".into(),
            300,
            QuestionForm::default(),
        ));
        let pending = open_ask(&mut asking, &daemon).await;
        for n in 0..MAX_ANSWER_CANDIDATES {
            let Response::Sent { .. } = lock(&daemon.state).send(
                DEFAULT_ANSWERER.to_owned(),
                Destination::Agent(asker.id.clone()),
                "chat".into(),
                json!({"text": format!("Blue {n}"), "default": true}),
                Some(pending.clone()),
            ) else {
                panic!("an ordinary message is sent");
            };
        }
        assert!(lock(&daemon.state).questions.contains_key(&pending));
        let Response::Sent {
            message: answer, ..
        } = daemon
            .handle(Request::Answer {
                from: Some("recipient".into()),
                message: pending.clone(),
                text: "Green".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await
        else {
            panic!("the recipient answers");
        };
        let Response::Answer {
            message,
            from,
            text,
            default,
            ..
        } = asking.await
        else {
            panic!("the ask did not get the answer");
        };
        assert_eq!(message, answer);
        assert_eq!(from, recipient.id.to_string());
        assert_eq!(text, "Green");
        assert!(!default);
    }

    /// An answer's Other reaches its asker as written: "2" beside the
    /// options "30" and "60" is "2", alone or beside a pick, never the
    /// second option; a question that takes no Other refuses it and stays
    /// open. Every answer is checked again where it closes the question, so
    /// this also holds the daemon's own re-reading of it to the same rule.
    #[tokio::test]
    async fn an_other_is_delivered_as_written_never_as_a_label_or_number() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let numbers = |multi_select: bool, allow_other: bool| QuestionForm {
            options: ["30", "60"]
                .map(|label| agentdocker_core::QuestionOption {
                    label: label.into(),
                    description: String::new(),
                })
                .to_vec(),
            multi_select,
            allow_other,
            ..QuestionForm::default()
        };
        let post = |form: QuestionForm| {
            let daemon = daemon.clone();
            async move {
                let Response::Sent { message, .. } = daemon
                    .post_question(
                        "asker".into(),
                        "recipient".into(),
                        "How many seconds?".into(),
                        None,
                        300,
                        form,
                    )
                    .await
                else {
                    panic!("the question was not posted");
                };
                message
            }
        };
        let answer = |message: &MessageId, choices: &[&str], other: Option<&str>| {
            let daemon = daemon.clone();
            let request = Request::Answer {
                from: Some("recipient".into()),
                message: message.clone(),
                text: String::new(),
                choices: choices.iter().map(|c| (*c).to_owned()).collect(),
                other: other.map(str::to_owned),
                note: None,
            };
            async move { daemon.handle(request).await }
        };
        let delivered = |reply: &MessageId| {
            lock(&daemon.state).inboxes[&asker.id]
                .iter()
                .find(|m| m.id == *reply)
                .map(|m| m.payload.clone())
                .expect("the answer reached the asker")
        };

        let alone = post(numbers(false, true)).await;
        let Response::Sent { message: reply, .. } = answer(&alone, &[], Some("2")).await else {
            panic!("the Other alone was refused");
        };
        let payload = delivered(&reply);
        assert_eq!(payload["text"], "2", "{payload}");
        assert_eq!(payload["other"], "2", "{payload}");
        assert!(payload.get("choices").is_none(), "{payload}");
        assert!(!lock(&daemon.state).questions.contains_key(&alone));

        let beside = post(numbers(true, true)).await;
        let Response::Sent { message: reply, .. } = answer(&beside, &["30"], Some("2")).await
        else {
            panic!("a pick and the Other were refused");
        };
        let payload = delivered(&reply);
        assert_eq!(payload["text"], "30, 2", "{payload}");
        assert_eq!(payload["choices"], json!(["30"]), "{payload}");
        assert_eq!(payload["other"], "2", "{payload}");

        let strict = post(numbers(true, false)).await;
        assert!(matches!(
            answer(&strict, &[], Some("2")).await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        assert!(
            lock(&daemon.state).questions.contains_key(&strict),
            "refused, so still open"
        );
    }

    /// Keeping waiting marks the question stale once, durably, with its
    /// event, and leaves it open; a question past both windows at once
    /// only expires.
    #[test]
    fn a_stale_question_that_keeps_waiting_is_marked_once_and_stays_open() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let pending = typed(300, colours(Some(10), StaleAction::KeepWaiting));
        assert!(remember(&mut lock(&daemon.state), pending.clone()));
        let stale_at = pending.asked_at + Duration::seconds(10);
        {
            let mut state = lock(&daemon.state);
            state.expire_questions(stale_at - Duration::seconds(1));
            assert_eq!(state.questions[&pending.id].stale_since, None);
            state.expire_questions(stale_at);
            assert_eq!(state.questions[&pending.id].stale_since, Some(stale_at));
            state.expire_questions(stale_at + Duration::seconds(5));
            assert_eq!(state.questions[&pending.id].stale_since, Some(stale_at));
            assert_eq!(
                state.store.documents::<Question>("question", None).unwrap()[0].stale_since,
                Some(stale_at)
            );
        }
        assert_eq!(stale_events(&daemon, &pending.id), 1);
        drop(daemon);
        let daemon = state(&dir);
        assert_eq!(
            lock(&daemon.state).questions[&pending.id].stale_since,
            Some(stale_at)
        );
        lock(&daemon.state).expire_questions(stale_at + Duration::seconds(20));
        assert_eq!(stale_events(&daemon, &pending.id), 1, "stale is said once");
        assert!(lock(&daemon.state).questions.contains_key(&pending.id));

        let both = typed(30, colours(Some(10), StaleAction::Withdraw));
        assert!(remember(&mut lock(&daemon.state), both.clone()));
        lock(&daemon.state).expire_questions(both.expires_at);
        assert_eq!(
            stale_events(&daemon, &both.id),
            0,
            "expired, never also stale"
        );
        assert!(!lock(&daemon.state).questions.contains_key(&both.id));
    }

    /// The default answer closes the question through the publish path an
    /// answer takes, from `agentd`, and the waiting ask gets it as its
    /// answer, marked the default.
    #[tokio::test]
    async fn a_stale_default_answers_the_waiting_ask_from_the_daemon() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let form = colours(
            Some(1),
            StaleAction::AnswerDefault {
                label: "Blue".into(),
            },
        );
        let mut asking = Box::pin(daemon.ask(
            "asker".into(),
            "recipient".into(),
            "Which theme?".into(),
            300,
            form,
        ));
        let pending = open_ask(&mut asking, &daemon).await;
        let asked_at = lock(&daemon.state).questions[&pending].asked_at;
        lock(&daemon.state).expire_questions(asked_at + Duration::seconds(1));
        let Response::Answer {
            message,
            from,
            text,
            choices,
            other,
            note,
            default,
        } = asking.await
        else {
            panic!("the ask did not get the default answer");
        };
        assert_eq!(from, DEFAULT_ANSWERER);
        assert_eq!(text, "Blue");
        assert_eq!(choices, vec!["Blue".to_owned()]);
        assert_eq!(other, None);
        assert_eq!(note, None);
        assert!(default);
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&pending));
        let reply = state.inboxes[&asker.id]
            .iter()
            .find(|m| m.id == message)
            .expect("the default answer is in the asker's queue too");
        assert_eq!(reply.from, DEFAULT_ANSWERER);
        assert_eq!(reply.kind, "answer");
        assert_eq!(reply.payload["default"], true);
        drop(state);
        let kinds: Vec<_> = daemon
            .recent_events(50)
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::QuestionStale { question, action } if question == pending => {
                    Some(format!("stale:{action}"))
                }
                EventKind::QuestionClosed {
                    question, answer, ..
                } if question == pending => Some(format!("closed:{}", answer.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["stale:answer:Blue".to_owned(), "closed:true".to_owned()]
        );
    }

    /// Two defaults due in one sweep are each answered exactly once: the
    /// publish of one does not run the sweep again, and the other is read
    /// afresh before it is acted on.
    #[tokio::test]
    async fn two_due_defaults_in_one_sweep_are_each_answered_once() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let mut first = typed(
            300,
            colours(
                Some(10),
                StaleAction::AnswerDefault {
                    label: "Blue".into(),
                },
            ),
        );
        first.from = asker.id.to_string();
        let mut second = typed(
            300,
            colours(
                Some(10),
                StaleAction::AnswerDefault {
                    label: "Green".into(),
                },
            ),
        );
        second.from = asker.id.to_string();
        {
            let mut state = lock(&daemon.state);
            assert!(remember(&mut state, first.clone()));
            assert!(remember(&mut state, second.clone()));
            // Both were asked twenty seconds ago, so both are due by the
            // real clock: the clock a sweep run again from inside the first
            // default's publish would read, which is how the second would
            // be defaulted twice.
            let earlier = Utc::now() - Duration::seconds(20);
            for question in state.questions.values_mut() {
                question.asked_at = earlier;
            }
            state.expire_questions(Utc::now());
            assert!(state.questions.is_empty(), "both answered by default");
            assert!(
                state
                    .store
                    .documents::<Question>("question", None)
                    .unwrap()
                    .is_empty()
            );
            let answers: Vec<_> = state.inboxes[&asker.id]
                .iter()
                .filter(|m| m.kind == "answer")
                .map(|m| (m.reply_to.clone().unwrap(), m.payload["text"].clone()))
                .collect();
            assert_eq!(answers.len(), 2, "{answers:?}");
            assert!(answers.contains(&(first.id.clone(), json!("Blue"))));
            assert!(answers.contains(&(second.id.clone(), json!("Green"))));
        }
        for id in [&first.id, &second.id] {
            assert_eq!(stale_events(&daemon, id), 1);
            let closed = daemon
                .recent_events(50)
                .iter()
                .filter(|event| {
                    matches!(&event.kind, EventKind::QuestionClosed { question, answer: Some(_), .. } if question == id)
                })
                .count();
            assert_eq!(closed, 1);
        }
        lock(&daemon.state).expire_questions(Utc::now() + Duration::seconds(20));
        assert_eq!(stale_events(&daemon, &first.id), 1);
        assert_eq!(stale_events(&daemon, &second.id), 1);
    }

    /// A default answer that cannot be published leaves the question as it
    /// was, unmarked, so the next sweep tries again; once it can be, it is
    /// answered once, its stale event in the answer's transaction.
    #[tokio::test]
    async fn a_default_that_cannot_be_published_is_tried_again_next_sweep() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let mut pending = typed(
            300,
            colours(
                Some(10),
                StaleAction::AnswerDefault {
                    label: "Blue".into(),
                },
            ),
        );
        pending.from = asker.id.to_string();
        let stale_at = pending.asked_at + Duration::seconds(10);
        {
            let mut state = lock(&daemon.state);
            assert!(remember(&mut state, pending.clone()));
            state.store.reject_event_for_test("question_stale");
            state.expire_questions(stale_at);
            assert!(state.write_failure().is_some());
            assert_eq!(state.questions[&pending.id].stale_since, None);
            assert!(state.inboxes.get(&asker.id).is_none_or(|q| q.is_empty()));
        }
        assert_eq!(stale_events(&daemon, &pending.id), 0);
        drop(daemon);
        let daemon = state(&dir);
        {
            let mut state = lock(&daemon.state);
            assert_eq!(
                state.questions[&pending.id].stale_since, None,
                "nothing was stored"
            );
            state.expire_questions(stale_at + Duration::seconds(1));
            assert!(!state.questions.contains_key(&pending.id));
            assert_eq!(
                state.inboxes[&asker.id]
                    .iter()
                    .filter(|m| m.kind == "answer")
                    .count(),
                1
            );
        }
        assert_eq!(stale_events(&daemon, &pending.id), 1);
    }

    /// The log lines written while `run` runs, at debug and above, without
    /// colour or time: what an operator reads in `agentd.log`.
    fn logged(run: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// A default refused by a full inbox is tried on every sweep but said
    /// once at warn, at debug while it stays refused, and once at info when
    /// it goes through or its question expires first.
    #[tokio::test]
    async fn a_refused_default_is_said_once_then_quietly_until_it_resolves() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let blue = || {
            colours(
                Some(10),
                StaleAction::AnswerDefault {
                    label: "Blue".into(),
                },
            )
        };
        let mut pending = typed(300, blue());
        pending.from = asker.id.to_string();
        let mut doomed = typed(30, blue());
        doomed.from = asker.id.to_string();
        let log = logged(|| {
            let mut state = lock(&daemon.state);
            assert!(remember(&mut state, pending.clone()));
            // The asker's queue is full: the default is refused, nothing failed.
            state.inbox_bytes.insert(asker.id.clone(), INBOX_BYTES);
            let stale_at = pending.asked_at + Duration::seconds(10);
            for tick in 0..3 {
                state.expire_questions(stale_at + Duration::seconds(tick));
                assert!(state.write_failure().is_none());
                assert_eq!(
                    state.questions[&pending.id].stale_since, None,
                    "unmarked, so tried again"
                );
            }
            assert!(state.blocked_defaults.contains(&pending.id));
            state.inbox_bytes.insert(asker.id.clone(), 0);
            state.expire_questions(stale_at + Duration::seconds(3));
            assert!(
                !state.questions.contains_key(&pending.id),
                "answered once it could be"
            );
            assert!(state.blocked_defaults.is_empty());

            assert!(remember(&mut state, doomed.clone()));
            state.inbox_bytes.insert(asker.id.clone(), INBOX_BYTES);
            state.expire_questions(doomed.asked_at + Duration::seconds(10));
            assert!(state.blocked_defaults.contains(&doomed.id));
            state.expire_questions(doomed.expires_at);
            assert!(!state.questions.contains_key(&doomed.id));
            assert!(state.blocked_defaults.is_empty());
        });
        let said = |question: &Question, words: &str, level: &str| {
            let lines: Vec<_> = log
                .lines()
                .filter(|line| line.contains(words) && line.contains(question.id.as_str()))
                .collect();
            assert!(lines.iter().all(|line| line.contains(level)), "{log}");
            lines.len()
        };
        let refused = "stale default answer could not be published";
        assert_eq!(said(&pending, refused, "WARN"), 1, "{log}");
        assert_eq!(
            said(&pending, "stale default answer is still refused", "DEBUG"),
            2,
            "{log}"
        );
        assert_eq!(
            said(&pending, "published after it was refused", "INFO"),
            1,
            "{log}"
        );
        assert_eq!(said(&doomed, refused, "WARN"), 1, "{log}");
        assert_eq!(
            said(&doomed, "closed before its refused stale default", "INFO"),
            1,
            "{log}"
        );
        assert_eq!(
            said(&doomed, "published after it was refused", "INFO"),
            0,
            "{log}"
        );
        assert_eq!(stale_events(&daemon, &pending.id), 1);
        assert_eq!(
            stale_events(&daemon, &doomed.id),
            0,
            "it expired, never went stale"
        );
    }

    /// Withdrawing closes the question unanswered and ends the wait with a
    /// timeout, the stale event first.
    #[tokio::test]
    async fn a_withdrawn_stale_question_ends_the_wait_with_a_timeout() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let mut asking = Box::pin(daemon.ask(
            "asker".into(),
            "recipient".into(),
            "Which theme?".into(),
            300,
            colours(Some(1), StaleAction::Withdraw),
        ));
        let pending = open_ask(&mut asking, &daemon).await;
        let asked_at = lock(&daemon.state).questions[&pending].asked_at;
        lock(&daemon.state).expire_questions(asked_at + Duration::seconds(1));
        // Still `timeout`, saying which ending it was.
        let answer = asking.await;
        assert!(
            matches!(&answer, Response::Error { code: ErrorCode::Timeout, message, details: Some(details) }
                if message.contains("withdrawn") && *details == json!({ "closed": "withdrawn" })),
            "{answer:?}"
        );
        let state = lock(&daemon.state);
        assert!(!state.questions.contains_key(&pending));
        assert!(
            state.inboxes.get(&asker.id).is_none_or(|q| q.is_empty()),
            "nothing is answered"
        );
        assert!(
            state
                .store
                .documents::<Question>("question", None)
                .unwrap()
                .is_empty()
        );
        drop(state);
        let kinds: Vec<_> = daemon
            .recent_events(50)
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::QuestionStale { question, action } if question == pending => {
                    Some(format!("stale:{action}"))
                }
                EventKind::QuestionClosed {
                    question, answer, ..
                } if question == pending => Some(format!("closed:{}", answer.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["stale:withdraw".to_owned(), "closed:false".to_owned()]
        );
        assert!(daemon.recent_events(50).iter().any(|event| event.kind
            == EventKind::QuestionClosed {
                question: pending.clone(),
                answer: None,
                reason: Some(agentdocker_core::CloseReason::Withdrawn),
            }));
    }

    /// A question whose time runs out while its `ask` waits ends the wait
    /// with `timeout` saying it expired: told apart from a withdrawal by
    /// the closing's reason, not by its words.
    #[tokio::test]
    async fn an_expired_question_ends_the_wait_saying_it_expired() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        register(&daemon, "asker").await;
        register(&daemon, "recipient").await;
        let mut asking = Box::pin(daemon.ask(
            "asker".into(),
            "recipient".into(),
            "Which theme?".into(),
            300,
            QuestionForm::default(),
        ));
        let pending = open_ask(&mut asking, &daemon).await;
        let expires_at = lock(&daemon.state).questions[&pending].expires_at;
        lock(&daemon.state).expire_questions(expires_at);
        let answer = asking.await;
        assert!(
            matches!(&answer, Response::Error { code: ErrorCode::Timeout, message, details: Some(details) }
                if message.contains("expired") && *details == json!({ "closed": "expired" })),
            "{answer:?}"
        );
        assert!(daemon.recent_events(50).iter().any(|event| event.kind
            == EventKind::QuestionClosed {
                question: pending.clone(),
                answer: None,
                reason: Some(agentdocker_core::CloseReason::Expired),
            }));
    }

    /// Every ending clears what its question held at once, a refused
    /// default answer included, and says its reason: an answer, the
    /// default, and a cancellation.
    #[tokio::test]
    async fn an_ending_clears_a_refused_default_and_says_its_reason() {
        let dir = TempDir::new().unwrap();
        let daemon = state(&dir);
        let asker = register(&daemon, "asker").await;
        let recipient = register(&daemon, "recipient").await;
        let post = |text: &str| Request::PostQuestion {
            from: asker.id.to_string(),
            to: recipient.id.to_string(),
            question: text.into(),
            presentation: None,
            timeout_secs: 600,
            form: colours(
                Some(1),
                StaleAction::AnswerDefault {
                    label: "Green".into(),
                },
            ),
        };
        let mut asked = Vec::new();
        for text in ["answered", "defaulted", "cancelled"] {
            let posted = daemon.handle(post(text)).await;
            let Response::Sent { message, .. } = posted else {
                panic!("{posted:?}")
            };
            asked.push(message);
        }
        let [answered, defaulted, cancelled] = &asked[..] else {
            unreachable!()
        };
        for question in [answered, cancelled] {
            lock(&daemon.state)
                .blocked_defaults
                .insert(question.clone());
        }
        let reply = daemon
            .handle(Request::Answer {
                from: Some(recipient.id.to_string()),
                message: answered.clone(),
                text: "Blue".into(),
                choices: Vec::new(),
                note: None,
                other: None,
            })
            .await;
        let Response::Sent { message: reply, .. } = reply else {
            panic!("{reply:?}")
        };
        let cancel = daemon
            .handle(Request::CancelQuestion {
                agent: asker.id.to_string(),
                message: cancelled.clone(),
            })
            .await;
        assert!(matches!(cancel, Response::Ok), "{cancel:?}");
        {
            let state = lock(&daemon.state);
            assert!(
                state.blocked_defaults.is_empty(),
                "cleared with each ending"
            );
            assert_eq!(state.questions.keys().collect::<Vec<_>>(), [defaulted]);
        }
        let asked_at = lock(&daemon.state).questions[defaulted].asked_at;
        lock(&daemon.state).expire_questions(asked_at + Duration::seconds(1));
        let endings: Vec<EventKind> = daemon
            .recent_events(100)
            .into_iter()
            .map(|event| event.kind)
            .filter(|kind| {
                matches!(
                    kind,
                    EventKind::QuestionClosed { .. } | EventKind::QuestionCancelled { .. }
                )
            })
            .collect();
        let Some(EventKind::QuestionClosed {
            answer: Some(default),
            ..
        }) = endings.last()
        else {
            panic!("{endings:?}")
        };
        assert_eq!(
            endings,
            [
                EventKind::QuestionClosed {
                    question: answered.clone(),
                    answer: Some(reply),
                    reason: Some(agentdocker_core::CloseReason::Answered),
                },
                EventKind::QuestionCancelled {
                    question: cancelled.clone(),
                    agent: asker.id.clone(),
                },
                EventKind::QuestionClosed {
                    question: defaulted.clone(),
                    answer: Some(default.clone()),
                    reason: Some(agentdocker_core::CloseReason::Default),
                },
            ]
        );
        assert!(lock(&daemon.state).questions.is_empty());
    }

    #[test]
    fn a_notification_title_says_what_kind_of_message_arrived() {
        assert_eq!(title("alpha", "question"), "alpha asks");
        assert_eq!(title("alpha", "stale"), "alpha: your context is stale");
        assert_eq!(title("alpha", "chat"), "alpha says");
    }

    #[test]
    fn message_text_prefers_the_conventional_field() {
        assert_eq!(message_text(&json!({ "text": "hello" })), "hello");
        assert_eq!(message_text(&json!({ "n": 1 })), r#"{"n":1}"#);
    }
}
