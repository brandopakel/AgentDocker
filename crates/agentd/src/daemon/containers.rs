//! Persist intent before engine side effects; release protection only on confirmed exit.
use super::*;
use agentdocker_core::{
    ImageBuild,
    container::{
        ContainerDeadEnd, ContainerIntent, ContainerPhase, ContainerRunOptions, ManagedContainer,
    },
};
use agentdocker_host::containers::{ContainerBackend, ContainerError, ContainerState, Inspection};

/// Marks one agent's container as being driven for as long as it lives.
/// Dropping it takes the state lock, so it must never be dropped by a
/// holder of a state guard: it is made after the hold that marked the
/// agent busy ends and lives to the end of `drive_container`, where no
/// guard is.
struct Busy {
    daemon: Arc<Daemon>,
    id: AgentId,
}
impl Drop for Busy {
    fn drop(&mut self) {
        lock(&self.daemon.state).container_busy.remove(&self.id);
    }
}

impl Daemon {
    /// Recheck only a not-yet-started writer; changed policy does not stop an
    /// already-running container. A refused pending launch retains stop intent.
    fn check_container_admission(&self, record: &AgentRecord) -> Result<(), ContainerError> {
        self.refresh_policy_for(record.project.as_ref());
        let refused = lock(&self.state).run_refusal(record);
        if let Some(Response::Error { code, message, .. }) = refused {
            self.request_container_stop(&record.id, false)?;
            return Err(ContainerError::with_code(code, message));
        }
        Ok(())
    }
    pub fn container_record(&self, id: &AgentId) -> Option<AgentRecord> {
        lock(&self.state)
            .registry
            .get(id)
            .filter(|a| a.container.is_some())
            .cloned()
    }

    fn current_container(&self, id: &AgentId) -> Result<AgentRecord, ContainerError> {
        let state = lock(&self.state);
        if let Some(error) = &state.storage_error {
            return Err(ContainerError::unavailable(error.clone()));
        }
        state
            .registry
            .get(id)
            .filter(|a| a.container.is_some())
            .cloned()
            .ok_or_else(|| ContainerError::unavailable("container agent vanished".into()))
    }

