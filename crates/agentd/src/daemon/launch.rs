use super::*;

/// Removes an agent from [`State::launching`] on drop so a finished, failed,
/// timed-out, or cancelled `launch()` never leaves a `Created` record blocking
/// live-session duplicate checks.
struct LaunchingGuard {
    daemon: Arc<Daemon>,
    id: AgentId,
}

impl Drop for LaunchingGuard {
    fn drop(&mut self) {
        lock(&self.daemon.state).launching.remove(&self.id);
    }
}

impl State {
    /// The terminal grant is one-shot. No lookup by conversation, no alias
    /// merge. Claude execs in place, agy is the PTY front end's child, and
    /// the Codex TUI is a child of the front end's lifetime helper.
    fn bind_terminal(
        &mut self,
        registration: &AgentRecord,
        authorized: Option<&acting::Authorized>,
    ) -> Option<Response> {
        let (pid, birth) = registration.pid.zip(registration.process_started_at)?;
        let mut record = self
            .registry
            .live()
            .find(|a| {
                if !a.terminal_reconnect {
                    return false;
                }
                if a.pid == Some(pid) && a.process_started_at == Some(birth) {
                    return true;
                }
                if a.status != AgentStatus::Created || a.spec.runtime == "claude-code" {
                    return false;
                }
                let Some((parent, born)) = procinfo::parent_and_birth(pid) else {
                    return false;
                };
                if born != birth {
                    return false;
                }
                match a.spec.runtime.as_str() {
                    "antigravity" => Some(parent) == a.pid,
                    "codex" => a.pid.is_some_and(|front| {
                        procinfo::parent_and_birth(parent).is_some_and(|(ppid, _)| ppid == front)
                            && procinfo::executable_path_of(parent).is_ok_and(|path| {
                                procinfo::executable_path_of(front).ok() == Some(path)
                            })
                    }),
                    _ => false,
                }
            })?
            .clone();
        if let Some(refusal) = authorized.and_then(|a| a.join_refusal(&record)) {
            return Some(refusal);
        }
        let starting = record.status == AgentStatus::Created;
        let session = registration
            .spec
            .labels
            .get("session_id")
            .filter(|s| !s.is_empty());
        let selected = agentdocker_core::identity::resumed_session_id(&record);
        let same_checkout = registration.spec.workdir == record.spec.workdir;
        let claude_resume = starting
            && record.spec.runtime == "claude-code"
            && registration
                .spec
                .labels
                .get("via")
                .is_some_and(|v| v == "hook")
            && registration
                .spec
                .labels
                .get("source")
                .is_some_and(|v| v == "resume");
        // A wrapper is the reservation holder, never the terminal provider.
        // The native Codex launcher also has an app-server child alongside
        // the TUI. Only the latter was launched with this resume selector.
        let wrong_provider = starting
            && match record.spec.runtime.as_str() {
                "claude-code" => record.pid != Some(pid),
                "antigravity" => record.pid == Some(pid),
                "codex" => {
                    record.pid == Some(pid)
                        || !procinfo::arguments(pid).is_some_and(|args| {
                            args.windows(2)
                                .any(|p| p[0] == "resume" && Some(p[1].as_str()) == selected)
                                && args.iter().any(|arg| arg == "--remote")
                        })
                }
                _ => true,
            };
        if wrong_provider
            || record.spec.runtime != registration.spec.runtime
            || record.project.as_ref().map(ProjectRef::id)
                != registration.project.as_ref().map(ProjectRef::id)
            || (!same_checkout && (starting || session.is_none()))
            || !record
                .pid
                .is_some_and(|p| verified_live_process(p, record.process_started_at))
            || !verified_live_process(pid, Some(birth))
            || session.is_some_and(|s| {
                !agentdocker_core::identity::plain_session_id(s)
                    || (!claude_resume && selected != Some(s.as_str()))
            })
        {
            return Some(Response::error(
                ErrorCode::Conflict,
                "the registering process does not match the terminal session. Check agentdocker ps --all",
            ));
        }
        // Sessionless transports can find the reserved identity. They cannot
        // pick a conversation on behalf of the provider.
        let Some(session) = session.filter(|_| starting) else {
            return Some(Response::Agent { agent: record });
        };
        if let Some(refusal) = self.removal_refuses_record(&record) {
            return Some(refusal);
        }
        if let Some(project) = record.project.as_ref()
            && let Some(refusal) = self.live_session_conflict(
                &record.spec.runtime,
                &project.id(),
                session,
                Some(&record.id),
                Some(pid),
            )
        {
            return Some(refusal);
        }
        let now = Utc::now();
        record.pid = Some(pid);
        record.process_started_at = Some(birth);
        record.started_at = Some(now);
        record.last_seen = now;
        record.status = AgentStatus::Running;
        record.terminal = registration.terminal.clone();
        record.session = registration.session.clone();
        record
            .spec
            .labels
            .insert("session_id".into(), session.clone());
        record.conversation = Some(session.clone());
        if record.spec.runtime == "codex" {
            // The validated relaunch plan describes a bridge. This provider
            // actually runs in a native terminal, with its own receiver.
            record.spec.command = registration.spec.command.clone();
            record.spec.env = registration.spec.env.clone();
        }
        let event = Event::new(
            EventKind::AgentStarted {
                agent: record.id.clone(),
                pid: record.pid,
            },
            now,
        );
        if self.commit(
            "terminal registration",
            vec![event],
            |store, events| store.agent_transition_events(&record, events),
            |state, _, ()| {
                *state
                    .registry
                    .get_mut(&record.id)
                    .expect("terminal launch retained") = record.clone();
            },
        ) != Persisted::Committed
        {
            return Some(self.write_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::Unavailable,
                    "terminal registration could not be saved",
                )
            }));
        }
        if record.spec.runtime == "antigravity" {
            self.arm_own_launch(&record.id, agentdocker_core::agent::STANDBY_LAUNCH_SECS);
            record = self
                .registry
                .get(&record.id)
                .expect("terminal launch retained")
                .clone();
        }
        Some(Response::Agent { agent: record })
    }
}

impl Daemon {
    pub(super) async fn run(self: &Arc<Self>, spec: AgentSpec) -> Response {
        self.run_trusting(spec, false).await
    }

