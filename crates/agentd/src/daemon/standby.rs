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
use agentdocker_core::agent::{Standby, StandbyEnd, StandingBy, standby_change};

/// How often a waiting standby looks at its agent's queue.
const POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// How long a launch's arming waits for its session to register.
const LAUNCH_KEPT: chrono::Duration = chrono::Duration::minutes(10);

/// The standbys' memory-only state.
#[derive(Default)]
pub(super) struct Standbys {
    /// Each agent's latest standby: a newer one supersedes an older.
    generation: HashMap<AgentId, u64>,
    /// What a woken standby told, not yet known to be read.
    told: HashMap<AgentId, Vec<MessageId>>,
    /// Launches to stand by whose session has not registered yet.
    launches: Vec<Launch>,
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
        let mut updated = record.clone();
        updated.standby = Some(Standby {
            standing_by: None,
            ..standby.clone()
        });
        *self.standbys.generation.entry(agent.clone()).or_default() += 1;
        let _ = self.standby_written(
            "standby ended",
            updated,
            EventKind::AgentStandbyEnded {
                agent: agent.clone(),
                reason,
            },
        );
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
            return Response::error(
                ErrorCode::Invalid,
                "a standby is at most 59 minutes and 30 seconds",
            );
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
        let standby = match standby_change(&record, &actor.id, actor.human, bound_secs) {
            Ok(standby) => standby,
            Err(why) => return Response::error(ErrorCode::Forbidden, why),
        };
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
                "a standby is between one second and 59 minutes and 30 seconds",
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
    /// queued, and no provider limit holding the queue. Only looked at:
    /// the hook reads the queue itself once woken.
    fn standby_has_mail(&self, agent: &AgentId) -> bool {
        let Some(record) = self.registry.get(agent) else {
            return false;
        };
        agentdocker_core::provider_block(record, self.registry.all()).is_none()
            && self
                .inboxes
                .get(agent)
                .is_some_and(|queue| !queue.is_empty())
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
                };
            };
            let now = Utc::now();
            let until = until.min(now + chrono::Duration::seconds(standby.bound_secs as i64));
            // A message already waiting needs no wait.
            if state.standby_has_mail(&id) {
                return Response::Standby {
                    ended: StandbyEnd::Woke,
                };
            }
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
            let ended = match current {
                None => StandbyEnd::Off,
                Some(_) if state.standby_has_mail(&id) => StandbyEnd::Woke,
                Some(standing) if standing.until <= Utc::now() => StandbyEnd::Bound,
                Some(_) => continue,
            };
            state.end_standby(&id, Some(generation), ended);
            waiting.answered = true;
            return Response::Standby { ended };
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
                    ended: StandbyEnd::Woke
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
                ended: StandbyEnd::Woke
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
                    ended: StandbyEnd::Bound
                }
            ),
            "{bounded:?}"
        );
        daemon.handle(set(HUMAN, &lead, 0)).await;
        let unarmed = answered(hold(&daemon, &lead, 60)).await;
        assert!(matches!(
            unarmed,
            Response::Standby {
                ended: StandbyEnd::Off
            }
        ));
        assert_eq!(ended(&daemon), [StandbyEnd::Woke, StandbyEnd::Bound]);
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
                    ended: StandbyEnd::Superseded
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
                ended: StandbyEnd::Superseded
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
                ended: StandbyEnd::Woke
            }
        ));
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
}