    pub(super) async fn engine_call<T: Send + 'static>(
        &self,
        record: AgentRecord,
        call: impl FnOnce(&dyn ContainerBackend, &AgentRecord) -> Result<T, ContainerError>
        + Send
        + 'static,
    ) -> Result<T, ContainerError> {
        let backend = self.container_backend.clone();
        tokio::task::spawn_blocking(move || call(backend.as_ref(), &record))
            .await
            .map_err(|e| ContainerError::unavailable(e.to_string()))?
    }

    pub(super) fn update_container(
        &self,
        id: &AgentId,
        change: impl FnOnce(&mut AgentRecord),
    ) -> Result<(), ContainerError> {
        let mut state = lock(&self.state);
        if let Some(error) = &state.storage_error {
            return Err(ContainerError::unavailable(error.clone()));
        }
        let mut record = state
            .registry
            .get(id)
            .cloned()
            .ok_or_else(|| ContainerError::unavailable("container agent vanished".into()))?;
        let before = record.clone();
        change(&mut record);
        if record != before {
            let committed = state.save_container_transition(record);
            if committed == Persisted::Skipped {
                return Err(ContainerError::with_code(
                    ErrorCode::Transferring,
                    "container transition was not applied during coordinator transfer".into(),
                ));
            }
        }
        if let Some(error) = &state.storage_error {
            return Err(ContainerError::unavailable(error.clone()));
        }
        Ok(())
    }

    pub(super) async fn run_container(
        self: &Arc<Self>,
        spec: AgentSpec,
        build: String,
        options: ContainerRunOptions,
    ) -> Response {
        self.run_container_on(spec, build, options, None).await
    }

    async fn run_container_on(
        self: &Arc<Self>,
        spec: AgentSpec,
        build: String,
        options: ContainerRunOptions,
        connection: Option<String>,
    ) -> Response {
        let mut spec = spec;
        if let Err(refusal) = super::launch::held_to_command(&mut spec) {
            return *refusal;
        }
        if spec.command.first().is_none_or(String::is_empty)
            || spec.command.iter().any(|s| s.contains('\0'))
            || spec
                .env
                .iter()
                .any(|(k, v)| k.is_empty() || k.contains(['=', '\0']) || v.contains('\0'))
        {
            return Response::error(
                ErrorCode::Invalid,
                "a container needs a command and valid environment pairs",
            );
        }
        if (options.podman_machine.is_some() || options.engine_relay) && !options.mount_checkout {
            return Response::error(ErrorCode::Invalid, "VM transport requires checkout mounts");
        }
        let mut build = {
            let state = lock(&self.state);
            match state.store.documents::<ImageBuild>("image_build", None) {
                Ok(builds) => match builds.into_iter().find(|b| b.id == build) {
                    Some(build) => build,
                    None => return Response::error(ErrorCode::NotFound, "unknown image build ID"),
                },
                Err(e) => return Response::error(ErrorCode::StorageUnavailable, e.to_string()),
            }
        };
        if let Some(connection) = connection {
            build.spec.connection = Some(connection);
        }
        if spec.isolate && !options.mount_checkout {
            return Response::error(
                ErrorCode::Invalid,
                "container isolation requires --mount-checkout",
            );
        }
        if options.mount_checkout && !matches!(self.restricted(), RestrictedEndpoint::On(_)) {
            return Response::error(
                ErrorCode::Unavailable,
                "authenticated workspace endpoint is not serving",
            );
        }
        let mut record = AgentRecord::new(spec, true, Utc::now());
        if let Err(response) = self.admit_run(&mut record).await {
            return *response;
        }
        if record.spec.isolate {
            record.spec.workdir = match self.isolate(&record).await {
                Ok(path) => Some(path),
                Err(response) => return *response,
            };
        }
        record.project = self.project_for(record.spec.workdir.clone(), true).await;
        record.vcs = Self::vcs_for(record.spec.workdir.clone()).await;
        record.container = Some(ManagedContainer {
            inputs: Some(agentdocker_core::container::ImageInputs::from(&build)),
            build: build.id,
            engine: build.spec.engine,
            connection: build.spec.connection,
            image_id: build.image_id,
            name: format!("agentdocker-{}", record.id),
            owner: AgentId::generate().to_string(),
            id: None,
            intent: ContainerIntent::Run,
            start_attempted: false,
            create_attempted: false,
            last_error: None,
            options,
            workspace: None,
            deadline: None,
            dead_end: None,
        });
        if record.container.as_ref().unwrap().options.mount_checkout {
            let home = self.home.clone();
            let socket = self.socket.clone();
            let rollback = record.clone();
            record = match tokio::task::spawn_blocking(move || {
                // A unit struct on Windows, where nothing is prepared; a
                // list of created paths on Unix.
                #[allow(clippy::default_constructed_unit_structs)]
                let mut preparation = agentdocker_host::transport::Preparation::default();
                agentdocker_host::transport::prepare(
                    &mut record,
                    &home,
                    &socket,
                    &mut preparation,
                )?;
                if record.container.as_ref().unwrap().options.engine_relay {
                    agentdocker_host::relay::prepare(&mut record)?;
                }
                preparation.commit();
                Ok::<_, agentdocker_host::transport::TransportError>(record)
            })
            .await
            {
                Ok(Ok(record)) => record,
                Ok(Err(e)) => {
                    self.cleanup_isolate(&rollback).await;
                    return Response::error(e.code, e.message);
                }
                Err(e) => {
                    self.cleanup_isolate(&rollback).await;
                    return Response::error(ErrorCode::Internal, e.to_string());
                }
            };
            if let Err(e) = self.workspace_grant(&mut record) {
                self.cleanup_isolate(&record).await;
                return Response::error(e.code, e.to_string());
            }
        }
        self.launch_container(record).await
    }

    pub(super) async fn launch_container(self: &Arc<Self>, record: AgentRecord) -> Response {
        let inserted = {
            let mut state = lock(&self.state);
            let response = state.insert_record(record.clone());
            if let Response::Agent { agent } = &response {
                state.container_busy.insert(agent.id.clone());
            }
            response
        };
        let record = match inserted {
            Response::Agent { agent } => agent,
            other => {
                self.cleanup_isolate(&record).await;
                return other;
            }
        };
        if watchable(&record) {
            if let Err(reason) = self
                .ensure_watched(&record, super::WATCHER_LAUNCH_TIMEOUT)
                .await
            {
                lock(&self.state).container_busy.remove(&record.id);
                // No create has been attempted; this is a failed preparation, not
                // an assertion about an engine-managed writer's exit.
                let _ = self.update_container(&record.id, |r| {
                    r.end_run(
                        AgentStatus::Failed {
                            reason: reason.clone(),
                        },
                        None,
                    );
                    r.container.as_mut().unwrap().last_error = Some(reason.clone());
                });
                self.cleanup_isolate(&record).await;
                return Response::error(ErrorCode::Unavailable, reason);
            }
        }
        if let Err(e) = self.drive_container(record.id.clone(), true).await {
            return Response::error(
                e.code,
                format!("agent {} retained for reconciliation: {e}", record.id),
            );
        }
        lock(&self.state).inspect(record.id.as_str())
    }

    pub(super) fn request_container_stop(
        &self,
        id: &AgentId,
        force: bool,
    ) -> Result<(), ContainerError> {
        self.update_container(id, |record| {
            if record.status.is_live() {
                let c = record.container.as_mut().unwrap();
                c.intent = if force || c.intent == ContainerIntent::Kill {
                    ContainerIntent::Kill
                } else {
                    ContainerIntent::Stop
                };
                // A stop supersedes a dead end: it is the way out.
                c.dead_end = None;
                // Committed with its `agent_stopping` by the container
                // transition, the stop marked on the run with it.
                record.mark_stopping();
            }
        })
    }

    pub(super) async fn stop_agent(self: &Arc<Self>, reference: &str, force: bool) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(e) => return *e,
        };
        // Asked for by a person, so it is not the daemon going down: an
        // agent stopped on purpose is neither brought back by the next
        // start nor restarted by its own policy.
        if !self.clear_restore(&id) {
            return lock(&self.state).write_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "the restore policy could not be cleared; the agent was not stopped",
                )
            });
        }
        if !self.clear_restart(&id) {
            // The policy that would start it again is still in force on
            // disk: stopping now would be undone by the next daemon.
            return Response::error(
                ErrorCode::StorageUnavailable,
                "the restart policy could not be cleared; the agent was not stopped",
            );
        }
        if self.container_record(&id).is_none() {
            return self.stop(reference, force);
        }
        if let Err(e) = self.request_container_stop(&id, force) {
            return Response::error(ErrorCode::StorageUnavailable, e.to_string());
        }
        if let Err(e) = self.drive_container(id.clone(), false).await {
            return Response::error(e.code, format!("stop remains requested for {id}: {e}"));
        }
        lock(&self.state).inspect(id.as_str())
    }

    pub(super) async fn restart_container(self: &Arc<Self>, reference: &str) -> Response {
        let id = match self.resolve(reference) {
            Ok(id) => id,
            Err(e) => return *e,
        };
        let Some(record) = self.container_record(&id) else {
            return Response::error(
                ErrorCode::Invalid,
                "restart requires a managed container agent",
            );
        };
        if record.status.is_live() {
            if let error @ Response::Error { .. } = self.stop_agent(id.as_str(), false).await {
                return error;
            }
        }
        // A replacement must not overlap a still-running writer. The caller may retry.
        if self.is_live(&id) {
            return Response::error(
                ErrorCode::Conflict,
                "container exit is not confirmed; retry restart after reconciliation",
            );
        }
        let c = record.container.unwrap();
        let mut spec = record.spec;
        spec.isolate = false;
        self.run_container_on(spec, c.build, c.options, c.connection)
            .await
    }

    pub fn reconcile_containers(self: &Arc<Self>) {
        let ids: Vec<_> = {
            let state = lock(&self.state);
            if state.storage_error.is_some() {
                return;
            }
            state
                .registry
                .all()
                .filter(|a| {
                    a.container.is_some()
                        && (a.status.is_live() || super::relay::needs_cleanup(a))
                        && !state.container_busy.contains(&a.id)
                })
                .map(|a| a.id.clone())
                .collect()
        };
        for id in ids {
            let daemon = self.clone();
            tokio::spawn(async move {
                let _ = daemon.drive_container(id, false).await;
            });
        }
    }

    pub(super) async fn drive_container(
        self: &Arc<Self>,
        id: AgentId,
        create: bool,
    ) -> Result<(), ContainerError> {
        let _admitted = self.admit_background().map_err(|error| match *error {
            Response::Error { code, message, .. } => ContainerError::with_code(code, message),
            _ => ContainerError::unavailable("container reconciliation was not admitted".into()),
        })?;
        {
            let mut state = lock(&self.state);
            if !state.container_busy.insert(id.clone()) && !create {
                return Ok(());
            }
        }
        let _busy = Busy {
            daemon: self.clone(),
            id: id.clone(),
        };
        // Keep one queued worker per agent. FIFO admission prevents slow engines
        // from repeatedly occupying every slot and starving other containers.
        let _permit = self
            .container_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| ContainerError::unavailable(e.to_string()))?;
        let result = self.drive_container_inner(&id, create).await;
        if let Err(e) = &result {
            let message: String = e.to_string().chars().take(2048).collect();
            if self
                .container_record(&id)
                .is_some_and(|r| r.container.unwrap().last_error.as_ref() != Some(&message))
            {
                warn!(agent = %id, error = %message, "container reconciliation incomplete");
            }
            let _ = self.update_container(&id, |r| {
                r.container.as_mut().unwrap().last_error = Some(message)
            });
        }
        result
    }

    async fn drive_container_inner(
        self: &Arc<Self>,
        id: &AgentId,
        create: bool,
    ) -> Result<(), ContainerError> {
        let mut record = self.current_container(id)?;
        if !record.status.is_live() {
            self.retire_transport(id).await?;
            return Ok(());
        }
        if record
            .container
            .as_ref()
            .unwrap()
            .deadline
            .is_some_and(|d| d <= Utc::now())
        {
            self.request_container_stop(id, true)?;
            record = self.current_container(id)?;
        }
        // A transport outage must never prevent stopping or inspecting a writer.
        if create && !record.container.as_ref().unwrap().create_attempted {
            self.check_container_admission(&record)?;
        }
        if create {
            self.ensure_transport(&record).await?;
            record = self.current_container(id)?;
        }
        let c = record.container.as_ref().unwrap();
        if !c.create_attempted {
            // Only the original launch prepares, under the busy mark its
            // publication set, so `create` is this drive's own knowledge
            // that it owns the preparation.
            match ContainerPhase::of(&record.status, c, create) {
                ContainerPhase::Prepared => {
                    self.update_container(id, |r| {
                        r.container.as_mut().unwrap().create_attempted = true
                    })?;
                    record = self.current_container(id)?;
                }
                // Stopped before anything was created: nothing in the
                // engine to stop.
                ContainerPhase::Stopping => {
                    self.update_container(id, |r| {
                        r.end_run(
                            AgentStatus::Exited { code: None },
                            Some(agentdocker_core::RunEnd::NeverStarted),
                        )
                    })?;
                    self.retire_transport(id).await?;
                    return Ok(());
                }
                // A preparation nobody here owns, or a pair the daemon never
                // writes: nothing is created on a guess.
                _ => return Err(self.refuse_at(id, ContainerPhase::PrepareAbandoned)),
            }
        }
        let inspected = if create {
            // Only the original run request creates. Recovery only discovers an existing
            // owned name, so an ambiguous/lost create response cannot duplicate a run.
            self.engine_call(record, |b, r| b.create(r)).await?
        } else {
            self.engine_call(record, |b, r| b.inspect(r)).await?
        };
        self.observe_container(id, &inspected)?;
        let mut record = self.current_container(id)?;
        if !record.status.is_live() {
            self.retire_transport(id).await?;
            return Ok(());
        }
        let c = record.container.as_ref().unwrap();
        if c.intent == ContainerIntent::Run {
            self.ensure_transport(&record).await?;
        }
        match (c.intent, inspected.state) {
            (ContainerIntent::Run, ContainerState::Created) => {
                self.check_container_admission(&record)?;
                // This drive has issued no start yet, so a start already
                // attempted was an earlier operation's: its outcome is
                // unknown, and it is never issued again.
                match ContainerPhase::of(&record.status, c, false) {
                    ContainerPhase::Created => {}
                    _ => return Err(self.refuse_at(id, ContainerPhase::StartUnknown)),
                }
                self.update_container(id, |r| {
                    r.container.as_mut().unwrap().start_attempted = true
                })?;
                record = self.current_container(id)?;
                // Stop may have arrived while identity was being committed.
                if record.container.as_ref().unwrap().intent != ContainerIntent::Run {
                    return Ok(());
                }
                self.engine_call(record, |b, r| b.start(r)).await?;
            }
            (ContainerIntent::Stop | ContainerIntent::Kill, ContainerState::Created) => {
                // A stopped never-started container is removed by exact verified ID;
                // a delayed start cannot resurrect it after protection is released.
                self.engine_call(record, |b, r| b.remove_created(r)).await?;
                // Removed never started: nothing of it ran.
                self.update_container(id, |r| {
                    r.end_run(
                        AgentStatus::Exited { code: None },
                        Some(agentdocker_core::RunEnd::NeverStarted),
                    )
                })?;
                self.retire_transport(id).await?;
                return Ok(());
            }
            (ContainerIntent::Stop | ContainerIntent::Kill, ContainerState::Running) => {
                let force = c.intent == ContainerIntent::Kill;
                self.engine_call(record, move |b, r| b.stop(r, force))
                    .await?;
            }
            _ => return Ok(()),
        }
        let record = self.current_container(id)?;
        let inspected = self.engine_call(record, |b, r| b.inspect(r)).await?;
        self.observe_container(id, &inspected)?;
        if !self.is_live(id) {
            self.retire_transport(id).await?;
        }
        Ok(())
    }

    /// Refuse at a dead end: its observation and its reason are kept in one
    /// update, with the earlier error appended once. A stop asked for
    /// meanwhile supersedes it and is not undone: the update reads the
    /// record as it stands.
    fn refuse_at(&self, id: &AgentId, phase: ContainerPhase) -> ContainerError {
        let reason = phase.dead_end().expect("refused only at a dead end");
        let mut message = reason.to_owned();
        let _ = self.update_container(id, |r| {
            let c = r.container.as_mut().unwrap();
            if let Some(earlier) = c.last_error.as_ref().filter(|e| !e.starts_with(reason)) {
                message = format!("{reason} (earlier: {earlier})");
            } else if let Some(kept) = &c.last_error {
                message.clone_from(kept);
            }
            if c.intent == ContainerIntent::Run && r.status == AgentStatus::Created {
                c.dead_end = ContainerDeadEnd::of(phase);
                c.last_error = Some(message.clone());
            }
        });
        ContainerError::unavailable(message)
    }

    fn observe_container(
        &self,
        id: &AgentId,
        inspected: &Inspection,
    ) -> Result<(), ContainerError> {
        self.update_container(id, |record| {
            let c = record.container.as_mut().unwrap();
            c.id = Some(inspected.id.clone());
            if inspected.state != ContainerState::Created || !c.start_attempted {
                c.last_error = None;
            }
            // The engine's word on a run or an exit ends a dead end.
            if inspected.state != ContainerState::Created {
                c.dead_end = None;
            }
            let run = c.intent == ContainerIntent::Run;
            match inspected.state {
                // The engine's code says how it ended.
                ContainerState::Exited(code) => {
                    record.end_run(AgentStatus::Exited { code: Some(code) }, None)
                }
                ContainerState::Running if run => record.status = AgentStatus::Running,
                _ if !run => record.status = AgentStatus::Stopping,
                _ => record.status = AgentStatus::Created,
            }
        })
    }

    pub async fn container_logs(
        &self,
        record: AgentRecord,
        tail: usize,
    ) -> Result<String, ContainerError> {
        self.engine_call(record, move |b, r| {
            b.logs(r, if tail == 0 { 10000 } else { tail })
        })
        .await
    }
}