    /// [`Self::run`], where `trust_worktree` says that the worktree an
    /// isolated Antigravity CLI launch is given here is trusted for its
    /// session: a card start's, made from a project agy already trusts.
    pub(super) async fn run_trusting(
        self: &Arc<Self>,
        spec: AgentSpec,
        trust_worktree: bool,
    ) -> Response {
        let mut spec = spec;
        if let Err(refusal) = held_to_command(&mut spec) {
            return *refusal;
        }
        if spec.allow_agentdocker_tools && spec.runtime != "antigravity" {
            return Response::error(
                ErrorCode::Invalid,
                "only an Antigravity CLI launch takes allow_agentdocker_tools",
            );
        }
        // A pane is somebody else's to own, so that path registers what
        // tmux starts rather than supervising a child of ours.
        if spec.in_pane {
            if let Err(refusal) = self.antigravity_session_command(&spec, None, &spec.command) {
                return *refusal;
            }
            return self.run_in_pane(spec).await;
        }
        if spec.command.first().is_none_or(String::is_empty) {
            return Response::error(ErrorCode::Invalid, "run needs a nonempty command");
        }
        let mut record = AgentRecord::new(spec, true, Utc::now());
        if let Err(response) = self.admit_run(&mut record).await {
            return *response;
        }
        if record.spec.isolate {
            match self.isolate(&record).await {
                Ok(path) => {
                    record.spec.workdir = Some(path.clone());
                }
                Err(response) => return *response,
            }
        }
        record.trust_worktree = trust_worktree && record.spec.isolate;
        let worktree = record
            .trust_worktree
            .then_some(record.spec.workdir.as_deref())
            .flatten();
        // Validate before inserting the record so refusals leave no record
        // or worktree; the `--settings` flag itself is built fresh at each
        // spawn so `spec.command` stays as given and relaunches see edits.
        if let Err(refusal) =
            self.antigravity_session_command(&record.spec, worktree, &record.spec.command)
        {
            self.cleanup_isolate(&record).await;
            return *refusal;
        }
        let project = self.project_for(record.spec.workdir.clone(), true).await;
        let vcs = Self::vcs_for(record.spec.workdir.clone()).await;
        record.project = project;
        record.vcs = vcs;
        self.check_registration_liveness(&record);
        let (inserted, launching) = {
            let mut state = lock(&self.state);
            let inserted = state.insert_record(record.clone());
            let launching = match &inserted {
                Response::Agent { agent }
                    if agent.managed && agent.status == AgentStatus::Created =>
                {
                    state.launching.insert(agent.id.clone(), Instant::now());
                    Some(LaunchingGuard {
                        daemon: self.clone(),
                        id: agent.id.clone(),
                    })
                }
                _ => None,
            };
            (inserted, launching)
        };
        let _launching = launching;
        let record = match inserted {
            Response::Agent { agent } => agent,
            other => {
                self.cleanup_isolate(&record).await;
                return other;
            }
        };
        self.launch(record).await
    }

