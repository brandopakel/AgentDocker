//! The model a provider's hook names for one of an agent's root turns
//! (`report_model`): sent from inside the agent's own session, held to it
//! by the same walk up the sender's parents a verdict's sender is held to,
//! and kept on the record for its current run
//! ([`agentdocker_core::AgentRecord::take_report`]).

use super::*;
use agentdocker_core::agent::ReportRefusal;
use agentdocker_core::evidence::{ReportSource, ReportedModel};

impl Daemon {
    /// Authenticate a model report as sent from inside the session of the
    /// agent it names, and name that agent by its id from here on. A
    /// refusal, `forbidden`, from anywhere else: the person's terminal, a
    /// shared Codex server that is not the agent's own (so a conversation
    /// known by its key alone, whose hooks run in one, gets no report), or
    /// another agent's session. With the person check off, and for the
    /// daemon's own process, nothing is checked here.
    pub(crate) async fn authenticate_model_report(
        self: &Arc<Self>,
        peer: Option<person::Peer>,
        request: &mut Request,
    ) -> Result<Option<acting::Authorized>, Box<Response>> {
        let Request::ReportModel { agent, .. } = request else {
            return Ok(None);
        };
        let (record, agents) = {
            let state = lock(&self.state);
            let id = state
                .registry
                .resolve(agent)
                .map_err(|error| Box::new(registry_error(error)))?;
            let Some(record) = state.registry.get(&id).cloned() else {
                return Err(Box::new(Response::error(
                    ErrorCode::NotFound,
                    "agent vanished",
                )));
            };
            let agents: HashMap<u32, (DateTime<Utc>, AgentId)> = state
                .registry
                .live()
                .filter(|r| !humans::is_human(r))
                .filter_map(|r| Some((r.pid?, (r.process_started_at?, r.id.clone()))))
                .collect();
            (record, agents)
        };
        *agent = record.id.to_string();
        if !self.person_check || peer.is_some_and(|(pid, _)| pid == std::process::id()) {
            return Ok(None);
        }
        let refuse = |why: &str| {
            Err(Box::new(Response::error(
                ErrorCode::Forbidden,
                format!(
                    "a model is recorded only as reported from inside the session of the agent it names, and {why}"
                ),
            )))
        };
        if humans::is_human(&record) {
            return refuse("the person has no provider to report one");
        }
        let Some((sender, Some(sender_born))) = peer else {
            return refuse("the process that sent it cannot be identified");
        };
        if agentdocker_host::procinfo::start_time(sender) != Some(sender_born) {
            return refuse("the process that sent it has ended");
        }
        let Ok(Ok(table)) =
            tokio::task::spawn_blocking(agentdocker_host::procinfo::processes).await
        else {
            return refuse("its sender's parents could not be read");
        };
        match tasks::verdicts::author(
            sender,
            &record,
            &agents,
            &table,
            agentdocker_host::procinfo::start_time,
            |pid| agentdocker_host::procinfo::executable_path_of(pid).ok(),
            person::own_cli,
        ) {
            tasks::verdicts::Author::Reviewer => {
                Ok(Some(acting::Authorized::ModelReporter(record.id.clone())))
            }
            tasks::verdicts::Author::Other(why) => {
                warn!(peer = sender, %why, "refused a model report");
                refuse(why)
            }
        }
    }

    /// Keep a hook's report of the model of one of `agent`'s root turns.
    /// `reporter` is the agent the socket authenticated it as sent from
    /// inside the session of; an in-process caller has none.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn report_model(
        self: &Arc<Self>,
        agent: &str,
        session: String,
        process_started_at: Option<DateTime<Utc>>,
        turn: String,
        model: String,
        observed_at: DateTime<Utc>,
        reporter: Option<AgentId>,
    ) -> Response {
        let mut state = lock(&self.state);
        if let Some(error) = state.storage_failure() {
            return error;
        }
        let id = match state.registry.resolve(agent) {
            Ok(id) => id,
            Err(error) => return registry_error(error),
        };
        if reporter.as_ref().is_some_and(|reporter| reporter != &id) {
            return Response::error(
                ErrorCode::Forbidden,
                "the report names another agent than the one whose session sent it",
            );
        }
        let Some(mut updated) = state.registry.get(&id).cloned() else {
            return Response::error(ErrorCode::NotFound, "agent vanished");
        };
        if !updated.status.is_live() {
            return Response::error(
                ErrorCode::Conflict,
                "a model is reported only for a live agent's current run",
            );
        }
        let report = ReportedModel {
            model,
            session,
            turn,
            observed_at,
            // Each runtime's adapter is its own source: the record's
            // runtime says which one could have sent this.
            source: ReportSource::of_runtime(&updated.spec.runtime),
        };
        match updated.take_report(report.clone(), process_started_at, Utc::now()) {
            Ok(false) => Response::Ok,
            Ok(true) => {
                let event = Event::new(
                    EventKind::AgentModelReported {
                        agent: id.clone(),
                        model: report.model,
                        session: report.session,
                        turn: report.turn,
                        observed_at: report.observed_at,
                    },
                    Utc::now(),
                );
                let _ = state.transition(
                    "model reported",
                    event,
                    |store, event| store.agent_transition(&updated, event),
                    |state| {
                        *state.registry.get_mut(&id).expect("just found") = updated.clone();
                    },
                );
                state.write_failure().unwrap_or(Response::Ok)
            }
            Err(ReportRefusal::Invalid(why)) => Response::error(ErrorCode::Invalid, why),
            Err(ReportRefusal::OtherSession) => Response::error(
                ErrorCode::Conflict,
                "the report is of another session than the agent's",
            ),
            Err(ReportRefusal::OtherProcess) => Response::error(
                ErrorCode::Conflict,
                "the report is of another process than the agent's",
            ),
        }
    }
}
