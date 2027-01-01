//! A service manager can signal us before the stop command returns. Finish
//! any requested stops first. A signal on its own must always be harmless to
//! the supervised sessions. A lost reply cannot fence the daemon indefinitely.
use super::*;
use std::time::Duration;

const DRAIN: Duration = Duration::from_secs(5);
const STOP: Duration = Duration::from_secs(8);
const HOLD: Duration = Duration::from_secs(30);

pub(super) struct Preparation {
    ticket: String,
    until: Instant,
}

impl State {
    pub(super) fn preparing_stop(&self) -> Option<Response> {
        self.prepared_stop
            .as_ref()
            .filter(|p| p.until > Instant::now())
            .map(|_| {
                Response::unavailable(
                    "the daemon is stopping. Nothing was applied. Try again when it returns",
                )
            })
    }

    pub(super) fn admission_refusal(&self) -> Option<Response> {
        self.transferring().or_else(|| self.preparing_stop())
    }

    pub(super) fn cancel_stop(&mut self, ticket: &str) -> Response {
        let result = self.release_stop(ticket);
        if matches!(result, Response::Ok) {
            self.emit(EventKind::DaemonStopCancelled);
            if let Some(error) = self.storage_failure() {
                return error;
            }
        }
        result
    }

    fn release_stop(&mut self, ticket: &str) -> Response {
        if self
            .prepared_stop
            .as_ref()
            .is_some_and(|p| p.ticket == ticket)
        {
            self.prepared_stop = None;
            Response::Ok
        } else {
            Response::error(ErrorCode::Conflict, "another daemon stop or generation")
        }
    }
}

impl Daemon {
    pub(super) async fn prepare_stop(self: &Arc<Self>, stop_agents: bool) -> Response {
        let ticket = AgentId::generate().to_string();
        {
            let mut state = lock(&self.state);
            if let Some(refusal) = state
                .storage_failure()
                .or_else(|| state.admission_refusal())
            {
                return refusal;
            }
            state.prepared_stop = Some(Preparation {
                ticket: ticket.clone(),
                until: Instant::now() + HOLD,
            });
        }
        let deadline = Instant::now() + DRAIN;
        loop {
            {
                let mut state = lock(&self.state);
                if state.in_flight == 0 && state.launching.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    state.release_stop(&ticket);
                    return Response::error(
                        ErrorCode::Backpressure,
                        "the daemon is still finishing work. Try again when the launch or write finishes",
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if stop_agents {
            self.stop_supervised_within(STOP, Stopper::Asked).await;
            // A command can exit just before we collect the live runs. A
            // pending policy restart would otherwise undo the explicit stop
            // as soon as the next daemon opens the store.
            let waiting: Vec<_> = lock(&self.state)
                .registry
                .all()
                .filter(|a| {
                    matches!(
                        agentdocker_core::restart::due(a),
                        Some(agentdocker_core::restart::Due::Restart { .. })
                    )
                })
                .map(|a| a.id.clone())
                .collect();
            for id in waiting {
                if !self.clear_restore(&id) || !self.clear_restart(&id) {
                    lock(&self.state).release_stop(&ticket);
                    return Response::error(
                        ErrorCode::StorageUnavailable,
                        "could not cancel a supervised restart. Check agentdocker ps",
                    );
                }
            }
        }
        let mut state = lock(&self.state);
        let running = state.registry.live().count();
        let managed = state.registry.live().filter(|a| a.managed).count();
        if stop_agents && managed != 0 {
            state.release_stop(&ticket);
            return Response::error(
                ErrorCode::Conflict,
                format!(
                    "{managed} supervised sessions have not stopped. Check agentdocker ps before trying again"
                ),
            );
        }
        let Some(prepared) = state
            .prepared_stop
            .as_mut()
            .filter(|p| p.ticket == ticket && p.until > Instant::now())
        else {
            return Response::unavailable("the stop request expired. Try again");
        };
        prepared.until = Instant::now() + HOLD;
        state.emit(EventKind::DaemonStopPrepared {
            stop_agents,
            running,
            managed,
            hold_secs: HOLD.as_secs(),
        });
        if let Some(error) = state.storage_failure() {
            state.release_stop(&ticket);
            return error;
        }
        Response::DaemonStopPrepared {
            ticket,
            running,
            managed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_preparation_blocks_writes_and_manager_failure_or_expiry_reopens_admission() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(dir.path().into(), dir.path().join("sock")).unwrap());
        for cancel in [true, false] {
            let mut events = daemon.subscribe_events();
            let Response::DaemonStopPrepared { ticket, .. } = daemon
                .handle(Request::PrepareDaemonStop { stop_agents: false })
                .await
            else {
                panic!("prepare")
            };
            assert!(matches!(
                events.try_recv().unwrap().kind,
                EventKind::DaemonStopPrepared {
                    stop_agents: false,
                    running: 0,
                    managed: 0,
                    hold_secs: 30
                }
            ));
            assert!(daemon.admit_background().is_err());
            assert!(daemon.offer_transfer(123).is_err());
            if cancel {
                assert!(matches!(
                    daemon.handle(Request::CancelDaemonStop { ticket }).await,
                    Response::Ok
                ));
                assert!(matches!(
                    events.try_recv().unwrap().kind,
                    EventKind::DaemonStopCancelled
                ));
            } else {
                lock(&daemon.state).prepared_stop.as_mut().unwrap().until = Instant::now();
            }
            assert!(daemon.admit_background().is_ok());
        }
    }
}