    /// Bring an ended session back supervised or in a person's terminal, under
    /// its own record: the same id, queue, aliases and everything else,
    /// under the selected ownership. The launch is checked against the record by the
    /// pure rule ([`agentdocker_core::identity::relaunch_check`]); here
    /// the host's facts are added — the old process must be gone, nothing
    /// may be subscribed on the record — and the record's return is
    /// committed (`session_relaunched`) before anything is spawned, so a
    /// launch that fails leaves an ended record with its queue and no
    /// second live process.
    pub(super) async fn resume_session(
        self: &Arc<Self>,
        reference: &str,
        spec: AgentSpec,
        terminal: Option<agentdocker_core::ProcessIdentity>,
    ) -> Response {
        // The server alone sets this label after tracing the socket peer.
        if self.person_check
            && terminal.is_some()
            && spec
                .labels
                .get(agentdocker_core::agent::LAUNCHED_BY_LABEL)
                .map(String::as_str)
                != Some(agentdocker_core::HUMAN)
        {
            return Response::error(
                ErrorCode::Forbidden,
                "only the person can bring a session into their terminal. Run agentdocker reconnect from your own terminal",
            );
        }
        if spec.command.first().is_none_or(String::is_empty) {
            return Response::error(ErrorCode::Invalid, "a relaunch needs a nonempty command");
        }
        if spec.allow_agentdocker_tools && spec.runtime != "antigravity" {
            return Response::error(
                ErrorCode::Invalid,
                "only an Antigravity CLI launch takes allow_agentdocker_tools",
            );
        }
        // The checkout as the record spells it: canonical, existing.
        let mut spec = spec;
        if let Err(refusal) = held_to_command(&mut spec) {
            return *refusal;
        }
        if let Some(workdir) = spec.workdir.take() {
            let resolved = tokio::task::spawn_blocking(move || {
                let path = std::fs::canonicalize(&workdir)?;
                if !path.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "working directory is not a directory",
                    ));
                }
                Ok(path)
            })
            .await;
            match resolved {
                Ok(Ok(path)) => spec.workdir = Some(path),
                Ok(Err(error)) => {
                    return Response::error(
                        ErrorCode::Invalid,
                        format!("the relaunch's checkout is unusable: {error}"),
                    );
                }
                Err(_) => {
                    return Response::error(
                        ErrorCode::Internal,
                        "checkout resolution did not complete",
                    );
                }
            }
        }
        // What the record must satisfy, checked now and again at the
        // commit: the pure rule, no other live session holding the same
        // conversation, nobody subscribed, the old process (and any bound
        // controller/provider/restart) gone in fact, and for Codex no pending
        // delivery ledger entry left unresolved.
        let launch = spec.clone();
        let home = self.home.clone();
        let refusal = |state: &State, record: &AgentRecord| -> Option<Response> {
            if record.status.is_live()
                && agentdocker_core::readiness::claude_awaits_channel_consent(record)
            {
                return Some(Response::error(
                    ErrorCode::Invalid,
                    agentdocker_core::readiness::claude_prompt_for(record),
                ));
            }
            if let Some(peer) = &terminal {
                let blocked = if record.id.as_str() != reference {
                    Some("the selected identity changed")
                } else if !verified_live_process(peer.pid, Some(peer.started_at)) {
                    Some("the terminal launcher has gone away")
                } else if record.status.is_live() {
                    Some("the session is still running")
                } else if state.launching.contains_key(&record.id) {
                    Some("the session is starting")
                } else if state.pending_restarts.contains_key(&record.id) {
                    Some("the session is restarting")
                } else if state.supervised.contains_key(&record.id) {
                    Some("the previous supervisor is still attached")
                } else if record.owner.as_ref().is_some_and(supervisor::owner_alive) {
                    Some("the previous supervisor is still running")
                } else if record.process_group.is_some_and(supervisor::group_exists) {
                    Some("the previous process group is still running")
                } else if record
                    .pid
                    .is_some_and(|pid| verified_live_process(pid, record.process_started_at))
                {
                    Some("the previous process is still running")
                } else if state.registry.live().any(|a| {
                    a.pid == Some(peer.pid) && a.process_started_at == Some(peer.started_at)
                }) {
                    Some("that terminal process already belongs to a session")
                } else {
                    None
                };
                if let Some(reason) = blocked {
                    return Some(Response::error(
                        ErrorCode::Conflict,
                        format!(
                            "{reason}. Check agentdocker ps --all before running agentdocker reconnect {}",
                            record.id
                        ),
                    ));
                }
            }
            if let Err(reason) = agentdocker_core::identity::relaunch_check(record, &launch) {
                return Some(Response::error(ErrorCode::Invalid, reason));
            }
            if let Some(holder) =
                agentdocker_core::identity::live_conversation_holder(record, state.registry.all())
                && if holder.managed && holder.status == AgentStatus::Created {
                    state
                        .launching
                        .get(&holder.id)
                        .is_some_and(|started| started.elapsed() < LAUNCH_GUARD_TIMEOUT)
                } else {
                    holder
                        .pid
                        .is_some_and(|pid| verified_live_process(pid, holder.process_started_at))
                }
            {
                return Some(Response::Error {
                    code: ErrorCode::Conflict,
                    message: agentdocker_core::readiness::live_session_duplicate_message(holder),
                    details: Some(serde_json::json!({
                        "conflict": "live_session",
                        "agent": holder.id,
                        "name": holder.spec.name,
                    })),
                });
            }
            if state.live_subscribers.get(&record.id).copied().unwrap_or(0) > 0 {
                return Some(Response::error(
                    ErrorCode::Conflict,
                    "the session still has a live subscriber; close it first",
                ));
            }
            if record.pid.is_some_and(|pid| {
                procinfo::alive(pid) && same_process(pid, record.process_started_at)
            }) {
                return Some(Response::error(
                    ErrorCode::Conflict,
                    "the session's process is still running; exit it first",
                ));
            }
            if let Some(binding) = record
                .input_binding
                .as_ref()
                .or(record.retired_codex_input.as_deref())
            {
                if binding::prior_running(binding) {
                    return Some(Response::error(
                        ErrorCode::Conflict,
                        "a process of the prior generation is still running; exit it first",
                    ));
                }
                if !binding.uncertain.is_empty() {
                    return Some(Response::error(
                        ErrorCode::Conflict,
                        "Codex has an unconfirmed message. Run agentdocker ps --all to check the session and review delivery before reconnecting.",
                    ));
                }
            }
            // A delivery ledger can outlive a binding.
            if record.spec.runtime == "codex"
                && let Some(ledger_refusal) = codex_ledger_pending_refusal(&home, &record.id)
            {
                return Some(ledger_refusal);
            }
            None
        };
        let ended = {
            let mut state = lock(&self.state);
            let id = match state.resolve(reference) {
                Ok(id) => id,
                Err(response) => return *response,
            };
            let Some(record) = state.registry.get(&id).cloned() else {
                return Response::error(ErrorCode::NotFound, "agent vanished");
            };
            if let Some(refused) = refusal(&state, &record) {
                return refused;
            }
            // Before admission and the checkout are looked at: a session
            // is not relaunched into a worktree on its way out.
            if let Some(refused) = state.removal_refuses_record(&record) {
                return refused;
            }
            record
        };
        let original_session = ended.spec.labels.get("session_id").cloned();
        let session = agentdocker_core::identity::resumed_session_id(&ended)
            .unwrap_or_default()
            .to_owned();
        // Who is asking NOW: read `launched_by` from the incoming request's own
        // labels BEFORE merging `ended.spec.labels`. The server strips client
        // labels and `mark_launcher` sets `launched_by=user` only when this
        // request is traced to the person, so a non-person relaunch never
        // inherits the ended record's `launched_by=user` or tool opt-in.
        let request_launched_by = spec
            .labels
            .get(agentdocker_core::agent::LAUNCHED_BY_LABEL)
            .cloned();
        let requester_is_person = request_launched_by.as_deref() == Some(agentdocker_core::HUMAN);
        if !requester_is_person {
            // Even a client replaying the old command directly cannot
            // carry the person's bypass into its relaunch.
            spec.omit_reconnect_bypass();
        }
        if !requester_is_person && spec.allow_agentdocker_tools {
            return Response::error(
                ErrorCode::Forbidden,
                "only the person allows AgentDocker's own tools in an Antigravity session, on a launch of their own",
            );
        }
        let allow_agentdocker_tools = ended.spec.runtime == "antigravity"
            && requester_is_person
            && (spec.allow_agentdocker_tools || ended.spec.allow_agentdocker_tools);

        // The record as it returns: the launch's command, environment and
        // terminal, its own name, labels, project and checkout, nothing of
        // the old process or dead input binding.
        let mut record = ended.clone();
        let mut labels = ended.spec.labels.clone();
        labels.extend(spec.labels.clone());
        match request_launched_by {
            Some(by) => {
                labels.insert(agentdocker_core::agent::LAUNCHED_BY_LABEL.to_owned(), by);
            }
            None => {
                labels.remove(agentdocker_core::agent::LAUNCHED_BY_LABEL);
            }
        }
        if let Some(original) = original_session {
            labels.insert("session_id".to_owned(), original);
        } else if !session.is_empty() {
            labels.insert("session_id".to_owned(), session.clone());
        }
        // The record keeps its own name, so it keeps what that name is: a
        // launch's generated-name label must not relabel a chosen one.
        if let Some(kind) = ended.spec.labels.get(agentdocker_core::agent::NAME_LABEL) {
            labels.insert(agentdocker_core::agent::NAME_LABEL.to_owned(), kind.clone());
        }
        record.spec = AgentSpec {
            name: ended.spec.name.clone(),
            labels,
            workdir: spec.workdir.clone(),
            allow_agentdocker_tools,
            ..spec
        };
        // A native Codex session restores this conversation's own policy.
        // Its registration replaces the bridge command with native options
        // (no overrides). Keep the original evidence across later resumes.
        if terminal.is_some()
            && requester_is_person
            && ended.spec.runtime == "codex"
            && ended.spec.started_with_full_access()
        {
            record.spec.full_access = true;
        }
        if record.spec.runtime == "antigravity" {
            if agentdocker_core::identity::is_managed_antigravity_wrapper(&record.spec.command) {
                if record
                    .spec
                    .command
                    .iter()
                    .any(|word| word == "--settings" || word.starts_with("--settings="))
                {
                    return Response::error(
                        ErrorCode::Invalid,
                        "a managed Antigravity reconnect must not pass --settings; AgentDocker builds fresh settings when needed",
                    );
                }
            } else {
                let worktree = record
                    .trust_worktree
                    .then_some(record.spec.workdir.as_deref())
                    .flatten();
                if let Err(refusal) =
                    self.antigravity_session_command(&record.spec, worktree, &record.spec.command)
                {
                    return *refusal;
                }
            }
        }
        record.managed = terminal.is_none();
        record.status = AgentStatus::Created;
        // A new run, committed with `session_relaunched`. A terminal grant
        // reserves the id through exec/startup. Only the matching provider
        // registration may turn it into a running session.
        record.begin_run();
        record.terminal_reconnect = terminal.is_some();
        record.pid = terminal.as_ref().map(|p| p.pid);
        record.process_started_at = terminal.as_ref().map(|p| p.started_at);
        if terminal.is_some() {
            record.spec.tty = false;
            record.spec.restart = Default::default();
            record.restart_before_stop = None;
            record.restarts = 0;
            record.last_seen = Utc::now();
            record.reported_activity = None;
            record.adapter_contacts.clear();
            record.queue_read = None;
            record.session_contact = None;
            record.first_hand_at = None;
            record.judged = None;
            // Keep the selected conversation for duplicate detection and
            // another attempt after failure. A resumed Claude can report a
            // new id. Its MCP transport must wait for the hook to vouch it.
            record.conversation = Some(session.clone());
            if record.spec.runtime == "claude-code" {
                record.spec.labels.remove("session_id");
            }
        }
        record.process_group = None;
        record.owner = None;
        record.started_at = None;
        record.finished_at = None;
        record.session = None;
        record.terminal = None;
        record.awaiting_codex_input = record.terminal_reconnect && record.spec.runtime == "codex";
        if record.awaiting_codex_input
            && let Some(prior) = record.input_binding.take()
        {
            record.retired_codex_input = Some(Box::new(prior));
        }
        record.input_binding = None;
        record.pty_channel = None;
        record.input_delivery = None;
        record.standby = ended
            .standby
            .as_ref()
            .and_then(agentdocker_core::agent::Standby::carried_across_resume);
        if let Err(response) = self.admit_run(&mut record).await {
            return *response;
        }
        record.vcs = Self::vcs_for(record.spec.workdir.clone()).await;
        #[cfg(test)]
        {
            let hold = lock(&self.relaunch_hold).take();
            if let Some(hold) = hold {
                hold.wait().await;
                hold.wait().await;
            }
        }
        if terminal.is_some()
            && (record.project.as_ref().map(ProjectRef::id)
                != ended.project.as_ref().map(ProjectRef::id)
                || record.spec.workdir != ended.spec.workdir)
        {
            return Response::error(
                ErrorCode::Conflict,
                "the checkout or project changed. Check agentdocker ps --all before reconnecting",
            );
        }
        let had_binding = ended.input_binding.is_some();
        let committed = {
            let mut state = lock(&self.state);
            // Nothing may have changed underneath: the record is still,
            // field for field, the ended one this launch was checked
            // against and rebuilt from (a role, a label, an availability
            // report that landed while admission and the checkout were
            // looked at would otherwise be written over by the copy), and
            // it still passes every check — a subscriber can have arrived
            // meanwhile too.
            let Some(current) = state.registry.get(&record.id).cloned() else {
                return Response::error(ErrorCode::NotFound, "agent vanished");
            };
            if current != ended {
                return Response::error(ErrorCode::Conflict, "the session changed; look again");
            }
            if let Some(refused) = refusal(&state, &current) {
                return refused;
            }
            // Nor back into a worktree on its way out: refused here, with
            // the ended record as it was.
            if let Some(refused) = state.removal_refuses_record(&record) {
                return refused;
            }
            state.free_name(&mut record, &[]);
            let now = Utc::now();
            let mut events = Vec::with_capacity(2);
            if had_binding {
                events.push(Event::new(
                    EventKind::InputUnbound {
                        agent: record.id.clone(),
                        reason: "cleared dead input binding on session relaunch".into(),
                    },
                    now,
                ));
            }
            events.push(Event::new(
                EventKind::SessionRelaunched {
                    agent: record.id.clone(),
                    session,
                    managed: Some(record.managed),
                },
                now,
            ));
            let committed = state.commit(
                "session relaunch",
                events,
                |store, events| store.agent_transition_events(&record, events),
                |state, _, ()| {
                    *state
                        .registry
                        .get_mut(&record.id)
                        .expect("relaunched record retained") = record.clone();
                    if had_binding {
                        state.controller_pins.remove(&record.id);
                    }
                    // A new start under this id: whatever an earlier run's
                    // supervision left installed is not its, and must not
                    // be taken for the installation of this start.
                    state.supervised.remove(&record.id);
                    state.launching.insert(record.id.clone(), Instant::now());
                },
            );
            match state.write_failure() {
                Some(error) => {
                    state.launching.remove(&record.id);
                    Err(error)
                }
                None if committed == Persisted::Committed => Ok(LaunchingGuard {
                    daemon: self.clone(),
                    id: record.id.clone(),
                }),
                None => {
                    state.launching.remove(&record.id);
                    Err(Response::error(
                        ErrorCode::Unavailable,
                        "the relaunch was not committed",
                    ))
                }
            }
        };
        let _launching = match committed {
            Ok(guard) => guard,
            Err(error) => return error,
        };
        if terminal.is_some() {
            return Response::Agent { agent: record };
        }
        self.launch(record).await
    }

    /// The part of a launch after its record exists: watched, spawned,
    /// marked running and supervised — or marked failed, with the record
    /// left as it was for a later attempt.
    pub(super) async fn launch(self: &Arc<Self>, record: AgentRecord) -> Response {
        let _launching_here = {
            let mut state = lock(&self.state);
            if state.launching.contains_key(&record.id) {
                None
            } else {
                state.launching.insert(record.id.clone(), Instant::now());
                Some(LaunchingGuard {
                    daemon: self.clone(),
                    id: record.id.clone(),
                })
            }
        };
        // Watched before the process exists, so its first edit is seen.
        if watchable(&record) {
            if let Err(reason) = self.ensure_watched(&record, WATCHER_LAUNCH_TIMEOUT).await {
                self.mark_exited(
                    &record.id,
                    AgentStatus::Failed {
                        reason: reason.clone(),
                    },
                );
                self.cleanup_isolate(&record).await;
                return Response::error(ErrorCode::Unavailable, reason);
            }
        }
        match supervisor::spawn(self, &record).await {
            Ok(mut spawned) => {
                let pid = spawned.pid;
                let process_started_at = Some(spawned.process_started_at);
                let supervising = self.supervision_of(&record.id, &spawned);
                let mut admission_error = None;
                let updated = {
                    let mut state = lock(&self.state);
                    state.install(
                        &supervising,
                        spawned.control.clone(),
                        spawned.session.clone(),
                        false,
                    );
                    let candidate = state
                        .registry
                        .get(&record.id)
                        .cloned()
                        .filter(|current| current.status == AgentStatus::Created);
                    if let Some(error) = state.run_refusal(&record) {
                        admission_error = Some(error);
                        None
                    } else if let Some(mut running) = candidate {
                        let now = Utc::now();
                        running.pid = Some(pid);
                        running.process_started_at = process_started_at;
                        running.process_group = Some(pid);
                        running.owner = Some(spawned.owner.clone());
                        running.status = AgentStatus::Running;
                        running.started_at = Some(now);
                        running.last_seen = now;
                        let event = Event::new(
                            EventKind::AgentStarted {
                                agent: record.id.clone(),
                                pid: Some(pid),
                            },
                            now,
                        );
                        let committed = state.transition(
                            "launch completion",
                            event,
                            |store, event| store.agent_transition(&running, event),
                            |state| {
                                *state
                                    .registry
                                    .get_mut(&record.id)
                                    .expect("launch identity retained") = running.clone();
                            },
                        );
                        if committed == Persisted::Committed {
                            state.launching.remove(&record.id);
                            state.written(&supervising);
                            if running.spec.runtime == "antigravity"
                                && standby::stands_by("antigravity")
                            {
                                state.arm_own_launch(
                                    &record.id,
                                    agentdocker_core::agent::STANDBY_MAX_SECS,
                                );
                                if let Some(armed) = state.registry.get(&record.id).cloned() {
                                    running = armed;
                                }
                            }
                            Some(running)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                let failed = lock(&self.state).write_failure().or(admission_error);
                let activation_error = if failed.is_none() && updated.is_some() {
                    spawned.activate("launched").await.err()
                } else {
                    None
                };
                if failed.is_some() || updated.is_none() || activation_error.is_some() {
                    spawned.control.send_replace(Some(true));
                }
                let supervision = supervisor::supervise(self.clone(), supervising, spawned);
                if let Some(error) =
                    failed.or_else(|| activation_error.as_ref().map(activation_refusal))
                {
                    let _ = tokio::time::timeout(SUPERVISION_STOP_TIMEOUT, supervision).await;
                    return error;
                }
                match updated {
                    Some(agent) => Response::Agent { agent },
                    None => Response::error(ErrorCode::NotFound, "agent vanished"),
                }
            }
            Err(err) => {
                self.mark_exited(
                    &record.id,
                    AgentStatus::Failed {
                        reason: format!("{err:#}"),
                    },
                );
                self.cleanup_isolate(&record).await;
                err.downcast_ref::<policies::LaunchDenied>()
                    .map(|denied| denied.0.clone())
                    .unwrap_or_else(|| Response::error(ErrorCode::Internal, format!("{err:#}")))
            }
        }
    }

    /// Register an external process. `authorized` is what the socket's
    /// check let its `pid` through on, held to under the lock that commits
    /// it ([`acting::Authorized::recheck`]); `None` for a registration the
    /// check did not look at.
    pub(super) async fn register(
        &self,
        spec: AgentSpec,
        pid: Option<u32>,
        reported: Option<agentdocker_core::multiplexer::Session>,
        authorized: Option<acting::Authorized>,
    ) -> Response {
        if pid.is_some_and(|pid| signal_pid(pid).is_none()) {
            return Response::error(
                ErrorCode::Invalid,
                "pid must be a positive process id within i32 range",
            );
        }
        // Resolved here, off the state thread and before the record
        // exists: identity compares the physical checkout, and `/tmp`
        // and `/private/tmp` are one directory spelled two ways. Two
        // halves of a session that spell it differently are still one
        // session, and two worktrees that resolve apart are still two.
        // Touching the filesystem is not something the comparison may
        // do — it runs under the state mutex — so it happens once, now.
        let mut spec = spec;
        if let Some(workdir) = spec.workdir.take() {
            // Identity needs an existing directory. The project helper
            // permits nonexistent suffixes, which is useful for planned
            // paths but cannot establish a registration's checkout.
            let given = workdir.clone();
            let resolved = match tokio::task::spawn_blocking(move || {
                let path = std::fs::canonicalize(&workdir)?;
                if !path.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "working directory is not a directory",
                    ));
                }
                Ok(path)
            })
            .await
            {
                Ok(result) => result.ok(),
                Err(_) => {
                    return Response::error(
                        ErrorCode::Internal,
                        "the working-directory resolver failed",
                    );
                }
            };
            let Some(resolved) = resolved else {
                // Neither retain an unverified path nor turn a supplied
                // directory into None: both would lose identity evidence.
                return Response::error(
                    ErrorCode::Invalid,
                    format!(
                        "cannot resolve the working directory {}; register from a directory \
                         that exists, or with none at all",
                        given.display()
                    ),
                );
            };
            spec.workdir = Some(resolved);
        }
        // The provider child is part of its supervised input controller. Older
        // hooks may still register its PID; return the existing owner without
        // changing its spec, PID, session binding or queue consumer.
        let mut scanned_table: Option<Vec<procinfo::Process>> = None;
        if spec.runtime == "codex"
            && let Some(pid) = pid
        {
            let owners: Vec<_> = lock(&self.state)
                .registry
                .live()
                .filter(|a| agentdocker_host::provider_input::is_codex_input(a))
                .cloned()
                .collect();
            let workdir = spec.workdir.clone();
            let codex_check = tokio::task::spawn_blocking(move || {
                if owners.is_empty() {
                    let detached = procinfo::arguments(pid)
                        .is_some_and(|argv| procinfo::detached_codex_app_server(&argv));
                    return (None, detached, None);
                }
                let table = procinfo::processes().unwrap_or_default();
                let owner = owners
                    .into_iter()
                    .find(|owner| {
                        workdir == owner.spec.workdir
                            && agentdocker_host::provider_input::owns_codex_process(
                                owner, pid, &table,
                            )
                    })
                    .map(|owner| (owner.id, owner.pid, owner.process_started_at));
                let detached = table
                    .iter()
                    .find(|process| process.pid == pid)
                    .is_some_and(|process| procinfo::detached_codex_app_server(&process.argv));
                (owner, detached, Some(table))
            })
            .await;
            if let Ok((owner, detached, table)) = codex_check {
                if let Some((owner_id, owner_pid, owner_born)) = owner {
                    let state = lock(&self.state);
                    if let Some(current) = state.registry.get(&owner_id)
                        && current.status.is_live()
                        && current.pid == owner_pid
                        && current.process_started_at == owner_born
                    {
                        return Response::Agent {
                            agent: current.clone(),
                        };
                    }
                }
                // Refused as `adopt` refuses a helper, by what the process
                // is: an MCP server from before Codex 0.160 was understood
                // registered its parent, the detached app-server, as a
                // session of its own beside the real one.
                if detached {
                    return Response::error(
                        ErrorCode::Invalid,
                        format!("pid {pid}: {DETACHED_CODEX_HOST}"),
                    );
                }
                scanned_table = table;
            }
        }
        let (project, vcs, (process_started_at, session, terminal)) = tokio::join!(
            self.project_for(spec.workdir.clone(), true),
            Self::vcs_for(spec.workdir.clone()),
            Self::inspect_process(pid, reported, scanned_table),
        );
        let mut record = AgentRecord::new(spec, false, Utc::now());
        record.project = project;
        record.vcs = vcs;
        self.refresh_policy_for(record.project.as_ref());
        record.pid = pid;
        record.process_started_at = process_started_at;
        record.status = AgentStatus::Running;
        record.started_at = Some(Utc::now());
        // An agent that registered itself was started by somebody, and
        // that somebody may have been a multiplexer. Knowing which lets
        // a person reach it with the tool that already owns its
        // terminal.
        record.session = session;
        // And the application around that terminal, which is what a
        // person brings to the front to reach it.
        record.terminal = terminal;
        #[cfg(test)]
        {
            let hold = lock(&self.register_hold).take();
            if let Some(hold) = hold {
                hold.wait().await;
                hold.wait().await;
            }
        }
        self.check_registration_liveness(&record);
        // A Codex process proven to run a conversation known by its key
        // alone joins that record rather than becoming a second one. The
        // check and the insert share this one lock, so an attach racing
        // this registration cannot slip a second record between them; and
        // so does what let its pid through, held to against the agents that
        // hold the process now, so one that came to hold it after the check
        // is neither joined nor taught a session on a word given without it.
        let response = {
            let mut state = lock(&self.state);
            if let Some(refusal) = authorized
                .as_ref()
                .and_then(|authorized| authorized.recheck(&state, record.process_started_at))
            {
                return refusal;
            }
            state.apply_launch_name(&mut record);
            let terminal = state.bind_terminal(&record, authorized.as_ref());
            let proven = terminal.or_else(|| match record.pid {
                Some(pid)
                    if record.spec.runtime == "codex"
                        && record
                            .spec
                            .labels
                            .contains_key(agentdocker_core::agent::PROFILE_LABEL) =>
                {
                    state.prove_keyed(
                        &record.spec,
                        pid,
                        record.process_started_at,
                        (record.session.clone(), record.terminal.clone()),
                        Utc::now(),
                        authorized.as_ref(),
                    )
                }
                _ => None,
            });
            let mut response = match proven {
                Some(response) => response,
                None => state.insert_record_authorized(record, authorized.as_ref()),
            };
            if let Response::Agent { agent } = &mut response {
                if let Some(updated) = state.apply_launch_grant(agent) {
                    *agent = updated;
                }
                if let Some(error) = state.write_failure() {
                    return error;
                }
            }
            response
        };
        // The reply is what a session waits for before its first edit, so
        // the checkout is watched by the time it goes out.
        if let Response::Agent { agent } = &response {
            if watchable(agent) {
                if let Err(reason) = self.ensure_watched(agent, WATCHER_ATTACH_TIMEOUT).await {
                    // An externally started process may already be writing. Keep its
                    // identity and protection, but do not report coverage as successful.
                    return Response::error(
                        ErrorCode::Unavailable,
                        format!(
                            "agent {} registered but checkout coverage is unavailable: {reason}",
                            agent.id
                        ),
                    );
                }
            }
        }
        response
    }

    /// Find or make the one record of a provider session by its key, and
    /// note its contact. Only a Codex conversation attaches this way, and
    /// only with its verified profile: the key is (runtime, profile, root
    /// thread). The record is found or made under the state lock, checked
    /// again after the checkout is resolved, so two first calls make one
    /// record. A record that names the conversation and has a process is
    /// returned as it is; one known by its key alone has its contact noted,
    /// which is its presence and never its lifecycle.
    pub(super) async fn session_attach(
        &self,
        runtime: String,
        profile: String,
        session: String,
        workdir: PathBuf,
        adapter: agentdocker_core::AdapterKind,
    ) -> Response {
        if runtime != "codex" {
            return Response::error(
                ErrorCode::Invalid,
                "only a Codex conversation attaches by its key",
            );
        }
        if !agentdocker_core::identity::plain_session_id(&session) {
            return Response::error(ErrorCode::Invalid, "a session key needs a plain session id");
        }
        if profile.trim().is_empty() || profile.chars().any(char::is_control) {
            return Response::error(
                ErrorCode::Invalid,
                "a session key needs its verified provider profile",
            );
        }
        let now = Utc::now();
        if let Some(found) =
            lock(&self.state).keyed_session(&runtime, &profile, &session, adapter, now)
        {
            return found;
        }
        let resolved = tokio::task::spawn_blocking(move || {
            let path = std::fs::canonicalize(&workdir)?;
            if !path.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "working directory is not a directory",
                ));
            }
            Ok(path)
        })
        .await;
        let workdir = match resolved {
            Ok(Ok(path)) => path,
            Ok(Err(error)) => {
                return Response::error(
                    ErrorCode::Invalid,
                    format!("the session's checkout is unusable: {error}"),
                );
            }
            Err(_) => {
                return Response::error(
                    ErrorCode::Internal,
                    "checkout resolution did not complete",
                );
            }
        };
        let project = self.project_for(Some(workdir.clone()), true).await;
        let vcs = Self::vcs_for(Some(workdir.clone())).await;
        let response = {
            let mut state = lock(&self.state);
            // Another first call may have made it meanwhile.
            if let Some(found) = state.keyed_session(&runtime, &profile, &session, adapter, now) {
                return found;
            }
            // Named from the record's own id when inserted: two threads
            // that share a prefix never share a name.
            let mut record = AgentRecord::new(
                AgentSpec {
                    name: String::new(),
                    runtime: runtime.clone(),
                    workdir: Some(workdir),
                    labels: [
                        ("session_id".to_owned(), session.clone()),
                        (
                            agentdocker_core::agent::PROFILE_LABEL.to_owned(),
                            profile.clone(),
                        ),
                        (
                            "via".to_owned(),
                            match adapter {
                                agentdocker_core::AdapterKind::Mcp => "mcp",
                                agentdocker_core::AdapterKind::Hooks => "hook",
                            }
                            .to_owned(),
                        ),
                        (
                            agentdocker_core::agent::NAME_LABEL.to_owned(),
                            agentdocker_core::agent::GENERATED_NAME.to_owned(),
                        ),
                    ]
                    .into(),
                    ..AgentSpec::default()
                },
                false,
                now,
            );
            record.project = project;
            record.vcs = vcs;
            record.status = AgentStatus::Running;
            record.started_at = Some(now);
            record.session_contact = Some(agentdocker_core::SessionContact {
                adapter,
                observed_at: now,
            });
            state.insert_record(record)
        };
        if let Response::Agent { agent } = &response
            && watchable(agent)
            && let Err(reason) = self.ensure_watched(agent, WATCHER_ATTACH_TIMEOUT).await
        {
            // The conversation is known either way; coverage is not claimed.
            warn!(agent = %agent.id, %reason, "a keyed session's checkout is not watched");
        }
        response
    }

    /// Inspect a registering process's birth time, multiplexer session, and
    /// enclosing terminal host in one blocking task off the Tokio worker,
    /// sharing a single process-table snapshot (and reusing `table` when the
    /// Codex ownership check already took one). Best-effort: reading another
    /// process's environment is refused on macOS, so `None` means "we could
    /// not tell", never "it is homeless".
    async fn inspect_process(
        pid: Option<u32>,
        reported: Option<agentdocker_core::multiplexer::Session>,
        table: Option<Vec<procinfo::Process>>,
    ) -> (
        Option<DateTime<Utc>>,
        Option<agentdocker_core::multiplexer::Session>,
        Option<agentdocker_core::terminal::Host>,
    ) {
        let Some(pid) = pid else {
            return (None, None, None);
        };
        tokio::task::spawn_blocking(move || {
            let started_at = procinfo::start_time(pid);
            let processes = table.unwrap_or_else(|| procinfo::processes().unwrap_or_default());
            let by_pid: BTreeMap<u32, procinfo::Process> =
                processes.into_iter().map(|p| (p.pid, p)).collect();
            let session = multiplexer::of(pid, &by_pid, reported);
            let terminal = agentdocker_host::terminal::of(pid, &by_pid);
            (started_at, session, terminal)
        })
        .await
        .unwrap_or((None, None, None))
    }

    /// Remove an isolated launch's checkout when it is unchanged, and say
    /// whether it was removed.
    pub(super) async fn cleanup_isolate(&self, record: &AgentRecord) -> bool {
        if !record.spec.isolate {
            return false;
        }
        let Some(path) = &record.spec.workdir else {
            return false;
        };
        let (worktree_removed, branch_removed, reason) = worktrees::cleanup_unstarted(record).await;
        if worktree_removed && let Some(project) = &record.project {
            worktrees::forget_removed_worktree(
                self.home.clone(),
                project.root.clone(),
                path.clone(),
            )
            .await;
        }
        self.emit(EventKind::WorktreeCleanup {
            agent: record.id.clone(),
            path: path.clone(),
            worktree_removed,
            branch_removed,
            reason,
        });
        worktree_removed
    }

    /// A linked worktree of the agent's repository, made for it in the
    /// project's worktrees folder (inside the project unless the daemon's
    /// settings say otherwise), on a branch named after it: `agent/<name>`,
    /// or with its id appended when that is taken by an earlier run.
    pub(super) async fn isolate(&self, record: &AgentRecord) -> Result<PathBuf, Box<Response>> {
        let Some(workdir) = record.spec.workdir.clone() else {
            return Err(Box::new(Response::invalid(
                "isolate needs a working directory inside a git checkout",
            )));
        };
        let base = self
            .project_for(Some(workdir), true)
            .await
            .filter(|p| p.source == ProjectSource::Git)
            .ok_or_else(|| {
                Box::new(Response::invalid(
                    "isolate needs a working directory inside a git checkout",
                ))
            })?;
        let name = if record.spec.name.is_empty() {
            default_name(&record.id)
        } else {
            record.spec.name.clone()
        };
        // The name becomes a path component and part of a git ref: say so
        // before anything is created rather than let git say "invalid".
        if !isolate_name_ok(&name) {
            return Err(Box::new(Response::invalid(format!(
                "agent name `{name}` cannot name a worktree and branch: use letters, digits, '-', '_' and '.', not starting with '-' or '.', without '..' or a '.lock' ending"
            ))));
        }
        let home = self.worktree_place(&base)?;
        let root = project::canonical(base.dir());
        let (project_root, common_git, creating, ledger_lock) =
            worktrees::resolve_and_lock_repo(self, root.clone()).await?;
        self.worktree_make(&home, ledger_lock.clone()).await?;
        let dir = &home.dir;
        let candidates = [
            (dir.join(&name), format!("agent/{name}")),
            (
                dir.join(format!("{name}-{}", record.id.short())),
                format!("agent/{name}-{}", record.id.short()),
            ),
        ];
        let mut last: Option<Box<Response>> = None;
        for (path, branch) in candidates {
            if path.exists() {
                continue;
            }
            let git_worktrees_made = !common_git.join("worktrees").exists();
            match worktrees::add_worktree(root.clone(), &path, &branch, None, Some(&home)).await {
                Ok(()) => {
                    worktrees::record_created_worktree(
                        self.home.clone(),
                        project_root.clone(),
                        common_git.clone(),
                        path.clone(),
                        branch.clone(),
                        git_worktrees_made,
                        ledger_lock.clone(),
                    )
                    .await;
                    lock(&self.state)
                        .worktree_creators
                        .insert(path.clone(), record.id.clone());
                    self.emit(EventKind::WorktreeCreated {
                        agent: record.id.clone(),
                        path: path.clone(),
                    });
                    if let Some(why) = self
                        .witness_worktree_locked(&path, &record.id, ledger_lock.clone())
                        .await
                    {
                        info!(agent = %record.id.short(), %why, "commits in the agent's worktree are not witnessed");
                    }
                    // Worktree is recorded and witnessed: release the repository
                    // lock and creation fence before copying `.worktreeinclude` files.
                    drop(ledger_lock);
                    drop(creating);
                    let (copied, trouble) =
                        worktrees::copy_includes(root.clone(), path.clone()).await;
                    if let Some(trouble) = trouble {
                        warn!(agent = %record.id.short(), %trouble, "worktree includes copied in part");
                    }
                    info!(agent = %record.id.short(), path = %path.display(), %branch, copied, "isolated in a worktree");
                    return Ok(path);
                }
                Err(response) => last = Some(response),
            }
        }
        Err(last
            .unwrap_or_else(|| Box::new(Response::invalid("no free worktree path for the agent"))))
    }
}

