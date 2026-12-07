//! A session's standby at the end of its turns
//! ([`agentdocker_core::agent::Standby`]): armed on the record by the person
//! (or by a launch to stand by), waited in by the session's turn-end hook
//! through a held `standby` request, and ended by a message (`woke`), by
//! its bound, by the hook, or by the hook's connection closing.
//!
//! What a woken standby told the session is kept here, unacknowledged,
//! until the session's next call to the model says whether it read it:
//! a continuation of the turn acknowledges it, the person's next prompt
//! drops it to be told again. That and each standby's generation are in
//! memory only: a restarted daemon has neither, so a told message is told
//! again, never lost, and a hook that outlived the daemon asks again.

use super::*;
use agentdocker_core::HUMAN;
use agentdocker_core::agent::{Standby, StandbyEnd, StandbyEnded, StandingBy, standby_change};

/// How often a waiting standby looks at its agent's queue.
const POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// How much listening must be left when a wait runs out for the session
/// to go on to another wait: less is the listening's own end.
const LISTENING_LEFT: chrono::Duration = chrono::Duration::seconds(60);
/// How long a launch's arming waits for its session to register.
const LAUNCH_KEPT: chrono::Duration = chrono::Duration::minutes(10);

/// The standbys' memory-only state.
#[derive(Default)]
pub(super) struct Standbys {
    /// Each agent's latest standby: a newer one supersedes an older.
    generation: HashMap<AgentId, u64>,
    /// What a woken standby told, not yet known to be read.
    told: HashMap<AgentId, Vec<MessageId>>,
    /// Woken standbys whose continuation turn has not checked in yet.
    waking: HashMap<AgentId, PendingWake>,
    /// Senders of messages involved in a PTY wake (`agent -> (message -> from)`),
    /// retained across timeout so a late wake can notify them as read (`F4`).
    pub(super) pty_senders: HashMap<AgentId, HashMap<MessageId, String>>,
    /// Launches to stand by whose session has not registered yet.
    launches: Vec<Launch>,
}

struct PendingWake {
    at: DateTime<Utc>,
    /// `(message_id, sender)` queued when standby ended with `Woke`.
    messages: Vec<(MessageId, String)>,
}

struct Launch {
    pid: u32,
    born: DateTime<Utc>,
    bound_secs: u64,
    at: DateTime<Utc>,
}

/// Whether a session of `runtime` can stand by on this platform: its
/// turn-end hook may wait, and is installed here.
pub(super) fn stands_by(runtime: &str) -> bool {
    runtime == "antigravity"
        && agentdocker_core::runtime::spec(runtime)
            .is_some_and(agentdocker_host::runtimes::hooks_supported)
}

/// Ends a waiting standby whose request goes without an answer: the
/// connection closed (the person pressed Esc, or the hook was killed).
struct Waiting<'a> {
    daemon: &'a Daemon,
    agent: AgentId,
    generation: u64,
    answered: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if !self.answered {
            let mut state = lock(&self.daemon.state);
            state.end_standby(&self.agent, Some(self.generation), StandbyEnd::Closed);
        }
    }
}

impl State {
    /// Put `updated`, whose standby changed, on the record with `event`.
    fn standby_written(&mut self, what: &str, updated: AgentRecord, kind: EventKind) -> Response {
        let id = updated.id.clone();
        let _ = self.transition(
            what,
            Event::new(kind, Utc::now()),
            |store, event| store.agent_transition(&updated, event),
            |state| {
                if let Some(record) = state.registry.get_mut(&id) {
                    *record = updated.clone();
                }
            },
        );
        self.write_failure().unwrap_or(Response::Ok)
    }

    /// End `agent`'s standby in progress, if it is the one of
    /// `generation` (any, for `None`), and say why.
    pub(super) fn end_standby(
        &mut self,
        agent: &AgentId,
        generation: Option<u64>,
        reason: StandbyEnd,
    ) {
        if generation.is_some_and(|ours| self.standbys.generation.get(agent) != Some(&ours)) {
            return;
        }
        let Some(record) = self.registry.get(agent) else {
            return;
        };
        let Some(standby) = record
            .standby
            .as_ref()
            .filter(|standby| standby.standing_by.is_some())
        else {
            return;
        };
        let standby = standby.clone();
        let record = record.clone();
        *self.standbys.generation.entry(agent.clone()).or_default() += 1;
        self.standby_ended(record, standby, reason);
    }

    /// Write the end of `record`'s standby: none in progress, why and
    /// when it ended, and its listening kept only when a wait ran out
    /// with time left, for the next wait to take up.
    fn standby_ended(&mut self, record: AgentRecord, standby: Standby, reason: StandbyEnd) {
        let now = Utc::now();
        let agent = record.id.clone();
        let mut updated = record;
        updated.standby = Some(Standby {
            standing_by: None,
            listening_until: standby
                .listening_until
                .filter(|until| reason == StandbyEnd::Bound && *until > now + LISTENING_LEFT),
            ended: Some(StandbyEnded { at: now, reason }),
            ..standby
        });
        let _ = self.standby_written(
            "standby ended",
            updated,
            EventKind::AgentStandbyEnded { agent, reason },
        );
    }

    /// A turn of `agent`'s, a session armed to stand by, ended and no
    /// standby followed it ([`StandbyEnd::Stopped`]): the listening an
    /// earlier wait left is over, and the record says that it stopped and
    /// when, so that it reads as no longer listening. Nothing to say for a
    /// session that is not armed, and nothing twice.
    pub(super) fn standby_stopped(&mut self, agent: &AgentId) {
        let Some(record) = self.registry.get(agent) else {
            return;
        };
        if agentdocker_core::pty_channel::record_suppresses_standby(record, Utc::now()) {
            return;
        }
        let Some(standby) = record.standby.as_ref().filter(|standby| {
            standby.bound_secs > 0
                && record.status.is_live()
                && standby.standing_by.is_none()
                && (standby.listening_until.is_some()
                    || standby
                        .ended
                        .as_ref()
                        .is_none_or(|ended| ended.reason != StandbyEnd::Stopped))
        }) else {
            return;
        };
        let standby = standby.clone();
        let record = record.clone();
        self.standby_ended(record, standby, StandbyEnd::Stopped);
    }

    /// Arm, change or end a standby ([`standby_change`]).
    pub(super) fn standby_set(
        &mut self,
        reference: &str,
        target: &str,
        bound_secs: u64,
    ) -> Response {
        if let Some(error) = self.write_failure() {
            return error;
        }
        let actor = match self.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        let id = match self.resolve(target) {
            Ok(id) => id,
            Err(error) => return *error,
        };
        let Some(record) = self.registry.get(&id).cloned() else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        if bound_secs > agentdocker_core::agent::STANDBY_MAX_SECS {
            return Response::error(ErrorCode::Invalid, "a standby is at most 24 hours");
        }
        if bound_secs > 0 && !stands_by(&record.spec.runtime) {
            return Response::error(
                ErrorCode::Invalid,
                "only an Antigravity CLI session stands by at the end of its turns, and not on Windows",
            );
        }
        if bound_secs > 0 && !record.status.is_live() {
            return Response::error(ErrorCode::Conflict, "a standby is armed for a live session");
        }
        let standby = match standby_change(&record, &actor.id, actor.human, bound_secs, Utc::now())
        {
            Ok(standby) => standby,
            Err(why) => return Response::error(ErrorCode::Forbidden, why),
        };
        if bound_secs == 0 {
            self.standbys.waking.remove(&id);
            self.standbys.told.remove(&id);
        }
        let ending = bound_secs == 0
            && record
                .standby
                .as_ref()
                .is_some_and(|standby| standby.standing_by.is_some());
        if ending {
            self.end_standby(&id, None, StandbyEnd::Off);
        }
        let mut updated = self.registry.get(&id).cloned().expect("just found");
        let launched = standby.launched;
        updated.standby = Some(standby);
        match self.standby_written(
            "standby set",
            updated,
            EventKind::AgentStandbySet {
                agent: id.clone(),
                bound_secs,
                by: actor.id,
                launched,
            },
        ) {
            Response::Ok => Response::Agent {
                agent: self.registry.get(&id).cloned().expect("just written"),
            },
            failure => failure,
        }
    }

    /// The person's launch to stand by, kept until its session registers.
    pub(super) fn standby_launch(
        &mut self,
        reference: &str,
        pid: u32,
        born: DateTime<Utc>,
        bound_secs: u64,
    ) -> Response {
        let actor = match self.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if !actor.human {
            return Response::error(
                ErrorCode::Forbidden,
                "only the person launches a session to stand by",
            );
        }
        if bound_secs == 0 || bound_secs > agentdocker_core::agent::STANDBY_MAX_SECS {
            return Response::error(
                ErrorCode::Invalid,
                "a standby is between one second and 24 hours",
            );
        }
        if !stands_by("antigravity") {
            return Response::error(
                ErrorCode::Unavailable,
                "a session stands by only where the Antigravity CLI's hooks are installed, which is not Windows",
            );
        }
        let now = Utc::now();
        let launches = &mut self.standbys.launches;
        launches.retain(|launch| now - launch.at < LAUNCH_KEPT && launch.pid != pid);
        launches.push(Launch {
            pid,
            born,
            bound_secs,
            at: now,
        });
        Response::Ok
    }