impl State {
    fn save_container_transition(&mut self, mut record: AgentRecord) -> Persisted {
        let Some(previous) = self.registry.get(&record.id).cloned() else {
            return Persisted::Skipped;
        };
        let now = Utc::now();
        let exited = previous.status.is_live() && !record.status.is_live();
        if record.status == AgentStatus::Running && record.started_at.is_none() {
            record.started_at = Some(now);
        }
        if exited {
            record.finished_at = Some(now);
        }
        record.last_seen = now;
        let released: Vec<Lease> = if exited {
            self.leases
                .all()
                .into_iter()
                .filter(|l| l.holder == record.id)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut journal = Vec::new();
        if exited {
            if !released.is_empty() {
                if let Some(entry) =
                    self.release_entry(&record.id, &released, None, SummarySource::Synthesised)
                {
                    journal.push(entry);
                }
            }
            if let Some(entry) = self.plain_entry(
                &record,
                JournalKind::Leave,
                format!("left ({})", record.status),
                SummarySource::Synthesised,
            ) {
                journal.push(entry);
            }
        }
        let mut kinds = vec![EventKind::ContainerUpdated {
            agent: record.id.clone(),
        }];
        if record.status != previous.status {
            match &record.status {
                AgentStatus::Running => kinds.push(EventKind::AgentStarted {
                    agent: record.id.clone(),
                    pid: None,
                }),
                AgentStatus::Stopping => kinds.push(EventKind::AgentStopping {
                    agent: record.id.clone(),
                    force: record.container.as_ref().unwrap().intent == ContainerIntent::Kill,
                }),
                _ if exited => kinds.push(EventKind::AgentExited {
                    agent: record.id.clone(),
                    status: record.status.clone(),
                    ending: record.ending,
                }),
                _ => {}
            }
        }
        kinds.extend(
            released
                .iter()
                .cloned()
                .map(|lease| EventKind::LeaseReleased { lease }),
        );
        let previous_journal_seq = self.journal_seq.clone();
        for entry in &mut journal {
            entry.seq = self.next_journal_seq(&entry.project);
            kinds.push(EventKind::JournalAppended {
                entry: entry.clone(),
            });
        }
        let events: Vec<_> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, now))
            .collect();
        let leases: Vec<_> = released.iter().map(|l| l.id.clone()).collect();
        let committed = self.commit(
            "container transition",
            events,
            |store, events| store.container_transition(&record, &leases, &journal, events),
            |state, _, ()| {
                *state.registry.get_mut(&record.id).unwrap() = record.clone();
                if exited {
                    state.leases.release_all(&record.id);
                }
                for entry in &journal {
                    state.cache_journal(entry.clone());
                }
            },
        );
        if committed != Persisted::Committed {
            self.journal_seq = previous_journal_seq;
        }
        committed
    }
}