/// What a launch whose activation failed answers: `launch_failed` only
/// when the command is known never to have run (it ended before the owner
/// reported it running, its program not executable), `cancelled` when it
/// was stopped before it was let go, and `unconfirmed` otherwise, since a
/// session that failed after letting the command go may have run it.
fn activation_refusal(error: &anyhow::Error) -> Response {
    use crate::supervisor::NotActivated;
    let code = match error.downcast_ref::<NotActivated>() {
        Some(NotActivated::Exited(_)) => ErrorCode::LaunchFailed,
        Some(NotActivated::Stopped) => ErrorCode::Cancelled,
        None => ErrorCode::Unconfirmed,
    };
    Response::error(code, format!("failed to execute command: {error:#}"))
}

impl Daemon {
    /// An Antigravity CLI launch's command with its session-only settings
    /// (`--settings`), where it needs any: `worktree` trusted for the
    /// session, and AgentDocker's own MCP tools allowed where the person
    /// opted in on a launch the daemon verified as theirs
    /// (`launched_by=user`). Built fresh at spawn from the person's own agy
    /// settings, read only, since agy replaces each key it is given, and
    /// never stored in `spec.command`. Refused: the opt-in on anyone else's
    /// launch, a launch that passes its own `--settings`, and agy's
    /// settings that cannot be read.
    pub(crate) fn antigravity_session_command(
        &self,
        spec: &AgentSpec,
        worktree: Option<&std::path::Path>,
        command: &[String],
    ) -> Result<Vec<String>, Box<Response>> {
        let allow = spec.allow_agentdocker_tools;
        if spec.runtime != "antigravity" || (!allow && worktree.is_none()) {
            return Ok(command.to_vec());
        }
        if allow
            && spec
                .labels
                .get(agentdocker_core::agent::LAUNCHED_BY_LABEL)
                .map(String::as_str)
                != Some(agentdocker_core::HUMAN)
        {
            return Err(Box::new(Response::error(
                ErrorCode::Forbidden,
                "only the person allows AgentDocker's own tools in an Antigravity session, on a launch of their own",
            )));
        }
        if command
            .iter()
            .any(|word| word == "--settings" || word.starts_with("--settings="))
        {
            return Err(Box::new(Response::error(
                ErrorCode::Invalid,
                "this launch passes its own --settings, which AgentDocker's for the session would replace: give one or the other",
            )));
        }
        let home = self.runtime_roots().home;
        let person = agentdocker_host::runtimes::antigravity_person_settings(&home).map_err(|why| {
            Box::new(Response::error(
                ErrorCode::Unavailable,
                format!("the Antigravity CLI's settings cannot be read ({why}), so this session's cannot be built on them"),
            ))
        })?;
        let worktree = worktree.map(|path| {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned()
        });
        let mut built = command.to_vec();
        if let Some(settings) =
            agentdocker_core::runtime::antigravity_settings(&person, worktree.as_deref(), allow)
            && !built.is_empty()
        {
            built.splice(1..1, ["--settings".to_owned(), settings.to_string()]);
        }
        Ok(built)
    }
}