    /// Arm a session a launch to stand by started, once it registers: the
    /// one whose process is the launch's, by pid and birth.
    pub(super) fn arm_launched(&mut self, registered: &AgentRecord) {
        let (Some(pid), Some(born)) = (registered.pid, registered.process_started_at) else {
            return;
        };
        let Some(at) = self
            .standbys
            .launches
            .iter()
            .position(|launch| launch.pid == pid && launch.born == born)
        else {
            return;
        };
        let launch = self.standbys.launches.remove(at);
        if registered
            .standby
            .as_ref()
            .is_some_and(|standby| standby.launched)
        {
            return;
        }
        let mut updated = registered.clone();
        updated.standby = Some(Standby {
            bound_secs: launch.bound_secs,
            set_by: HUMAN.to_owned(),
            launched: true,
            standing_by: None,
            listening_until: None,
            ended: None,
        });
        let _ = self.standby_written(
            "standby armed at launch",
            updated,
            EventKind::AgentStandbySet {
                agent: registered.id.clone(),
                bound_secs: launch.bound_secs,
                by: HUMAN.to_owned(),
                launched: true,
            },
        );
    }

    /// A standby the daemon's own launch armed (a card's start), set on the
    /// record as launched.
    pub(super) fn arm_own_launch(&mut self, agent: &AgentId, bound_secs: u64) {
        let Some(record) = self.registry.get(agent).cloned() else {
            return;
        };
        if record
            .standby
            .as_ref()
            .is_some_and(|standby| standby.launched)
        {
            return;
        }
        let mut updated = record;
        updated.standby = Some(Standby {
            bound_secs,
            set_by: agentdocker_core::conversation::DAEMON.to_owned(),
            launched: true,
            standing_by: None,
            listening_until: None,
            ended: None,
        });
        let _ = self.standby_written(
            "standby armed at launch",
            updated,
            EventKind::AgentStandbySet {
                agent: agent.clone(),
                bound_secs,
                by: agentdocker_core::conversation::DAEMON.to_owned(),
                launched: true,
            },
        );
    }