impl Daemon {
    /// A fresh runner uses the parent's immutable image and a read-only checkout.
    /// Its persisted deadline survives client loss and daemon crashes.
    pub(super) async fn validate_container(
        self: &Arc<Self>,
        parent: AgentRecord,
        validation: &mut agentdocker_core::Validation,
        timeout_secs: u64,
    ) -> Result<(), String> {
        let mut spec = parent.spec.clone();
        spec.name = format!("validation-{}", validation.id);
        spec.isolate = false;
        spec.command = validation.command.clone();
        let mut runner = AgentRecord::new(spec, true, Utc::now());
        runner.project = parent.project.clone();
        runner.vcs = parent.vcs.clone();
        let mut container = parent.container.unwrap();
        container.name = format!("agentdocker-{}", runner.id);
        container.owner = AgentId::generate().to_string();
        container.id = None;
        container.intent = ContainerIntent::Run;
        container.start_attempted = false;
        container.create_attempted = false;
        container.last_error = None;
        container.dead_end = None;
        container.deadline = Some(Utc::now() + Duration::seconds(timeout_secs as i64));
        let workspace = container.workspace.as_mut().unwrap();
        workspace.read_only = true;
        workspace.access = None;
        runner.container = Some(container);
        let id = runner.id.clone();
        let response = self.launch_container(runner).await;
        if let Response::Error { message, .. } = response {
            return Err(message);
        }
        let mut poll = std::time::Duration::from_millis(100);
        loop {
            let record = self.current_container(&id).map_err(|e| e.to_string())?;
            if let AgentStatus::Exited { code } = record.status {
                let c = record.container.as_ref().unwrap();
                validation.exit_code = code;
                validation.container =
                    c.id.clone()
                        .map(|id| agentdocker_core::recovery::ValidationContainer {
                            agent: record.id.clone(),
                            id,
                        });
                validation.timed_out = c.intent == ContainerIntent::Kill;
                let logs = self
                    .container_logs(record, 10000)
                    .await
                    .map_err(|e| e.to_string())?;
                std::fs::write(&validation.log, logs).map_err(|e| e.to_string())?;
                return Ok(());
            }
            let remaining = record
                .container
                .as_ref()
                .unwrap()
                .deadline
                .map(|deadline| (deadline - Utc::now()).to_std().unwrap_or_default())
                .unwrap_or(poll);
            tokio::time::sleep(
                poll.min(remaining)
                    .max(std::time::Duration::from_millis(100)),
            )
            .await;
            poll = (poll * 2).min(std::time::Duration::from_secs(2));
            self.drive_container(id.clone(), false)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{ContainerEngine, ImageBuildSpec};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[derive(Default)]
    struct Fake {
        observed: Mutex<Option<Inspection>>,
        actions: Mutex<Vec<&'static str>>,
        /// Inspections asked for, kept apart from `actions`, which are the
        /// calls that change the engine.
        inspections: AtomicUsize,
        unavailable: AtomicBool,
        lost_create: AtomicBool,
        lost_start: AtomicBool,
        /// The start takes effect and only its reply is lost.
        lost_start_after_run: AtomicBool,
        /// The next start says it has arrived and waits to be let go.
        held_start: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        stop_stays_live: AtomicBool,
        invalid_transport: AtomicBool,
    }
    impl ContainerBackend for Fake {
        fn create(&self, _: &AgentRecord) -> Result<Inspection, ContainerError> {
            if self.invalid_transport.load(Ordering::SeqCst) {
                return Err(agentdocker_host::transport::TransportError {
                    code: ErrorCode::Invalid,
                    message: "relay ownership differs".into(),
                }
                .into());
            }
            lock(&self.actions).push("create");
            let inspection = Inspection {
                id: "b".repeat(64),
                state: ContainerState::Created,
            };
            *lock(&self.observed) = Some(inspection.clone());
            if self.lost_create.load(Ordering::SeqCst) {
                return Err(ContainerError::unavailable("lost create response".into()));
            }
            Ok(inspection)
        }
        fn inspect(&self, _: &AgentRecord) -> Result<Inspection, ContainerError> {
            self.inspections.fetch_add(1, Ordering::SeqCst);
            if self.invalid_transport.load(Ordering::SeqCst) {
                return Err(agentdocker_host::transport::TransportError {
                    code: ErrorCode::Invalid,
                    message: "relay ownership differs".into(),
                }
                .into());
            }
            if self.unavailable.load(Ordering::SeqCst) {
                return Err(ContainerError::unavailable("engine unreachable".into()));
            }
            lock(&self.observed).clone().ok_or_else(|| {
                ContainerError::unavailable("not found is not confirmed exit".into())
            })
        }
        fn start(&self, _: &AgentRecord) -> Result<(), ContainerError> {
            lock(&self.actions).push("start");
            let held = lock(&self.held_start).take();
            if let Some((arrived, release)) = held {
                arrived.send(()).unwrap();
                release.recv().unwrap();
            }
            if self.lost_start.load(Ordering::SeqCst) {
                return Err(ContainerError::unavailable("lost start response".into()));
            }
            lock(&self.observed).as_mut().unwrap().state = ContainerState::Running;
            if self.lost_start_after_run.load(Ordering::SeqCst) {
                return Err(ContainerError::unavailable("lost start response".into()));
            }
            Ok(())
        }
        fn stop(&self, _: &AgentRecord, force: bool) -> Result<(), ContainerError> {
            lock(&self.actions).push(if force { "kill" } else { "stop" });
            if !self.stop_stays_live.load(Ordering::SeqCst) {
                lock(&self.observed).as_mut().unwrap().state =
                    ContainerState::Exited(if force { 137 } else { 0 });
            }
            Ok(())
        }
        fn remove_created(&self, _: &AgentRecord) -> Result<(), ContainerError> {
            lock(&self.actions).push("remove_created");
            *lock(&self.observed) = None;
            Ok(())
        }
        fn logs(&self, _: &AgentRecord, _: usize) -> Result<String, ContainerError> {
            Ok("hello\n".into())
        }
    }
    fn open(dir: &Path, fake: Arc<Fake>) -> Arc<Daemon> {
        let mut daemon = Daemon::open(dir.into(), dir.join("sock")).unwrap();
        daemon.container_backend = fake;
        Arc::new(daemon)
    }
    fn seed(daemon: &Daemon) {
        let build = ImageBuild {
            id: "build".into(),
            spec: ImageBuildSpec {
                engine: ContainerEngine::Docker,
                connection: Some("pinned".into()),
                context: "/inputs".into(),
                recipe: "Containerfile".into(),
                timeout_secs: 60,
            },
            captured_at: Utc::now(),
            finished_at: Utc::now(),
            context_version: "context".into(),
            recipe_version: "recipe".into(),
            image_id: format!("sha256:{}", "a".repeat(64)),
            client_version: "test".into(),
            server_version: None,
            os: "linux".into(),
            architecture: "amd64".into(),
            variant: None,
        };
        lock(&daemon.state)
            .store
            .put_document("image_build", "build", &build)
            .unwrap();
    }
    async fn launch(daemon: &Arc<Daemon>, dir: &Path) -> Response {
        daemon
            .handle(Request::RunContainer {
                options: Default::default(),
                spec: AgentSpec {
                    name: "worker".into(),
                    command: vec!["sh".into()],
                    workdir: Some(dir.into()),
                    ..AgentSpec::default()
                },
                build: "build".into(),
            })
            .await
    }
    fn retained(daemon: &Daemon) -> AgentRecord {
        lock(&daemon.state).registry.live().next().unwrap().clone()
    }
    async fn claim(daemon: &Arc<Daemon>, record: &AgentRecord) -> Lease {
        let Response::Lease { lease } = daemon
            .handle(Request::Claim {
                agent: record.id.to_string(),
                resource: "task:protected".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 600,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await
        else {
            panic!("claim failed")
        };
        lease
    }

    #[tokio::test]
    async fn run_policy_blocks_creation_and_a_lost_create_cannot_bypass_a_new_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let path = daemon.home.join("policy.toml");
        std::fs::write(&path, "[[rule]]\ndeny = [\"run:**\"]\n").unwrap();
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        assert!(lock(&fake.actions).is_empty());
        assert_eq!(lock(&daemon.state).registry.len(), 0);
        std::fs::remove_file(&path).unwrap();
        fake.lost_create.store(true, Ordering::SeqCst);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let record = retained(&daemon);
        std::fs::write(&path, "[[rule]]\ndeny = [\"run:**\"]\n").unwrap();
        let error = daemon
            .drive_container(record.id.clone(), false)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Forbidden);
        assert_eq!(
            daemon
                .container_record(&record.id)
                .unwrap()
                .container
                .unwrap()
                .intent,
            ContainerIntent::Stop
        );
        assert_eq!(*lock(&fake.actions), vec!["create"]);
        daemon
            .drive_container(record.id.clone(), false)
            .await
            .unwrap();
        assert!(
            !daemon
                .container_record(&record.id)
                .unwrap()
                .status
                .is_live()
        );
        assert!(!lock(&fake.actions).contains(&"start"));
    }

    #[tokio::test]
    async fn transport_validation_errors_keep_their_code_and_writer_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        fake.invalid_transport.store(true, Ordering::SeqCst);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        let failed = retained(&daemon);
        assert!(failed.container.unwrap().create_attempted);

        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Agent { .. }
        ));
        let record = retained(&daemon);
        let held = claim(&daemon, &record).await;
        fake.invalid_transport.store(true, Ordering::SeqCst);
        assert!(matches!(
            daemon.stop_agent(record.id.as_str(), true).await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        assert!(retained(&daemon).status.is_live());
        assert!(
            lock(&daemon.state)
                .leases
                .all()
                .iter()
                .any(|l| l.id == held.id)
        );
        assert!(!lock(&fake.actions).contains(&"kill"));
    }

    #[tokio::test]
    async fn partial_host_preparation_rolls_back_before_registration() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let checkout = tmp.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let home = tmp.path().join("state");
        let fake = Arc::new(Fake::default());
        let daemon = open(&home, fake.clone());
        seed(&daemon);
        std::fs::write(home.join("sock"), "fixture control path").unwrap();
        daemon.restricted_listening(home.join("restricted.sock"));
        let response = daemon
            .run_container(
                AgentSpec {
                    name: "bad-preparation".into(),
                    workdir: Some(checkout),
                    command: vec!["sh".into()],
                    ..Default::default()
                },
                "build".into(),
                ContainerRunOptions {
                    mount_checkout: true,
                    podman_machine: Some("wrong-engine".into()),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            response,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        assert!(lock(&fake.actions).is_empty());
        assert_eq!(lock(&daemon.state).registry.live().count(), 0);
        assert!(!agentdocker_core::paths::workspace_dir(&home).exists());
    }

    #[tokio::test]
    async fn workspace_grant_distinguishes_stopped_endpoint_from_write_failure() {
        use agentdocker_core::container::{ContainerWorkspace, WorkspaceAccess};
        let tmp = tempfile::tempdir().unwrap();
        let daemon = open(tmp.path(), Arc::new(Fake::default()));
        seed(&daemon);
        let Response::Agent { agent: mut record } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        assert_eq!(
            daemon.workspace_grant(&mut record).unwrap_err().code,
            ErrorCode::Unavailable
        );
        daemon.restricted_listening(tmp.path().join("restricted.sock"));
        record.container.as_mut().unwrap().workspace = Some(ContainerWorkspace {
            checkout: tmp.path().into(),
            git: None,
            user: "1000:1000".into(),
            keep_id: false,
            read_only: false,
            access: Some(WorkspaceAccess {
                directory: tmp.path().join("missing"),
                socket_directory: tmp.path().join("missing"),
                grant: String::new(),
                vm: None,
                relay: None,
            }),
        });
        assert_eq!(
            daemon.workspace_grant(&mut record).unwrap_err().code,
            ErrorCode::StorageUnavailable
        );
    }

    #[tokio::test]
    async fn unavailable_endpoint_refuses_mounted_launch_before_engine_or_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        daemon.restricted_unavailable("test endpoint stopped".into());
        let response = daemon
            .run_container(
                AgentSpec {
                    name: "worker".into(),
                    command: vec!["sh".into()],
                    workdir: Some(tmp.path().into()),
                    ..Default::default()
                },
                "build".into(),
                ContainerRunOptions {
                    mount_checkout: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            response,
            Response::Error {
                code: ErrorCode::Unavailable,
                ..
            }
        ));
        assert!(lock(&fake.actions).is_empty());
        assert_eq!(lock(&daemon.state).registry.live().count(), 0);
        assert!(!agentdocker_core::paths::workspace_dir(tmp.path()).exists());
        assert!(matches!(
            daemon.handle(Request::Ping).await,
            Response::Pong { .. }
        ));
    }

    #[tokio::test]
    async fn preparation_failure_can_stop_without_inventing_engine_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        // Restore the durable boundary before any create attempt; no engine object exists.
        *lock(&fake.observed) = None;
        lock(&fake.actions).clear();
        daemon
            .update_container(&agent.id, |r| {
                r.status = AgentStatus::Created;
                let c = r.container.as_mut().unwrap();
                c.create_attempted = false;
                c.start_attempted = false;
                c.id = None;
            })
            .unwrap();
        daemon.request_container_stop(&agent.id, false).unwrap();
        daemon
            .drive_container(agent.id.clone(), false)
            .await
            .unwrap();
        assert_eq!(
            daemon.container_record(&agent.id).unwrap().status,
            AgentStatus::Exited { code: None }
        );
        assert!(
            lock(&fake.actions).is_empty(),
            "nothing may be inspected or signaled before a create attempt"
        );
        let mut legacy = serde_json::to_value(agent.container.unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("create_attempted");
        assert!(
            serde_json::from_value::<ManagedContainer>(legacy)
                .unwrap()
                .create_attempted
        );
    }

    #[tokio::test]
    async fn recovered_validation_deadline_kills_the_owned_runner() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        daemon
            .update_container(&agent.id, |r| {
                r.container.as_mut().unwrap().deadline = Some(Utc::now() - Duration::seconds(1))
            })
            .unwrap();
        drop(daemon);
        let recovered = open(tmp.path(), fake.clone());
        recovered
            .drive_container(agent.id.clone(), false)
            .await
            .unwrap();
        let record = recovered.container_record(&agent.id).unwrap();
        assert_eq!(record.status, AgentStatus::Exited { code: Some(137) });
        assert_eq!(record.container.unwrap().intent, ContainerIntent::Kill);
        assert!(lock(&fake.actions).contains(&"kill"));
    }