/// A launch's provider and model held to what its command gives the
/// provider's CLI ([`agentdocker_core::model_choice::hold_to_command`]):
/// a launch marks them as its run's, so they must be what runs.
pub(super) fn held_to_command(spec: &mut AgentSpec) -> Result<(), Box<Response>> {
    spec.record_access();
    agentdocker_core::model_choice::hold_to_command(spec)
        .map_err(|why| Box::new(Response::error(ErrorCode::Invalid, why)))
}

/// Fail-closed check of a Codex external-queue delivery ledger before clearing
/// a dead `input_binding` on `ResumeSession`. A missing ledger is clean; an
/// unreadable, malformed, or pending (`attempt` present or any `manual_reads`
/// entry unacknowledged) ledger refuses relaunch so unconfirmed messages are
/// never dropped or double-sent.
fn codex_ledger_pending_refusal(home: &std::path::Path, agent: &AgentId) -> Option<Response> {
    let path = home
        .join(agentdocker_core::paths::CODEX_QUEUE_DIR)
        .join(agent.as_str())
        .join("delivery.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some(Response::error(
                ErrorCode::Conflict,
                "Codex could not read the saved message history. Run agentdocker ps --all and check the session before trying again.",
            ));
        }
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Some(Response::error(
            ErrorCode::Conflict,
            "Codex could not read the saved message history. Run agentdocker ps --all and check the session before trying again.",
        ));
    };
    pending_input(&value)
}