    /// The conversation `reference`'s provider is in now
    /// ([`AgentRecord::conversation`]), kept when it moved from the one
    /// the record knew.
    pub(super) fn report_conversation(&mut self, reference: &str, conversation: &str) -> Response {
        if !agentdocker_core::identity::plain_session_id(conversation) {
            return Response::error(ErrorCode::Invalid, "a conversation is a plain session id");
        }
        if let Some(error) = self.write_failure() {
            return error;
        }
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(error) => return *error,
        };
        let Some(record) = self.registry.get(&id).cloned() else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        if !record.status.is_live() {
            return Response::error(
                ErrorCode::Conflict,
                "a conversation is reported for a live session",
            );
        }
        let known = record
            .conversation
            .clone()
            .or_else(|| record.spec.labels.get("session_id").cloned());
        if known.as_deref() == Some(conversation) {
            return Response::Ok;
        }
        let mut updated = record;
        updated.conversation = Some(conversation.to_owned());
        self.standby_written(
            "conversation moved",
            updated,
            EventKind::AgentConversationMoved {
                agent: id,
                conversation: conversation.to_owned(),
            },
        )
    }

    /// What a woken standby told `agent`, kept until its next call to the
    /// model.
    pub(super) fn standby_told(&mut self, reference: &str, messages: Vec<MessageId>) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(error) => return *error,
        };
        if messages.is_empty() {
            self.standbys.told.remove(&id);
        } else {
            self.standbys.told.insert(id, messages);
        }
        Response::Ok
    }

    /// The messages a woken standby told `agent`, taken: to acknowledge
    /// on a continuation, or to drop at the person's prompt.
    pub(super) fn take_told(
        &mut self,
        reference: &str,
    ) -> Result<(AgentId, Vec<MessageId>), Box<Response>> {
        let id = self.resolve(reference)?;
        let told = self.standbys.told.remove(&id).unwrap_or_default();
        Ok((id, told))
    }

    /// A call to the model began for `reference`: a continuation of a
    /// turn a standby kept going acknowledges what it told; the person's
    /// prompt drops it, to be told again there.
    pub(super) fn standby_turn(&mut self, reference: &str, continuation: bool) -> Response {
        let (id, told) = match self.take_told(reference) {
            Ok(taken) => taken,
            Err(response) => return *response,
        };
        self.standbys.waking.remove(&id);
        if !continuation || told.is_empty() {
            return Response::Ok;
        }
        let agent = id.to_string();
        if let Err(error) = self.legacy_ack_allowed(&agent, &told) {
            return *error;
        }
        let response = self.ack_inbox(&agent, &told);
        if matches!(response, Response::Ok) {
            self.forget_delivered(&id, &told);
        }
        response
    }

    /// Whether a message waits for `agent` that a standby can hand over:
    /// a non-`stale` message queued, and no provider limit holding the queue.
    /// Routine `stale` notices wait for the next real message or prompt
    /// rather than ending standby and spending a model turn.
    fn standby_has_mail(&self, agent: &AgentId) -> bool {
        let Some(record) = self.registry.get(agent) else {
            return false;
        };
        agentdocker_core::provider_block(record, self.registry.all()).is_none()
            && self
                .inboxes
                .get(agent)
                .is_some_and(|queue| queue.iter().any(|m| m.kind != "stale"))
    }

    /// Remember the non-`stale` messages queued when `agent`'s standby ended
    /// with `Woke`, so that if no turn follows the wake its record is marked
    /// stopped and each sender is told their message was not read.
    fn note_standby_woke(&mut self, agent: &AgentId, at: DateTime<Utc>) {
        let queued: Vec<(MessageId, String)> = self
            .inboxes
            .get(agent)
            .into_iter()
            .flatten()
            .filter(|m| m.kind != "stale")
            .map(|m| (m.id.clone(), m.from.clone()))
            .collect();
        if queued.is_empty() {
            return;
        }
        let entry = self
            .standbys
            .waking
            .entry(agent.clone())
            .or_insert_with(|| PendingWake {
                at,
                messages: Vec::new(),
            });
        entry.at = at;
        for item in queued {
            if !entry.messages.iter().any(|(id, _)| id == &item.0) {
                entry.messages.push(item);
            }
        }
    }

    /// Drop acknowledged messages from any pending standby wake for `agent`.
    pub(super) fn note_waking_messages_read(&mut self, agent: &AgentId, read: &[MessageId]) {
        let remove = if let Some(wake) = self.standbys.waking.get_mut(agent) {
            wake.messages.retain(|(id, _)| !read.contains(id));
            wake.messages.is_empty()
        } else {
            false
        };
        if remove {
            self.standbys.waking.remove(agent);
        }
    }

    /// Settle a woken standby of `agent`'s that no turn followed: mark the
    /// session stopped (`Standby ended: not listening`) and notify each live
    /// sender whose waking message is still unread in `agent`'s queue.
    pub(super) fn settle_unanswered_wake(&mut self, agent: &AgentId) {
        let Some(wake) = self.standbys.waking.remove(agent) else {
            return;
        };
        self.standbys.told.remove(agent);
        self.standby_stopped(agent);
        let now = Utc::now();
        if self
            .registry
            .get(agent)
            .and_then(|r| r.reported_activity.as_ref())
            .is_some_and(|obs| obs.activity == agentdocker_core::ReportedActivity::Working)
        {
            let _ = self.record_activity(
                agent,
                agentdocker_core::ActivityObservation {
                    activity: agentdocker_core::ReportedActivity::Idle,
                    observed_at: now,
                    reason: None,
                    detail: None,
                    source: None,
                    evidence: None,
                    tool: None,
                    turn_end: None,
                },
                now,
            );
        }
        let Some(record) = self.registry.get(agent).cloned() else {
            return;
        };
        let still_queued: HashSet<MessageId> = self
            .inboxes
            .get(agent)
            .into_iter()
            .flatten()
            .map(|m| m.id.clone())
            .collect();
        let mut by_sender: BTreeMap<String, Vec<MessageId>> = BTreeMap::new();
        for (msg_id, from) in wake.messages {
            if still_queued.contains(&msg_id)
                && from != agentdocker_core::conversation::DAEMON
                && from != agent.as_str()
            {
                let list = by_sender.entry(from).or_default();
                if !list.contains(&msg_id) {
                    list.push(msg_id);
                }
            }
        }
        for (from, unread) in by_sender {
            let sender_id = match self.registry.resolve(&from) {
                Ok(id) => id,
                Err(RegistryError::NotFound(_)) if from == HUMAN => {
                    let mut human = AgentRecord::new(
                        AgentSpec {
                            name: HUMAN.to_owned(),
                            runtime: agentdocker_core::HUMAN_RUNTIME.to_owned(),
                            ..AgentSpec::default()
                        },
                        false,
                        now,
                    );
                    human.status = AgentStatus::Running;
                    human.started_at = Some(now);
                    match self.insert_record(human) {
                        Response::Agent { agent } => agent.id,
                        _ => continue,
                    }
                }
                Err(_) => continue,
            };
            if self
                .registry
                .get(&sender_id)
                .is_none_or(|sender| !sender.status.is_live())
            {
                continue;
            }
            let reply_to = unread.first().cloned();
            let listed = unread
                .iter()
                .map(MessageId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let text = format!(
                "{}'s standby woke for your message ({listed}), but no turn ran and it is not listening: your message was not read and remains queued.",
                record.spec.name
            );
            let payload = serde_json::json!({
                "text": text,
                "agent": record.id,
                "name": record.spec.name,
                "unread_messages": unread,
                "reason": "standby_wake_unread",
            });
            let _ = self.send(
                agentdocker_core::conversation::DAEMON.to_owned(),
                Destination::Agent(sender_id),
                "notice".to_owned(),
                payload,
                reply_to,
            );
        }
    }

    /// Settle any woken standby whose continuation turn never checked in
    /// within [`agentdocker_core::agent::STANDBY_WAKE_SETTLES`].
    pub(super) fn sweep_unanswered_wakes(&mut self, now: DateTime<Utc>) {
        use agentdocker_core::agent::{STANDBY_END_SETTLES, STANDBY_WAKE_SETTLES};
        let mut due = Vec::new();
        let mut clear = Vec::new();
        for (agent, wake) in &self.standbys.waking {
            if now - wake.at < STANDBY_WAKE_SETTLES {
                continue;
            }
            let Some(record) = self.registry.get(agent) else {
                clear.push(agent.clone());
                continue;
            };
            if !record.status.is_live()
                || record
                    .standby
                    .as_ref()
                    .is_some_and(|standby| standby.standing_by.is_some())
            {
                clear.push(agent.clone());
                continue;
            }
            let hook_ran_since = record
                .adapter_contacts
                .get(&agentdocker_core::AdapterKind::Hooks)
                .is_some_and(|contact| contact.observed_at > wake.at + STANDBY_END_SETTLES);
            if hook_ran_since {
                clear.push(agent.clone());
            } else {
                due.push(agent.clone());
            }
        }
        for agent in clear {
            self.standbys.waking.remove(&agent);
        }
        for agent in due {
            self.settle_unanswered_wake(&agent);
        }
        let pty_due: Vec<(AgentId, DateTime<Utc>, agentdocker_core::PtyChannelSurface)> = self
            .registry
            .all()
            .filter_map(|record| {
                let born = record.process_started_at?;
                let pty = record.pty_channel.as_ref()?;
                let in_flight = pty.wake_in_flight.as_ref()?;
                (record.status.is_live()
                    && pty.for_generation(Some(born))
                    && now - in_flight.injected_at >= STANDBY_WAKE_SETTLES)
                    .then_some((record.id.clone(), born, pty.surface))
            })
            .collect();
        for (agent, born, surface) in pty_due {
            let _ = self.apply_pty_channel_report(
                &agent,
                born,
                now,
                agentdocker_core::PtyChannelReport::WakeTimedOut {
                    surface,
                    cleared_to_idle: false,
                },
                now,
            );
        }
    }

    pub(super) fn remember_pty_wake_senders(&mut self, agent: &AgentId, messages: &[MessageId]) {
        if messages.is_empty() {
            return;
        }
        let queued: HashMap<MessageId, String> = self
            .inboxes
            .get(agent)
            .into_iter()
            .flatten()
            .filter(|m| messages.contains(&m.id))
            .map(|m| (m.id.clone(), m.from.clone()))
            .collect();
        if !queued.is_empty() {
            self.standbys
                .pty_senders
                .entry(agent.clone())
                .or_default()
                .extend(queued);
        }
    }

    pub(super) fn notify_pty_wake_unread(
        &mut self,
        agent: &AgentId,
        woken_messages: &[MessageId],
        now: DateTime<Utc>,
    ) {
        let Some(record) = self.registry.get(agent).cloned() else {
            return;
        };
        let Some(known_senders) = self.standbys.pty_senders.get(agent).cloned() else {
            return;
        };
        let still_queued: HashSet<MessageId> = self
            .inboxes
            .get(agent)
            .into_iter()
            .flatten()
            .map(|m| m.id.clone())
            .collect();
        let mut by_sender: BTreeMap<String, Vec<MessageId>> = BTreeMap::new();
        for msg_id in woken_messages {
            if still_queued.contains(msg_id)
                && let Some(from) = known_senders.get(msg_id)
                && from != agentdocker_core::conversation::DAEMON
                && from != agent.as_str()
            {
                let list = by_sender.entry(from.clone()).or_default();
                if !list.contains(msg_id) {
                    list.push(msg_id.clone());
                }
            }
        }
        self.dispatch_pty_wake_notices(&record, by_sender, now, false);
    }

    pub(super) fn notify_pty_wake_read_late(
        &mut self,
        agent: &AgentId,
        read_messages: &[MessageId],
        now: DateTime<Utc>,
    ) {
        let Some(record) = self.registry.get(agent).cloned() else {
            return;
        };
        let mut by_sender: BTreeMap<String, Vec<MessageId>> = BTreeMap::new();
        if let Some(known_senders) = self.standbys.pty_senders.get_mut(agent) {
            for msg_id in read_messages {
                if let Some(from) = known_senders.remove(msg_id)
                    && from != agentdocker_core::conversation::DAEMON
                    && from != agent.as_str()
                {
                    let list = by_sender.entry(from).or_default();
                    if !list.contains(msg_id) {
                        list.push(msg_id.clone());
                    }
                }
            }
            if known_senders.is_empty() {
                self.standbys.pty_senders.remove(agent);
            }
        }
        self.dispatch_pty_wake_notices(&record, by_sender, now, true);
    }

    fn dispatch_pty_wake_notices(
        &mut self,
        record: &AgentRecord,
        by_sender: BTreeMap<String, Vec<MessageId>>,
        now: DateTime<Utc>,
        read_late: bool,
    ) {
        for (from, ids) in by_sender {
            let sender_id = match self.registry.resolve(&from) {
                Ok(id) => id,
                Err(RegistryError::NotFound(_)) if from == HUMAN => {
                    let mut human = AgentRecord::new(
                        AgentSpec {
                            name: HUMAN.to_owned(),
                            runtime: agentdocker_core::HUMAN_RUNTIME.to_owned(),
                            ..AgentSpec::default()
                        },
                        false,
                        now,
                    );
                    human.status = AgentStatus::Running;
                    human.started_at = Some(now);
                    match self.insert_record(human) {
                        Response::Agent { agent } => agent.id,
                        _ => continue,
                    }
                }
                Err(_) => continue,
            };
            if self
                .registry
                .get(&sender_id)
                .is_none_or(|sender| !sender.status.is_live())
            {
                continue;
            }
            let reply_to = ids.first().cloned();
            let listed = ids
                .iter()
                .map(MessageId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let payload = if read_late {
                let text = format!(
                    "{}'s delayed terminal wake ran and your message ({listed}) has now been read.",
                    record.spec.name
                );
                serde_json::json!({
                    "text": text,
                    "agent": record.id,
                    "name": record.spec.name,
                    "read_messages": ids,
                    "reason": "pty_wake_read_late",
                })
            } else {
                let text = format!(
                    "{}'s terminal channel tried to wake it for your message ({listed}), but no turn started: delivery paused and your message was not read and remains queued.",
                    record.spec.name
                );
                serde_json::json!({
                    "text": text,
                    "agent": record.id,
                    "name": record.spec.name,
                    "unread_messages": ids,
                    "reason": "pty_wake_unread",
                })
            };
            let _ = self.send(
                agentdocker_core::conversation::DAEMON.to_owned(),
                Destination::Agent(sender_id),
                "notice".to_owned(),
                payload,
                reply_to,
            );
        }
    }
}

impl Daemon {
    /// A turn-end hook stands by for `reference` until `until`: held until
    /// a message waits (`woke`), the bound passes, the standby is turned off
    /// or superseded, or the connection closes.
    pub(super) async fn standby(
        self: &Arc<Self>,
        reference: &str,
        until: DateTime<Utc>,
        pid: u32,
        born: DateTime<Utc>,
    ) -> Response {
        let (id, generation) = {
            let mut state = lock(&self.state);
            if let Some(error) = state.write_failure() {
                return error;
            }
            let id = match state.resolve(reference) {
                Ok(id) => id,
                Err(error) => return *error,
            };
            let Some(record) = state.registry.get(&id).cloned() else {
                return Response::error(ErrorCode::NotFound, "agent vanished");
            };
            let armed = record
                .standby
                .as_ref()
                .filter(|standby| standby.bound_secs > 0)
                .cloned();
            let Some(standby) = armed.filter(|_| record.status.is_live()) else {
                return Response::Standby {
                    ended: StandbyEnd::Off,
                    listening_until: None,
                };
            };
            let now = Utc::now();
            if agentdocker_core::pty_channel::record_suppresses_standby(&record, now) {
                return Response::Standby {
                    ended: StandbyEnd::Off,
                    listening_until: None,
                };
            }
            // The listening this wait belongs to: the one a wait before it
            // carried to it, or a new one of the standby's bound.
            let listening = standby
                .listening_at(now)
                .unwrap_or(now + chrono::Duration::seconds(standby.bound_secs as i64));
            let until = until.min(listening);
            // A message already waiting needs no wait.
            if state.standby_has_mail(&id) {
                state.note_standby_woke(&id, now);
                // The session leaves its standby to work: what a wait
                // before this one left on its record no longer holds.
                if standby.listening_until.is_some()
                    || standby
                        .ended
                        .as_ref()
                        .is_some_and(|ended| ended.reason != StandbyEnd::Woke)
                {
                    state.standby_ended(record, standby, StandbyEnd::Woke);
                }
                return Response::Standby {
                    ended: StandbyEnd::Woke,
                    listening_until: None,
                };
            }
            state.standbys.waking.remove(&id);
            if standby.standing_by.is_some() {
                state.end_standby(&id, None, StandbyEnd::Superseded);
            }
            let generation = {
                let next = state.standbys.generation.entry(id.clone()).or_default();
                *next += 1;
                *next
            };
            let mut updated = record;
            updated.standby = Some(Standby {
                standing_by: Some(StandingBy {
                    since: now,
                    until,
                    pid,
                    born,
                }),
                listening_until: Some(listening),
                ended: None,
                ..standby
            });
            if let failure @ Response::Error { .. } = state.standby_written(
                "standing by",
                updated,
                EventKind::AgentStandingBy {
                    agent: id.clone(),
                    until,
                },
            ) {
                return failure;
            }
            (id, generation)
        };
        // Standing by is written; from here this request only waits, and
        // a reload's offer must not wait with it. What it writes after this
        // (its end) is fenced as a tick writer's is, and a successor clears
        // a standby in progress when it loads: the hook asks it again.
        self.done_writing();
        let mut waiting = Waiting {
            daemon: self,
            agent: id.clone(),
            generation,
            answered: false,
        };
        loop {
            tokio::time::sleep(POLL).await;
            let mut state = lock(&self.state);
            if state.standbys.generation.get(&id) != Some(&generation) {
                waiting.answered = true;
                return Response::Standby {
                    ended: StandbyEnd::Superseded,
                    listening_until: None,
                };
            }
            let record = state.registry.get(&id).cloned();
            let current = record.as_ref().and_then(|record| {
                record
                    .standby
                    .as_ref()
                    .filter(|standby| record.status.is_live() && standby.bound_secs > 0)
                    .and_then(|standby| standby.standing_by.clone())
            });
            let now = Utc::now();
            let ended = match current {
                None => StandbyEnd::Off,
                Some(_)
                    if record.as_ref().is_some_and(|r| {
                        agentdocker_core::pty_channel::record_suppresses_standby(r, now)
                    }) =>
                {
                    StandbyEnd::Off
                }
                Some(_) if state.standby_has_mail(&id) => StandbyEnd::Woke,
                Some(standing) if standing.until <= now => StandbyEnd::Bound,
                Some(_) => continue,
            };
            if ended == StandbyEnd::Woke {
                state.note_standby_woke(&id, now);
            }
            state.end_standby(&id, Some(generation), ended);
            waiting.answered = true;
            // What the end left of the listening is what the hook goes on.
            let listening_until = state
                .registry
                .get(&id)
                .and_then(|record| record.standby.as_ref())
                .and_then(|standby| standby.listening_until);
            return Response::Standby {
                ended,
                listening_until,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn open(dir: &TempDir) -> Arc<Daemon> {
        let home = dir.path().to_path_buf();
        Arc::new(Daemon::open(home.clone(), home.join("sock")).unwrap())
    }

    /// An Antigravity CLI session of this process, which a standby is
    /// for.
    async fn lead(daemon: &Arc<Daemon>) -> AgentRecord {
        let mut spec = AgentSpec {
            name: "lead".into(),
            runtime: "antigravity".into(),
            workdir: Some(std::env::temp_dir()),
            ..AgentSpec::default()
        };
        spec.labels
            .insert("session_id".into(), "conversation-1".into());
        match daemon
            .handle(Request::Register {
                spec,
                pid: Some(std::process::id()),
                session: None,
            })
            .await
        {
            Response::Agent { agent } => agent,
            other => panic!("{other:?}"),
        }
    }

    /// Another agent, with no process: a sender, and a runtime that has no
    /// standby.
    async fn other(daemon: &Arc<Daemon>) -> AgentRecord {
        let spec = AgentSpec {
            name: "other".into(),
            runtime: "claude-code".into(),
            workdir: Some(std::env::temp_dir()),
            ..AgentSpec::default()
        };
        match daemon
            .handle(Request::Register {
                spec,
                pid: None,
                session: None,
            })
            .await
        {
            Response::Agent { agent } => agent,
            other => panic!("{other:?}"),
        }
    }

    fn set(by: &str, target: &AgentRecord, bound_secs: u64) -> Request {
        Request::StandbySet {
            agent: by.to_owned(),
            target: target.id.to_string(),
            bound_secs,
        }
    }

    fn code(response: Response) -> ErrorCode {
        match response {
            Response::Error { code, .. } => code,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn record(daemon: &Arc<Daemon>, id: &AgentId) -> AgentRecord {
        lock(&daemon.state).registry.get(id).cloned().unwrap()
    }

    fn ended(daemon: &Arc<Daemon>) -> Vec<StandbyEnd> {
        daemon
            .recent_events(200)
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::AgentStandbyEnded { reason, .. } => Some(*reason),
                _ => None,
            })
            .collect()
    }

    async fn send(daemon: &Arc<Daemon>, from: &AgentRecord, to: &AgentRecord, text: &str) {
        let sent = daemon
            .handle(Request::Send {
                from: from.id.to_string(),
                to: to.id.to_string(),
                kind: "chat".into(),
                payload: json!({ "text": text }),
                reply_to: None,
                links: Vec::new(),
                idempotency_key: None,
            })
            .await;
        assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    }

    fn queued(daemon: &Arc<Daemon>, id: &AgentId) -> Vec<MessageId> {
        lock(&daemon.state)
            .inboxes
            .get(id)
            .map(|queue| queue.iter().map(|message| message.id.clone()).collect())
            .unwrap_or_default()
    }

    /// A standby held for `agent` until `secs` from now, as this process.
    fn hold(
        daemon: &Arc<Daemon>,
        agent: &AgentRecord,
        secs: i64,
    ) -> tokio::task::JoinHandle<Response> {
        let daemon = daemon.clone();
        let pid = std::process::id();
        let request = Request::Standby {
            agent: agent.id.to_string(),
            until: Utc::now() + chrono::Duration::seconds(secs),
            pid,
            born: agentdocker_host::procinfo::start_time(pid).unwrap(),
        };
        tokio::spawn(async move { daemon.handle(request).await })
    }

    /// What a held standby answered, within ten seconds.
    async fn answered(held: tokio::task::JoinHandle<Response>) -> Response {
        tokio::time::timeout(std::time::Duration::from_secs(10), held)
            .await
            .expect("a standby is answered")
            .unwrap()
    }

    async fn standing(daemon: &Arc<Daemon>, id: &AgentId) -> bool {
        for _ in 0..40 {
            let by = record(daemon, id)
                .standby
                .and_then(|standby| standby.standing_by)
                .is_some();
            if by {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        false
    }

    /// The person arms any Antigravity session's standby; an agent only
    /// shortens or ends its own; another agent sets none; a runtime whose
    /// turn end cannot wait has none, and a bound has a ceiling.
    #[tokio::test]
    async fn the_person_arms_a_standby_and_an_agent_only_shortens_or_ends_its_own() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        let other = other(&daemon).await;
        let Response::Agent { agent } = daemon.handle(set(HUMAN, &lead, 600)).await else {
            panic!("the person arms it");
        };
        let standby = agent.standby.unwrap();
        assert_eq!(
            (
                standby.bound_secs,
                standby.set_by.as_str(),
                standby.launched
            ),
            (600, HUMAN, false)
        );
        let me = lead.id.to_string();
        assert!(
            matches!(
                daemon.handle(set(&me, &lead, 300)).await,
                Response::Agent { .. }
            ),
            "shorter"
        );
        assert_eq!(
            code(daemon.handle(set(&me, &lead, 900)).await),
            ErrorCode::Forbidden,
            "longer, not launched"
        );
        assert_eq!(
            code(daemon.handle(set(other.id.as_str(), &lead, 0)).await),
            ErrorCode::Forbidden,
            "another's"
        );
        assert!(
            matches!(
                daemon.handle(set(&me, &lead, 0)).await,
                Response::Agent { .. }
            ),
            "its own off"
        );
        assert_eq!(
            code(daemon.handle(set(&me, &lead, 60)).await),
            ErrorCode::Forbidden,
            "not again by itself"
        );
        assert_eq!(
            code(daemon.handle(set(HUMAN, &other, 600)).await),
            ErrorCode::Invalid,
            "no standby there"
        );
        let ceiling = agentdocker_core::agent::STANDBY_MAX_SECS + 1;
        assert_eq!(
            code(daemon.handle(set(HUMAN, &lead, ceiling)).await),
            ErrorCode::Invalid
        );
        let set_events = daemon
            .recent_events(200)
            .iter()
            .filter(|event| matches!(event.kind, EventKind::AgentStandbySet { .. }))
            .count();
        assert_eq!(set_events, 3, "one event for each change made");
    }

    /// A launch to stand by arms the session that registers from its
    /// process, as launched, which may then arm itself again; only the
    /// person launches one.
    #[tokio::test]
    async fn a_launch_to_stand_by_arms_the_session_that_registers_from_its_process() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let other = other(&daemon).await;
        let pid = std::process::id();
        let born = agentdocker_host::procinfo::start_time(pid).unwrap();
        let launch = |agent: &str| Request::StandbyLaunch {
            agent: agent.to_owned(),
            pid,
            born,
            bound_secs: 900,
        };
        assert_eq!(
            code(daemon.handle(launch(other.id.as_str())).await),
            ErrorCode::Forbidden
        );
        assert!(matches!(daemon.handle(launch(HUMAN)).await, Response::Ok));
        let lead = lead(&daemon).await;
        let standby = record(&daemon, &lead.id).standby.unwrap();
        assert_eq!((standby.bound_secs, standby.launched), (900, true));
        let me = lead.id.to_string();
        assert!(matches!(
            daemon.handle(set(&me, &lead, 0)).await,
            Response::Agent { .. }
        ));
        assert!(
            matches!(
                daemon.handle(set(&me, &lead, 1200)).await,
                Response::Agent { .. }
            ),
            "a launched session arms itself again"
        );
    }

    /// A standby is answered `woke` when a message comes, `bound` when its
    /// time runs out, `off` when none is armed; standing by is on the
    /// record, and read as such, only while it lasts.
    #[tokio::test]
    async fn a_standby_wakes_for_a_message_and_ends_at_its_bound() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        let other = other(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 600)).await;
        let waiting = hold(&daemon, &lead, 60);
        assert!(standing(&daemon, &lead.id).await);
        assert_eq!(
            agentdocker_core::InputReadiness::for_agent(&record(&daemon, &lead.id), Utc::now()),
            agentdocker_core::InputReadiness::StandingBy
        );
        send(&daemon, &other, &lead, "a review is ready").await;
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                answer,
                Response::Standby {
                    ended: StandbyEnd::Woke,
                    ..
                }
            ),
            "{answer:?}"
        );
        assert!(
            record(&daemon, &lead.id)
                .standby
                .unwrap()
                .standing_by
                .is_none()
        );
        assert_eq!(
            queued(&daemon, &lead.id).len(),
            1,
            "the standby only looked"
        );
        // A message already waiting needs no wait.
        let at_once = answered(hold(&daemon, &lead, 60)).await;
        assert!(matches!(
            at_once,
            Response::Standby {
                ended: StandbyEnd::Woke,
                ..
            }
        ));
        let messages = queued(&daemon, &lead.id);
        daemon
            .handle(Request::AckInbox {
                agent: lead.id.to_string(),
                messages,
            })
            .await;
        let bounded = answered(hold(&daemon, &lead, 1)).await;
        assert!(
            matches!(
                bounded,
                Response::Standby {
                    ended: StandbyEnd::Bound,
                    ..
                }
            ),
            "{bounded:?}"
        );
        daemon.handle(set(HUMAN, &lead, 0)).await;
        let unarmed = answered(hold(&daemon, &lead, 60)).await;
        assert!(matches!(
            unarmed,
            Response::Standby {
                ended: StandbyEnd::Off,
                ..
            }
        ));
        assert_eq!(ended(&daemon), [StandbyEnd::Woke, StandbyEnd::Bound]);
    }

    /// A listening longer than one wait is carried from wait to wait: a
    /// wait that runs out with time left says until when the session goes
    /// on, the record keeps that and reads as listening in between, and
    /// the next wait belongs to the same listening instead of starting a
    /// new one. A wait that runs out with almost nothing left is the
    /// listening's own end: the record says it ended and when, and reads
    /// as no longer listening.
    #[tokio::test]
    async fn a_listening_is_carried_across_waits_until_its_own_end() {
        use agentdocker_core::agent::{StandbyClock, standby_clock};
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 3600)).await;
        let first = answered(hold(&daemon, &lead, 1)).await;
        let Response::Standby {
            ended: StandbyEnd::Bound,
            listening_until: Some(listening),
        } = first
        else {
            panic!("{first:?}");
        };
        let kept = record(&daemon, &lead.id);
        let standby = kept.standby.clone().unwrap();
        assert_eq!(standby.listening_until, Some(listening));
        assert_eq!(
            standby.ended.map(|ended| ended.reason),
            Some(StandbyEnd::Bound)
        );
        assert!(
            matches!(
                standby_clock(&kept, Utc::now()),
                Some(StandbyClock::Listening { until }) if until == listening
            ),
            "between two waits of one listening it reads as listening"
        );
        let second = answered(hold(&daemon, &lead, 1)).await;
        assert!(
            matches!(
                second,
                Response::Standby {
                    ended: StandbyEnd::Bound,
                    listening_until: Some(until),
                } if until == listening
            ),
            "the same listening, not a new one: {second:?}"
        );
        // Armed again for less than a wait can leave over: its first wait
        // is its last.
        daemon.handle(set(HUMAN, &lead, 30)).await;
        let last = answered(hold(&daemon, &lead, 1)).await;
        assert!(
            matches!(
                last,
                Response::Standby {
                    ended: StandbyEnd::Bound,
                    listening_until: None,
                }
            ),
            "{last:?}"
        );
        let over = record(&daemon, &lead.id);
        assert!(over.standby.as_ref().unwrap().listening_until.is_none());
        let now = Utc::now();
        assert!(
            matches!(
                standby_clock(&over, now),
                Some(StandbyClock::Ended {
                    reason: StandbyEnd::Bound,
                    ..
                })
            ),
            "{:?}",
            over.standby
        );
        assert_eq!(
            agentdocker_core::readiness::decide(&over, now, None).state,
            agentdocker_core::readiness::State::StandbyEnded
        );
        // A message that is already there when the next turn ends takes
        // the session back to work: nothing of the ended standby is left.
        let other = other(&daemon).await;
        send(&daemon, &other, &lead, "ready for you").await;
        answered(hold(&daemon, &lead, 1)).await;
        assert_eq!(standby_clock(&record(&daemon, &lead.id), Utc::now()), None);
    }

    /// Arming again while a wait is in progress keeps the session
    /// listening for the bound now set: the record reads it at once, and
    /// the wait that then runs out is answered with that listening, for
    /// the hook to carry on.
    #[tokio::test]
    async fn arming_again_during_a_wait_keeps_listening_for_the_new_bound() {
        use agentdocker_core::agent::{StandbyClock, standby_clock};
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 600)).await;
        let held = hold(&daemon, &lead, 2);
        assert!(standing(&daemon, &lead.id).await);
        let hours = chrono::Duration::hours;
        let before = Utc::now();
        daemon.handle(set(HUMAN, &lead, 8 * 3600)).await;
        let after = Utc::now();
        let armed = record(&daemon, &lead.id);
        assert!(
            matches!(
                standby_clock(&armed, after),
                Some(StandbyClock::Listening { until })
                    if until >= before + hours(8) && until <= after + hours(8)
            ),
            "{:?}",
            armed.standby
        );
        let answer = answered(held).await;
        let Response::Standby {
            ended: StandbyEnd::Bound,
            listening_until: Some(until),
        } = answer
        else {
            panic!("the wait ran out with nothing to carry on: {answer:?}");
        };
        assert!(until >= before + hours(8) && until <= after + hours(8));
        // Armed for less while it waits: the wait ends with the listening.
        let held = hold(&daemon, &lead, 60);
        assert!(standing(&daemon, &lead.id).await);
        daemon.handle(set(HUMAN, &lead, 1)).await;
        let short = answered(held).await;
        assert!(
            matches!(
                short,
                Response::Standby {
                    ended: StandbyEnd::Bound,
                    listening_until: None,
                }
            ),
            "{short:?}"
        );
    }

    /// A turn of an armed session that ends with no standby after it (the
    /// turn that was to carry a listening on did not finish) is told by
    /// its hook: the listening is over, the record says it stopped and
    /// reads as no longer listening, once; and the next turn's wait
    /// begins a listening of its own. A session that is not armed has
    /// nothing to say.
    #[tokio::test]
    async fn a_turn_that_ends_with_no_standby_after_it_reads_as_not_listening() {
        use agentdocker_core::agent::{StandbyClock, standby_clock};
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 3600)).await;
        let first = answered(hold(&daemon, &lead, 1)).await;
        let Response::Standby {
            ended: StandbyEnd::Bound,
            listening_until: Some(listening),
        } = first
        else {
            panic!("{first:?}");
        };
        let stop = || Request::StandbyEnd {
            agent: lead.id.to_string(),
            reason: StandbyEnd::Stopped,
        };
        assert!(matches!(daemon.handle(stop()).await, Response::Ok));
        let stopped = record(&daemon, &lead.id);
        let standby = stopped.standby.clone().unwrap();
        assert_eq!(standby.listening_until, None);
        assert_eq!(
            standby.ended.map(|ended| ended.reason),
            Some(StandbyEnd::Stopped)
        );
        let now = Utc::now();
        assert!(
            matches!(
                standby_clock(&stopped, now),
                Some(StandbyClock::Ended {
                    reason: StandbyEnd::Stopped,
                    ..
                })
            ),
            "{:?}",
            stopped.standby
        );
        assert_eq!(
            agentdocker_core::readiness::decide(&stopped, now, None).state,
            agentdocker_core::readiness::State::StandbyEnded
        );
        let said = |daemon: &Arc<Daemon>| {
            ended(daemon)
                .into_iter()
                .filter(|reason| *reason == StandbyEnd::Stopped)
                .count()
        };
        assert_eq!(said(&daemon), 1);
        daemon.handle(stop()).await;
        assert_eq!(said(&daemon), 1, "said once");
        let next = answered(hold(&daemon, &lead, 1)).await;
        assert!(
            matches!(
                next,
                Response::Standby {
                    ended: StandbyEnd::Bound,
                    listening_until: Some(until),
                } if until > listening
            ),
            "a listening of its own, not the one that stopped: {next:?}"
        );
        let other = other(&daemon).await;
        daemon
            .handle(Request::StandbyEnd {
                agent: other.id.to_string(),
                reason: StandbyEnd::Stopped,
            })
            .await;
        assert!(record(&daemon, &other.id).standby.is_none(), "never armed");
    }

    /// A newer standby of the session supersedes the older; one whose
    /// request goes unanswered (its connection closed: Esc killed the
    /// hook) ends, and says so; the hook may end its own with its reason.
    #[tokio::test]
    async fn a_standby_ends_when_superseded_when_its_connection_closes_and_when_its_hook_says() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 600)).await;
        let first = hold(&daemon, &lead, 60);
        assert!(standing(&daemon, &lead.id).await);
        let second = hold(&daemon, &lead, 60);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                answer,
                Response::Standby {
                    ended: StandbyEnd::Superseded,
                    ..
                }
            ),
            "{answer:?}"
        );
        assert!(standing(&daemon, &lead.id).await);
        second.abort();
        let _ = second.await;
        assert!(
            record(&daemon, &lead.id)
                .standby
                .unwrap()
                .standing_by
                .is_none()
        );
        let third = hold(&daemon, &lead, 60);
        assert!(standing(&daemon, &lead.id).await);
        daemon
            .handle(Request::StandbyEnd {
                agent: lead.id.to_string(),
                reason: StandbyEnd::Typed,
            })
            .await;
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), third)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            answer,
            Response::Standby {
                ended: StandbyEnd::Superseded,
                ..
            }
        ));
        assert_eq!(
            ended(&daemon),
            [
                StandbyEnd::Superseded,
                StandbyEnd::Closed,
                StandbyEnd::Typed
            ]
        );
    }

    /// A standby in progress gives its in-flight place up once it stands
    /// by, so a reload's offer is not held up by a session waiting for
    /// a message; the standby still wakes when one comes.
    #[tokio::test]
    async fn a_standby_does_not_hold_up_a_reload_offer() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        let other = other(&daemon).await;
        daemon.handle(set(HUMAN, &lead, 600)).await;
        let waiting = hold(&daemon, &lead, 60);
        assert!(standing(&daemon, &lead.id).await);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while lock(&daemon.state).in_flight > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the standby kept its place"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let offered = daemon.offer_transfer(1);
        assert!(offered.is_ok(), "{offered:?}");
        assert!(daemon.abort_transfer("cleanup"));
        send(&daemon, &other, &lead, "after the offer").await;
        assert!(matches!(
            answered(waiting).await,
            Response::Standby {
                ended: StandbyEnd::Woke,
                ..
            }
        ));
    }

    /// A card's session is armed by the daemon when it launches it, before
    /// the session's first hook binds the record: that binding learns the
    /// session and keeps the one record, still armed as launched.
    #[tokio::test]
    async fn a_launch_armed_by_the_daemon_stays_armed_once_its_session_binds() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let spec = AgentSpec {
            name: "card-1".into(),
            runtime: "antigravity".into(),
            workdir: Some(std::env::temp_dir()),
            ..AgentSpec::default()
        };
        let launched = match daemon
            .handle(Request::Register {
                spec: spec.clone(),
                pid: Some(std::process::id()),
                session: None,
            })
            .await
        {
            Response::Agent { agent } => agent,
            other => panic!("{other:?}"),
        };
        lock(&daemon.state).arm_own_launch(&launched.id, agentdocker_core::agent::STANDBY_MAX_SECS);
        let mut bound = spec;
        bound
            .labels
            .insert("session_id".into(), "conversation-1".into());
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: bound,
                pid: Some(std::process::id()),
                session: None,
            })
            .await
        else {
            panic!("not bound")
        };
        assert_eq!(agent.id, launched.id, "one record");
        let record = record(&daemon, &launched.id);
        assert_eq!(record.spec.labels["session_id"], "conversation-1");
        let standby = record.standby.expect("still armed");
        assert_eq!(
            (
                standby.bound_secs,
                standby.launched,
                standby.set_by.as_str()
            ),
            (
                agentdocker_core::agent::STANDBY_MAX_SECS,
                true,
                agentdocker_core::conversation::DAEMON
            )
        );
        assert_eq!(lock(&daemon.state).registry.live().count(), 1);
    }

    /// A session's provider moving to another conversation is kept on the
    /// record, once, for a relaunch to resume; its first stays its session.
    #[tokio::test]
    async fn a_moved_conversation_is_kept_once() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        let report = |conversation: &str| Request::ReportConversation {
            agent: lead.id.to_string(),
            conversation: conversation.into(),
        };
        let moved = || {
            daemon
                .recent_events(100)
                .iter()
                .filter(|event| matches!(event.kind, EventKind::AgentConversationMoved { .. }))
                .count()
        };
        assert!(matches!(
            daemon.handle(report("conversation-1")).await,
            Response::Ok
        ));
        assert_eq!(moved(), 0, "the one it began with");
        assert!(matches!(
            daemon.handle(report("conversation-2")).await,
            Response::Ok
        ));
        assert!(matches!(
            daemon.handle(report("conversation-2")).await,
            Response::Ok
        ));
        assert_eq!(moved(), 1);
        let record = record(&daemon, &lead.id);
        assert_eq!(record.conversation.as_deref(), Some("conversation-2"));
        assert_eq!(record.spec.labels["session_id"], "conversation-1");
        assert_eq!(
            code(daemon.handle(report("not a conversation")).await),
            ErrorCode::Invalid
        );
    }

    /// An Antigravity launch's session-only settings: the worktree it was
    /// given trusted, by its canonical path, beside the person's own; the
    /// person's opt-in only on their own launch; never over a launch's own
    /// `--settings`, nor without agy's settings to build on.
    #[tokio::test]
    async fn an_antigravity_sessions_settings_are_built_on_the_persons_own() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let home = daemon.runtime_roots().home;
        let settings = home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&settings).unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            json!({"trustedWorkspaces": ["/work/app"], "permissions": {"deny": ["mcp(other/*)"]}})
                .to_string(),
        )
        .unwrap();
        let spec = |allow: bool, persons: bool| {
            let mut spec = AgentSpec {
                name: "card-1".into(),
                runtime: "antigravity".into(),
                command: vec!["/bin/agy".into(), "-i".into(), "Work on card AD-1".into()],
                allow_agentdocker_tools: allow,
                ..AgentSpec::default()
            };
            if persons {
                spec.labels.insert(
                    agentdocker_core::agent::LAUNCHED_BY_LABEL.into(),
                    HUMAN.into(),
                );
            }
            spec
        };
        let settings_of = |command: &[String]| -> serde_json::Value {
            assert_eq!(command[1], "--settings", "{command:?}");
            serde_json::from_str(&command[2]).unwrap()
        };
        let trusted = spec(false, false);
        let built = daemon
            .antigravity_session_command(&trusted, Some(&worktree), &trusted.command)
            .unwrap();
        let canonical = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            settings_of(&built),
            json!({"trustedWorkspaces": ["/work/app", canonical]}),
            "the worktree beside the person's own, and nothing more"
        );
        assert_eq!(built[3..], ["-i", "Work on card AD-1"]);
        let allowed = spec(true, true);
        let built = daemon
            .antigravity_session_command(&allowed, None, &allowed.command)
            .unwrap();
        assert_eq!(
            settings_of(&built),
            json!({"permissions": {"deny": ["mcp(other/*)"], "allow": ["mcp(agentdocker/*)"]}})
        );
        assert_eq!(
            agentdocker_core::agentfile::launch_change(&allowed, &spec(true, true)),
            None,
            "spec.command is untouched so Agentfile entries still match their own run"
        );
        let plain = spec(false, false);
        let built = daemon
            .antigravity_session_command(&plain, None, &plain.command)
            .unwrap();
        assert_eq!(built, plain.command, "nothing asked, nothing added");
        let refused = |result: Result<Vec<String>, Box<Response>>| match result {
            Err(response) => match *response {
                Response::Error { code, .. } => code,
                other => panic!("{other:?}"),
            },
            Ok(cmd) => panic!("not refused: {cmd:?}"),
        };
        let unverified = spec(true, false);
        assert_eq!(
            refused(daemon.antigravity_session_command(&unverified, None, &unverified.command)),
            ErrorCode::Forbidden,
            "not the person's launch"
        );
        let mut own = spec(false, false);
        own.command.insert(1, "--settings={}".into());
        assert_eq!(
            refused(daemon.antigravity_session_command(&own, Some(&worktree), &own.command)),
            ErrorCode::Invalid
        );
        std::fs::write(settings.join("settings.json"), "not json").unwrap();
        let unreadable = spec(false, false);
        assert_eq!(
            refused(daemon.antigravity_session_command(
                &unreadable,
                Some(&worktree),
                &unreadable.command
            )),
            ErrorCode::Unavailable
        );
    }

    /// What a woken standby told is acknowledged by the turn's
    /// continuation, and dropped unacknowledged at the person's next
    /// prompt, to be told again there.
    #[tokio::test]
    async fn what_a_standby_told_is_acknowledged_by_the_continuation_alone() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let lead = lead(&daemon).await;
        let other = other(&daemon).await;
        send(&daemon, &other, &lead, "one").await;
        send(&daemon, &other, &lead, "two").await;
        let told = queued(&daemon, &lead.id);
        assert_eq!(told.len(), 2);
        let turn = |continuation| Request::StandbyTurn {
            agent: lead.id.to_string(),
            continuation,
        };
        let keep = Request::StandbyTold {
            agent: lead.id.to_string(),
            messages: told.clone(),
        };
        assert!(matches!(daemon.handle(keep.clone()).await, Response::Ok));
        assert!(matches!(daemon.handle(turn(false)).await, Response::Ok));
        assert_eq!(
            queued(&daemon, &lead.id),
            told,
            "the person's prompt: told again"
        );
        assert!(
            matches!(daemon.handle(turn(true)).await, Response::Ok),
            "nothing kept: nothing done"
        );
        assert_eq!(queued(&daemon, &lead.id), told);
        daemon.handle(keep).await;
        daemon.handle(turn(true)).await;
        assert!(
            queued(&daemon, &lead.id).is_empty(),
            "the continuation read them"
        );
    }

    #[tokio::test]
    async fn routine_stale_notices_wait_for_real_messages_without_ending_standby() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let worker = lead(&daemon).await;
        let peer = other(&daemon).await;
        daemon.handle(set(HUMAN, &worker, 600)).await;
        let waiting = hold(&daemon, &worker, 60);
        assert!(standing(&daemon, &worker.id).await);

        // Queue a routine `stale` notice from `agentd`: standby must stay live.
        let stale_resp = lock(&daemon.state).send(
            agentdocker_core::conversation::DAEMON.into(),
            Destination::Agent(worker.id.clone()),
            "stale".into(),
            json!({ "text": "README.md changed after your observation." }),
            None,
        );
        assert!(
            matches!(stale_resp, Response::Sent { .. }),
            "{stale_resp:?}"
        );
        tokio::time::sleep(POLL * 2).await;
        assert!(
            record(&daemon, &worker.id)
                .standby
                .as_ref()
                .and_then(|s| s.standing_by.as_ref())
                .is_some(),
            "routine stale notice must not end standby"
        );

        // A real message wakes standby, and both messages sit in the queue.
        send(&daemon, &peer, &worker, "please review").await;
        let answer = answered(waiting).await;
        assert!(matches!(
            answer,
            Response::Standby {
                ended: StandbyEnd::Woke,
                ..
            }
        ));
        assert_eq!(queued(&daemon, &worker.id).len(), 2);
    }

    #[tokio::test]
    async fn unanswered_wake_marks_not_listening_and_notifies_sender_message_was_not_read() {
        use agentdocker_core::agent::STANDBY_WAKE_SETTLES;

        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let worker = lead(&daemon).await;
        let sender = other(&daemon).await;
        daemon.handle(set(HUMAN, &worker, 3600)).await;

        // 1. Hook stops right after `Woke` (e.g. fetch timeout or InputWaiting):
        //    worker immediately reads as `Standby ended: not listening`, and
        //    `sender` receives a notice naming the unread message.
        let waiting = hold(&daemon, &worker, 60);
        assert!(standing(&daemon, &worker.id).await);
        send(&daemon, &sender, &worker, "next card").await;
        let msg_id = queued(&daemon, &worker.id)[0].clone();
        let woke = answered(waiting).await;
        assert!(matches!(
            woke,
            Response::Standby {
                ended: StandbyEnd::Woke,
                ..
            }
        ));
        daemon
            .handle(Request::StandbyEnd {
                agent: worker.id.to_string(),
                reason: StandbyEnd::Stopped,
            })
            .await;

        let now = Utc::now();
        let current = record(&daemon, &worker.id);
        let decision = agentdocker_core::readiness::decide(&current, now, None);
        assert_eq!(
            decision.state,
            agentdocker_core::readiness::State::StandbyEnded
        );
        assert_eq!(decision.state.label(), "Standby ended: not listening");
        let send_notice =
            agentdocker_core::RecipientReadiness::for_agent(&current, now, None).unwrap();
        assert_eq!(send_notice.issue, agentdocker_core::SendIssue::StandbyEnded);
        assert_eq!(send_notice.label(), "Standby ended: not listening");

        let Response::Messages { messages: notices } = daemon
            .handle(Request::Inbox {
                agent: sender.id.to_string(),
                drain: true,
            })
            .await
        else {
            panic!("expected sender inbox");
        };
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, "notice");
        assert_eq!(notices[0].reply_to, Some(msg_id.clone()));
        assert_eq!(notices[0].payload["reason"], "standby_wake_unread");
        assert!(
            notices[0].payload["text"]
                .as_str()
                .is_some_and(|t| t.contains("not listening") && t.contains("not read")),
            "{:?}",
            notices[0].payload
        );

        // Acknowledge first message so we can test the periodic sweep as well.
        daemon
            .handle(Request::AckInbox {
                agent: worker.id.to_string(),
                messages: vec![msg_id],
            })
            .await;

        // 2. Hook never even sends `StandbyEnd::Stopped` (e.g. CLI ignored
        //    `continue` or killed the hook) and no `StandbyTurn` arrives within
        //    `STANDBY_WAKE_SETTLES`: `sweep_unanswered_wakes` marks worker
        //    stopped and notifies `sender`.
        let waiting = hold(&daemon, &worker, 60);
        assert!(standing(&daemon, &worker.id).await);
        send(&daemon, &sender, &worker, "second card").await;
        let msg2_id = queued(&daemon, &worker.id)[0].clone();
        let woke2 = answered(waiting).await;
        assert!(matches!(
            woke2,
            Response::Standby {
                ended: StandbyEnd::Woke,
                ..
            }
        ));
        lock(&daemon.state).sweep_unanswered_wakes(Utc::now() + STANDBY_WAKE_SETTLES);
        let settled = record(&daemon, &worker.id);
        assert_eq!(
            settled
                .standby
                .as_ref()
                .and_then(|s| s.ended.as_ref())
                .map(|e| e.reason),
            Some(StandbyEnd::Stopped)
        );
        let Response::Messages { messages: swept } = daemon
            .handle(Request::Inbox {
                agent: sender.id.to_string(),
                drain: true,
            })
            .await
        else {
            panic!("expected sender inbox");
        };
        assert_eq!(swept.len(), 1, "{swept:?}");
        assert_eq!(swept[0].reply_to, Some(msg2_id.clone()));

        // 3. When `StandbyTurn` DOES run, no unread notice is sent.
        daemon
            .handle(Request::AckInbox {
                agent: worker.id.to_string(),
                messages: vec![msg2_id],
            })
            .await;
        let waiting = hold(&daemon, &worker, 60);
        assert!(standing(&daemon, &worker.id).await);
        send(&daemon, &sender, &worker, "third card").await;
        let msg3_id = queued(&daemon, &worker.id)[0].clone();
        answered(waiting).await;
        daemon
            .handle(Request::StandbyTold {
                agent: worker.id.to_string(),
                messages: vec![msg3_id],
            })
            .await;
        daemon
            .handle(Request::StandbyTurn {
                agent: worker.id.to_string(),
                continuation: true,
            })
            .await;
        lock(&daemon.state).sweep_unanswered_wakes(Utc::now() + STANDBY_WAKE_SETTLES);
        let Response::Messages { messages: none } = daemon
            .handle(Request::Inbox {
                agent: sender.id.to_string(),
                drain: true,
            })
            .await
        else {
            panic!("expected sender inbox");
        };
        assert!(
            none.is_empty(),
            "read wake must not send unread notice: {none:?}"
        );
    }

    /// `F2`: `ReportPtyChannel` and `ProviderInbox` require a live bound
    /// controller token (rejecting `None`, wrong tokens, and unbound tokens),
    /// while Antigravity hooks and MCP keep pull-mode `DeliveryQueue` and
    /// `AckInbox` access (`State::input_owner == None`).
    #[tokio::test]
    async fn pty_channel_controller_fencing_rejects_unbound_or_stale_tokens_while_hooks_keep_pull_delivery()
     {
        use agentdocker_core::{
            ProcessIdentity, ProviderGeneration, PtyChannelReport, PtyChannelSurface,
            PtyScreenObservation,
        };

        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let worker = lead(&daemon).await;
        let sender = other(&daemon).await;
        let pid = worker.pid.expect("pid");
        let born = worker.process_started_at.expect("born");
        let session = worker
            .spec
            .labels
            .get("session_id")
            .cloned()
            .unwrap_or_else(|| "conv-1".into());
        send(&daemon, &sender, &worker, "fenced message").await;

        let heartbeat = |token: Option<String>| Request::ReportPtyChannel {
            agent: worker.id.to_string(),
            process_started_at: born,
            observed_at: Utc::now(),
            token,
            report: PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::EmptyIdle,
                typing_until: None,
                idle_since: None,
            },
        };

        // 1. Without a bound controller, `ReportPtyChannel` and tokened `ProviderInbox`
        //    are `Forbidden`, and untokened `ProviderInbox` is `Invalid`.
        assert_eq!(
            code(daemon.handle(heartbeat(None)).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(
                daemon
                    .handle(Request::ProviderInbox {
                        agent: worker.id.to_string(),
                        acknowledge: Vec::new(),
                        token: None,
                    })
                    .await
            ),
            ErrorCode::Invalid
        );

        // 2. Bind controller (`agentdocker agy` wrapper); wrong/missing token is refused, bound token succeeds.
        let token = "00000000-0000-4000-8000-000000000001".to_owned();
        let wrong = "00000000-0000-4000-8000-ffffffffffff".to_owned();
        let bound_resp = daemon
            .handle(Request::BindInput {
                agent: worker.id.to_string(),
                provider: ProviderGeneration {
                    process: ProcessIdentity {
                        pid,
                        started_at: born,
                    },
                    session,
                    profile: dir.path().display().to_string(),
                },
                controller: ProcessIdentity {
                    pid,
                    started_at: born,
                },
                token: token.clone(),
                launch: None,
            })
            .await;
        assert!(
            matches!(bound_resp, Response::InputBound { .. }),
            "expected InputBound, got {bound_resp:?}"
        );
        assert_eq!(
            code(daemon.handle(heartbeat(Some(wrong.clone()))).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(
                daemon
                    .handle(Request::ProviderInbox {
                        agent: worker.id.to_string(),
                        acknowledge: Vec::new(),
                        token: None,
                    })
                    .await
            ),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(
                daemon
                    .handle(Request::ProviderInbox {
                        agent: worker.id.to_string(),
                        acknowledge: Vec::new(),
                        token: Some(wrong),
                    })
                    .await
            ),
            ErrorCode::Forbidden
        );
        assert!(matches!(
            daemon.handle(heartbeat(Some(token.clone()))).await,
            Response::Ok
        ));
        assert!(matches!(
            daemon
                .handle(Request::ProviderInbox {
                    agent: worker.id.to_string(),
                    acknowledge: Vec::new(),
                    token: Some(token.clone()),
                })
                .await,
            Response::InputBatch { messages, .. } if messages.len() == 1
        ));

        // 3. Meanwhile Antigravity hooks/MCP still pull and ack the queue.
        let pulled = daemon
            .handle(Request::DeliveryQueue {
                agent: worker.id.to_string(),
            })
            .await;
        let Response::Messages { messages } = pulled else {
            panic!("expected pull-mode DeliveryQueue messages, got {pulled:?}");
        };
        assert_eq!(messages.len(), 1);
        let msg_id = messages[0].id.clone();
        assert!(matches!(
            daemon
                .handle(Request::AckInbox {
                    agent: worker.id.to_string(),
                    messages: vec![msg_id],
                })
                .await,
            Response::Ok
        ));

        // 4. After `UnbindInput`, the former token is refused.
        assert!(matches!(
            daemon
                .handle(Request::UnbindInput {
                    agent: worker.id.to_string(),
                    token: Some(token.clone()),
                    force: false,
                })
                .await,
            Response::Ok
        ));
        assert_eq!(
            code(daemon.handle(heartbeat(Some(token.clone()))).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(
                daemon
                    .handle(Request::ProviderInbox {
                        agent: worker.id.to_string(),
                        acknowledge: Vec::new(),
                        token: Some(token),
                    })
                    .await
            ),
            ErrorCode::Forbidden
        );
    }

    /// `D1` + `F4`: A timed-out PTY wake notifies live senders with
    /// `pty_wake_unread` and pauses the channel (`WakeNotTaken`); if the hook
    /// acknowledges that message within `LATE_WAKE_WINDOW`, the pause clears,
    /// receipt is verified, and the sender receives `pty_wake_read_late`.
    #[tokio::test]
    async fn pty_wake_timeout_notifies_sender_unread_and_late_ack_recovers_and_notifies_read_late()
    {
        use agentdocker_core::{
            InputReadiness, ProcessIdentity, ProviderGeneration, PtyChannelReport,
            PtyChannelSurface, PtyPauseKind, PtyScreenObservation,
        };

        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let worker = lead(&daemon).await;
        let sender = other(&daemon).await;
        let pid = worker.pid.expect("pid");
        let born = worker.process_started_at.expect("born");
        let session = worker
            .spec
            .labels
            .get("session_id")
            .cloned()
            .unwrap_or_else(|| "conv-1".into());

        let token = "00000000-0000-4000-8000-000000000002".to_owned();
        let bound_resp = daemon
            .handle(Request::BindInput {
                agent: worker.id.to_string(),
                provider: ProviderGeneration {
                    process: ProcessIdentity {
                        pid,
                        started_at: born,
                    },
                    session,
                    profile: dir.path().display().to_string(),
                },
                controller: ProcessIdentity {
                    pid,
                    started_at: born,
                },
                token: token.clone(),
                launch: None,
            })
            .await;
        assert!(matches!(bound_resp, Response::InputBound { .. }));

        let report = |r: PtyChannelReport| Request::ReportPtyChannel {
            agent: worker.id.to_string(),
            process_started_at: born,
            observed_at: Utc::now(),
            token: Some(token.clone()),
            report: r,
        };

        daemon
            .handle(report(PtyChannelReport::State {
                surface: PtyChannelSurface::TerminalWrapper,
                screen: PtyScreenObservation::EmptyIdle,
                typing_until: None,
                idle_since: None,
            }))
            .await;

        send(&daemon, &sender, &worker, "urgent review").await;
        let msg_id = queued(&daemon, &worker.id)[0].clone();

        daemon
            .handle(report(PtyChannelReport::WakeInjected {
                surface: PtyChannelSurface::TerminalWrapper,
                messages: vec![msg_id.clone()],
            }))
            .await;
        daemon
            .handle(report(PtyChannelReport::WakeTimedOut {
                surface: PtyChannelSurface::TerminalWrapper,
                cleared_to_idle: true,
            }))
            .await;

        let timed_out = record(&daemon, &worker.id);
        assert_eq!(
            timed_out
                .pty_channel
                .as_ref()
                .and_then(|p| p.paused.as_ref())
                .map(|p| p.kind),
            Some(PtyPauseKind::WakeNotTaken)
        );
        assert_eq!(
            InputReadiness::for_agent(&timed_out, Utc::now()),
            InputReadiness::Paused
        );

        let Response::Messages { messages: unread } = daemon
            .handle(Request::Inbox {
                agent: sender.id.to_string(),
                drain: true,
            })
            .await
        else {
            panic!("expected sender inbox");
        };
        assert_eq!(unread.len(), 1, "{unread:?}");
        assert_eq!(unread[0].kind, "notice");
        assert_eq!(unread[0].reply_to, Some(msg_id.clone()));
        assert_eq!(unread[0].payload["reason"], "pty_wake_unread");

        // Late submission within LATE_WAKE_WINDOW acknowledges the message:
        // clears `WakeNotTaken`, marks `Verified`, and sends `pty_wake_read_late`.
        assert!(matches!(
            daemon
                .handle(Request::AckInbox {
                    agent: worker.id.to_string(),
                    messages: vec![msg_id.clone()],
                })
                .await,
            Response::Ok
        ));
        let recovered = record(&daemon, &worker.id);
        assert!(
            recovered
                .pty_channel
                .as_ref()
                .and_then(|p| p.paused.as_ref())
                .is_none(),
            "late ack must clear WakeNotTaken pause"
        );
        assert_eq!(
            InputReadiness::for_agent(&recovered, Utc::now()),
            InputReadiness::Verified
        );

        let Response::Messages { messages: late } = daemon
            .handle(Request::Inbox {
                agent: sender.id.to_string(),
                drain: true,
            })
            .await
        else {
            panic!("expected sender inbox");
        };
        assert_eq!(late.len(), 1, "{late:?}");
        assert_eq!(late[0].kind, "notice");
        assert_eq!(late[0].reply_to, Some(msg_id));
        assert_eq!(late[0].payload["reason"], "pty_wake_read_late");
    }

    /// `F5`: Every managed `antigravity` launch (`Daemon::run`, covering
    /// `run --tty`, crews, `Agentfile`, and card starts) arms `Standby`
    /// (`STANDBY_MAX_SECS`, `launched: true`) so `Stop`-hook standby is always
    /// ready if the PTY channel ever pauses.
    #[tokio::test]
    async fn managed_antigravity_launch_arms_standby_fallback() {
        let dir = tempfile::Builder::new()
            .prefix("ad-agy-f5-")
            .tempdir_in("/tmp")
            .unwrap();
        let daemon = open(&dir);
        let workdir = dir.path().join("proj");
        std::fs::create_dir_all(&workdir).unwrap();
        let home = daemon.runtime_roots().home;
        let settings = home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            serde_json::to_vec(&json!({
                "trustedWorkspaces": [std::fs::canonicalize(&workdir).unwrap()]
            }))
            .unwrap(),
        )
        .unwrap();

        let launched = match daemon
            .handle(Request::Run {
                spec: AgentSpec {
                    name: "agy-run-tty".into(),
                    runtime: "antigravity".into(),
                    command: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
                    workdir: Some(workdir),
                    tty: true,
                    ..AgentSpec::default()
                },
            })
            .await
        {
            Response::Agent { agent } => agent,
            other => panic!("expected launched agent, got {other:?}"),
        };
        let standby = launched
            .standby
            .as_ref()
            .expect("managed antigravity launch must arm standby fallback");
        assert_eq!(
            standby.bound_secs,
            agentdocker_core::agent::STANDBY_MAX_SECS
        );
        assert!(standby.launched);
        let _ = daemon
            .handle(Request::Stop {
                agent: launched.id.to_string(),
                force: true,
            })
            .await;
    }
}