    #[tokio::test]
    async fn daemon_restart_and_engine_outage_retain_container_and_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        assert_eq!(agent.status, AgentStatus::Running);
        assert_eq!(agent.pid, None);
        let lease = claim(&daemon, &agent).await;
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        daemon.check_liveness();
        fake.unavailable.store(true, Ordering::SeqCst);
        assert!(
            daemon
                .drive_container(agent.id.clone(), false)
                .await
                .is_err()
        );
        assert_eq!(retained(&daemon).status, AgentStatus::Running);
        assert_eq!(lock(&daemon.state).leases.all()[0].id, lease.id);
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
        fake.unavailable.store(false, Ordering::SeqCst);
        let Response::Agent { agent: stopped } = daemon.stop_agent(agent.id.as_str(), true).await
        else {
            panic!()
        };
        assert_eq!(stopped.status, AgentStatus::Exited { code: Some(137) });
        assert!(lock(&daemon.state).leases.all().is_empty());
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start", "kill"]);
        drop(daemon);
        assert!(lock(&open(tmp.path(), fake).state).leases.all().is_empty());
    }

    #[tokio::test]
    async fn lost_create_response_recovers_by_name_without_second_create() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_create.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let pending = retained(&daemon);
        assert!(pending.container.as_ref().unwrap().id.is_none());
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        assert_eq!(retained(&daemon).status, AgentStatus::Created);
        daemon.drive_container(pending.id, false).await.unwrap();
        assert_eq!(retained(&daemon).status, AgentStatus::Running);
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
    }

    #[tokio::test]
    async fn uncertain_start_is_never_retried_and_created_stop_removes_exact_container() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_start.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let pending = retained(&daemon);
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        for _ in 0..2 {
            assert!(
                daemon
                    .drive_container(pending.id.clone(), false)
                    .await
                    .is_err()
            );
        }
        // Inspected and refused, each time: not failed, still live (only an
        // exit releases what it holds), and shown at its dead end rather
        // than as created.
        let refused = retained(&daemon);
        assert_eq!(refused.status, AgentStatus::Created);
        assert!(daemon.is_live(&pending.id));
        assert_eq!(
            refused.container_dead_end(),
            Some(ContainerDeadEnd::StartUnknown)
        );
        assert_eq!(fake.inspections.load(Ordering::SeqCst), 2);
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
        // The stop is the way out, and the dead end goes with its intent.
        daemon.request_container_stop(&pending.id, false).unwrap();
        assert_eq!(retained(&daemon).container.unwrap().dead_end, None);
        let Response::Agent { agent } = daemon.stop_agent(pending.id.as_str(), false).await else {
            panic!()
        };
        assert!(!agent.status.is_live());
        // Removed never started.
        assert_eq!(agent.ending, Some(agentdocker_core::RunEnd::NeverStarted));
        assert_eq!(lock(&fake.actions).last(), Some(&"remove_created"));
        assert!(lock(&daemon.state).leases.all().is_empty());
    }

    #[tokio::test]
    async fn stop_response_is_not_exit_and_restart_uses_new_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        claim(&daemon, &agent).await;
        fake.stop_stays_live.store(true, Ordering::SeqCst);
        let Response::Agent { agent: stopping } = daemon.stop_agent(agent.id.as_str(), false).await
        else {
            panic!()
        };
        assert_eq!(stopping.status, AgentStatus::Stopping);
        assert!(!lock(&daemon.state).leases.all().is_empty());
        assert!(matches!(
            daemon.restart_container(agent.id.as_str()).await,
            Response::Error {
                code: ErrorCode::Conflict,
                ..
            }
        ));
        assert_eq!(
            lock(&fake.actions)
                .iter()
                .filter(|op| **op == "create")
                .count(),
            1
        );
        fake.stop_stays_live.store(false, Ordering::SeqCst);
        let Response::Agent { agent: replacement } =
            daemon.restart_container(agent.id.as_str()).await
        else {
            panic!()
        };
        assert_ne!(replacement.id, agent.id);
        assert_eq!(
            replacement.container.as_ref().unwrap().image_id,
            agent.container.as_ref().unwrap().image_id
        );
        assert_ne!(
            replacement.container.as_ref().unwrap().owner,
            agent.container.as_ref().unwrap().owner
        );
        assert!(lock(&daemon.state).leases.all().is_empty());
    }

    #[tokio::test]
    async fn failed_exit_commit_publishes_nothing_and_retains_protection_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        let lease = claim(&daemon, &agent).await;
        let mut events = daemon.subscribe_events();
        lock(&daemon.state)
            .store
            .reject_event_for_test("agent_exited");
        lock(&fake.observed).as_mut().unwrap().state = ContainerState::Exited(0);
        assert!(
            daemon
                .drive_container(agent.id.clone(), false)
                .await
                .is_err()
        );
        assert!(events.try_recv().is_err());
        assert_eq!(retained(&daemon).status, AgentStatus::Running);
        drop(daemon);
        let daemon = open(tmp.path(), fake);
        assert_eq!(retained(&daemon).status, AgentStatus::Running);
        assert_eq!(lock(&daemon.state).leases.all()[0].id, lease.id);
    }

    #[tokio::test]
    async fn stop_intent_must_commit_before_signaling_and_survives_an_outage() {
        for reject in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let fake = Arc::new(Fake::default());
            let daemon = open(tmp.path(), fake.clone());
            seed(&daemon);
            let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
                panic!()
            };
            claim(&daemon, &agent).await;
            if reject {
                lock(&daemon.state)
                    .store
                    .reject_event_for_test("container_updated");
            } else {
                fake.unavailable.store(true, Ordering::SeqCst);
            }
            assert!(matches!(
                daemon.stop_agent(agent.id.as_str(), true).await,
                Response::Error { .. }
            ));
            assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
            drop(daemon);
            let daemon = open(tmp.path(), fake.clone());
            let recovered = retained(&daemon);
            assert_eq!(
                recovered.container.unwrap().intent,
                if reject {
                    ContainerIntent::Run
                } else {
                    ContainerIntent::Kill
                }
            );
            assert!(!lock(&daemon.state).leases.all().is_empty());
            if !reject {
                fake.unavailable.store(false, Ordering::SeqCst);
                daemon
                    .drive_container(agent.id.clone(), false)
                    .await
                    .unwrap();
                assert!(!daemon.is_live(&agent.id));
                assert_eq!(lock(&fake.actions).last(), Some(&"kill"));
            }
        }
    }

    #[tokio::test]
    async fn fenced_container_updates_are_refused_without_state_or_engine_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        let before = daemon.container_record(&agent.id).unwrap();
        daemon.offer_transfer(4242).unwrap();
        let mut events = daemon.subscribe_events();
        let error = daemon.request_container_stop(&agent.id, true).unwrap_err();
        assert_eq!(error.code, ErrorCode::Transferring);
        assert_eq!(daemon.container_record(&agent.id).unwrap(), before);
        assert_eq!(
            lock(&daemon.state).store.load_agents().unwrap(),
            vec![before.clone()]
        );
        assert!(events.try_recv().is_err());
        let error = daemon
            .drive_container(agent.id.clone(), false)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Transferring);
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
        assert!(daemon.abort_transfer("container trial"));
        daemon.request_container_stop(&agent.id, true).unwrap();
        daemon
            .drive_container(agent.id.clone(), false)
            .await
            .unwrap();
        assert!(!daemon.is_live(&agent.id));
        assert_eq!(lock(&fake.actions).last(), Some(&"kill"));
    }

    #[tokio::test]
    async fn reconciliation_waits_for_capacity_instead_of_skipping_the_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        let Response::Agent { agent } = launch(&daemon, tmp.path()).await else {
            panic!()
        };
        let held = daemon
            .container_slots
            .clone()
            .acquire_many_owned(8)
            .await
            .unwrap();
        lock(&fake.observed).as_mut().unwrap().state = ContainerState::Exited(0);
        let worker = daemon.clone();
        let id = agent.id.clone();
        let task = tokio::spawn(async move { worker.drive_container(id, false).await });
        tokio::task::yield_now().await;
        assert!(lock(&daemon.state).container_busy.contains(&agent.id));
        assert!(!task.is_finished());
        let refused = daemon.offer_transfer(4242).unwrap_err();
        assert!(matches!(
            *refused,
            Response::Error {
                code: ErrorCode::Backpressure,
                ..
            }
        ));
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!daemon.is_live(&agent.id));
    }

    /// A start refused as uncertain stays shown as one through a failed
    /// inspection, whose error takes `last_error`; only the engine's word
    /// that it runs ends it. The earlier error is quoted once, never nested.
    #[tokio::test]
    async fn a_dead_end_outlasts_a_failed_inspection_until_the_engine_says_it_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_start.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let id = retained(&daemon).id;
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        let reason = ContainerPhase::StartUnknown.dead_end().unwrap();
        for _ in 0..2 {
            let message = daemon
                .drive_container(id.clone(), false)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(message, format!("{reason} (earlier: lost start response)"));
            let record = retained(&daemon);
            assert_eq!(
                record.container_dead_end(),
                Some(ContainerDeadEnd::StartUnknown)
            );
            assert_eq!(record.container.unwrap().last_error, Some(message));
        }
        fake.unavailable.store(true, Ordering::SeqCst);
        daemon.drive_container(id.clone(), false).await.unwrap_err();
        let record = retained(&daemon);
        assert_eq!(
            record.container.as_ref().unwrap().last_error.as_deref(),
            Some("engine unreachable")
        );
        assert_eq!(
            record.container_dead_end(),
            Some(ContainerDeadEnd::StartUnknown)
        );
        // Back, the engine says the lost start did take effect.
        fake.unavailable.store(false, Ordering::SeqCst);
        lock(&fake.observed).as_mut().unwrap().state = ContainerState::Running;
        daemon.drive_container(id.clone(), false).await.unwrap();
        let record = retained(&daemon);
        assert_eq!(record.status, AgentStatus::Running);
        let c = record.container.unwrap();
        assert_eq!((c.dead_end, c.last_error), (None, None));
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
    }

    /// A start whose reply is lost after the engine began the run is found
    /// running by the next drive: no dead end, no second start.
    #[tokio::test]
    async fn a_start_reply_lost_after_the_run_began_is_found_running() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_start_after_run.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let pending = retained(&daemon);
        assert_eq!(pending.status, AgentStatus::Created);
        assert!(pending.container.as_ref().unwrap().start_attempted);
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        daemon
            .drive_container(pending.id.clone(), false)
            .await
            .unwrap();
        let record = retained(&daemon);
        assert_eq!(record.status, AgentStatus::Running);
        let c = record.container.unwrap();
        assert_eq!((c.dead_end, c.last_error), (None, None));
        assert_eq!(fake.inspections.load(Ordering::SeqCst), 1);
        assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
    }

    /// After a launch lost its create reply, the recovery's own first
    /// start, held at the engine, is never taken for an uncertain one: no
    /// dead end while it is under way, and a drive meanwhile does nothing.
    /// If its reply is lost too, the next drive refuses it and never
    /// starts it again.
    #[tokio::test]
    async fn a_recovery_first_start_in_flight_is_never_a_dead_end() {
        for lost in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let fake = Arc::new(Fake::default());
            fake.lost_create.store(true, Ordering::SeqCst);
            let daemon = open(tmp.path(), fake.clone());
            seed(&daemon);
            assert!(matches!(
                launch(&daemon, tmp.path()).await,
                Response::Error { .. }
            ));
            let id = retained(&daemon).id;
            fake.lost_start.store(lost, Ordering::SeqCst);
            let (arrived, arrival) = mpsc::channel();
            let (release, released) = mpsc::channel();
            *lock(&fake.held_start) = Some((arrived, released));
            let worker = daemon.clone();
            let recovery = tokio::spawn({
                let id = id.clone();
                async move { worker.drive_container(id, false).await }
            });
            tokio::task::spawn_blocking(move || {
                arrival.recv_timeout(std::time::Duration::from_secs(5))
            })
            .await
            .unwrap()
            .unwrap();
            let held = retained(&daemon);
            assert_eq!(held.status, AgentStatus::Created);
            assert!(held.container.as_ref().unwrap().start_attempted);
            assert_eq!(held.container.as_ref().unwrap().dead_end, None);
            // A drive meanwhile, as the reconcile pass may begin, leaves
            // the agent to the one under way.
            daemon.drive_container(id.clone(), false).await.unwrap();
            assert_eq!(retained(&daemon).container.unwrap().dead_end, None);
            release.send(()).unwrap();
            let finished = tokio::time::timeout(std::time::Duration::from_secs(5), recovery)
                .await
                .unwrap()
                .unwrap();
            let record = retained(&daemon);
            assert_eq!(record.container.as_ref().unwrap().dead_end, None);
            if lost {
                assert!(finished.is_err());
                let message = daemon
                    .drive_container(id.clone(), false)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    message.starts_with(ContainerPhase::StartUnknown.dead_end().unwrap()),
                    "{message}"
                );
                assert_eq!(
                    retained(&daemon).container_dead_end(),
                    Some(ContainerDeadEnd::StartUnknown)
                );
            } else {
                finished.unwrap();
                assert_eq!(record.status, AgentStatus::Running);
                assert_eq!(record.container.unwrap().last_error, None);
            }
            assert_eq!(lock(&fake.actions).as_slice(), ["create", "start"]);
        }
    }

    /// A preparation recovery finds unfinished is refused without creating
    /// or inspecting anything, kept as a dead end, and a stop retires it.
    #[tokio::test]
    async fn an_abandoned_preparation_is_refused_and_a_stop_retires_it() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_create.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let id = retained(&daemon).id;
        // As if the launch had ended before it wrote that it creates.
        daemon
            .update_container(&id, |r| {
                r.container.as_mut().unwrap().create_attempted = false
            })
            .unwrap();
        *lock(&fake.observed) = None;
        lock(&fake.actions).clear();
        drop(daemon);
        let daemon = open(tmp.path(), fake.clone());
        let reason = ContainerPhase::PrepareAbandoned.dead_end().unwrap();
        for _ in 0..2 {
            let message = daemon
                .drive_container(id.clone(), false)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(message, format!("{reason} (earlier: lost create response)"));
            assert_eq!(
                retained(&daemon).container_dead_end(),
                Some(ContainerDeadEnd::PrepareAbandoned)
            );
        }
        assert!(lock(&fake.actions).is_empty());
        assert_eq!(fake.inspections.load(Ordering::SeqCst), 0);
        let Response::Agent { agent } = daemon.stop_agent(id.as_str(), false).await else {
            panic!()
        };
        assert_eq!(agent.status, AgentStatus::Exited { code: None });
        // Nothing was created, so nothing of it ran.
        assert_eq!(agent.ending, Some(agentdocker_core::RunEnd::NeverStarted));
        assert_eq!(agent.container.unwrap().dead_end, None);
        assert!(lock(&fake.actions).is_empty());
    }

    /// A stop committed after the drive read the record wins: the refusal
    /// reads the record as it stands and leaves no dead end on it.
    #[tokio::test]
    async fn a_stop_that_wins_keeps_no_dead_end() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        fake.lost_start.store(true, Ordering::SeqCst);
        let daemon = open(tmp.path(), fake.clone());
        seed(&daemon);
        assert!(matches!(
            launch(&daemon, tmp.path()).await,
            Response::Error { .. }
        ));
        let read = retained(&daemon);
        let c = read.container.as_ref().unwrap();
        assert_eq!(
            ContainerPhase::of(&read.status, c, false),
            ContainerPhase::StartUnknown
        );
        daemon.request_container_stop(&read.id, false).unwrap();
        let error = daemon.refuse_at(&read.id, ContainerPhase::StartUnknown);
        assert!(
            error
                .to_string()
                .starts_with(ContainerPhase::StartUnknown.dead_end().unwrap())
        );
        let record = retained(&daemon);
        assert_eq!(record.status, AgentStatus::Stopping);
        let c = record.container.unwrap();
        assert_eq!(c.intent, ContainerIntent::Stop);
        assert_eq!(c.dead_end, None);
        assert_eq!(c.last_error.as_deref(), Some("lost start response"));
    }
}