pub(super) fn pending_input(value: &serde_json::Value) -> Option<Response> {
    let Some(object) = value.as_object() else {
        return Some(Response::error(
            ErrorCode::Conflict,
            "Codex could not read the saved message history. Run agentdocker ps --all and check the session before trying again.",
        ));
    };
    if object
        .get("attempt")
        .is_some_and(|attempt| !attempt.is_null())
    {
        return Some(Response::error(
            ErrorCode::Conflict,
            "Codex has an unconfirmed message. Run agentdocker ps --all to check the session and review delivery before reconnecting.",
        ));
    }
    if let Some(manual_reads) = object.get("manual_reads") {
        let Some(entries) = manual_reads.as_array() else {
            return Some(Response::error(
                ErrorCode::Conflict,
                "Codex could not read the saved message history. Run agentdocker ps --all and check the session before trying again.",
            ));
        };
        if entries
            .iter()
            .any(|entry| entry.get("acknowledged").and_then(|v| v.as_bool()) != Some(true))
        {
            return Some(Response::error(
                ErrorCode::Conflict,
                "Codex has an unconfirmed message. Run agentdocker ps --all to check the session and review delivery before reconnecting.",
            ));
        }
    }
    None
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    /// Only a command known never to have run is `launch_failed`; one whose
    /// session failed after it was let go (an attach that could not be
    /// sent, an owner that closed) may have run, and is `unconfirmed`.
    #[test]
    fn only_a_command_that_never_ran_is_launch_failed() {
        use crate::supervisor::NotActivated;
        let code = |error: anyhow::Error| match activation_refusal(&error) {
            Response::Error { code, .. } => code,
            other => panic!("{other:?}"),
        };
        let exited = anyhow::Error::from(NotActivated::Exited("exit status 127".into()))
            .context("command could not be launched");
        assert_eq!(code(exited), ErrorCode::LaunchFailed);
        assert_eq!(code(NotActivated::Stopped.into()), ErrorCode::Cancelled);
        let attach = anyhow::anyhow!("broken pipe").context("command could not be launched");
        assert_eq!(code(attach), ErrorCode::Unconfirmed);
        assert_eq!(
            code(anyhow::anyhow!("session owner closed during activation")),
            ErrorCode::Unconfirmed
        );
    }
}
