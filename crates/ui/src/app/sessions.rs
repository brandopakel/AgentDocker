//! Session presentation keeps current work separate from retained history.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    Current,
    NeedsInput,
    /// Sessions that have ended: not a tab, the collapsed *Earlier* group
    /// under the current ones.
    Earlier,
}

impl App {
    /// Put a session on view as the selected one. Every route to a
    /// session comes through here: chosen in the list, opened from
    /// somewhere else, Back and Forward, a launch, a reconnect and a
    /// notification. So each arrives the same way: marked seen, its
    /// changes asked for, and its panels closed.
    ///
    /// The panels (Details, the delivery review, the composer, the file
    /// open in its changes) are the window's and not the session's: the
    /// routes that set the selection themselves left the last session's
    /// open on the new one.
    ///
    /// The one thing that changes the selection and does not come here is
    /// the list giving the selected session another id: it is the same
    /// session, and keeps what was open on it.
    pub(super) fn select_session(&mut self, id: String) {
        self.shell.unviewed_done.remove(&id);
        if self.shell.selected.as_deref() != Some(id.as_str()) {
            self.shell.diff_file = None;
            self.merge_outcome = None;
        }
        // Selected before its changes are asked for: a request the queue
        // refuses is answered at once, and the answer is for the session
        // on view.
        self.shell.selected = Some(id.clone());
        self.request_review(&id);
        self.shell.session_details = false;
        self.close_menu();
        self.shell.review_delivery = false;
        self.shell.recovery.clear();
        self.shell.session_message = false;
    }

    pub(super) fn reset_session_view(&mut self) {
        self.shell.session_filter = Filter::Current;
        self.shell.session_details = false;
        self.shell.needs_you_expanded = false;
        self.close_menu();
        self.shell.launch = false;
        self.confirm_stop = None;
    }

    /// Whether a record counts as a live session on screen: live, heard from
    /// lately if a browser agent reached through the connector (which no
    /// process ends — `AgentRecord::is_present`), and not the shadow of a
    /// record that stands for the same session (`Naming::folded`). Counts,
    /// the current list and a project's agents use this; whether the record
    /// has ended is still `status.is_live()`.
    pub(super) fn live_session(&self, agent: &AgentRecord) -> bool {
        agent.is_present(Utc::now()) && !self.naming().folded(agent)
    }

    /// Where an agent stands with the person: the one answer every view
    /// shows, from the one function that decides it
    /// (`agentdocker_core::standing`).
    pub(super) fn standing(&self, agent: &AgentRecord) -> agentdocker_core::standing::Standing {
        use agentdocker_core::standing::{Signals, Standing};
        let id = agent.id.as_str();
        let unviewed = self.shell.unviewed_done.contains(id);
        Standing::of(Signals {
            live: agent.status.is_live(),
            failed: matches!(agent.status, agentdocker_core::AgentStatus::Failed { .. }),
            seen: !unviewed,
            question: self.needs_input(id),
            delivery_held: self.delivery_needs_you(agent),
            finished_unseen: unviewed,
            activity: self.activity.get(id),
        })
    }

    pub(super) fn needs_input(&self, id: &str) -> bool {
        self.questions
            .iter()
            .any(|q| q.from == id && !q.expired(Utc::now()))
    }

    /// Whether this agent can receive input now, and the one fix: the
    /// decision every surface shows (`agentdocker_core::readiness`), its
    /// provider block looked up among every record the app holds.
    pub(super) fn readiness_decision(
        &self,
        agent: &AgentRecord,
    ) -> agentdocker_core::readiness::Decision {
        agentdocker_core::readiness::decide_in(agent, &self.agents, Utc::now(), |word| {
            self.aliases
                .get(word)
                .is_some_and(|id| id != agent.id.as_str())
        })
    }

    /// A live session whose delivery is held: its provider is blocked or
    /// its receiver paused, as the readiness decision says. An ended
    /// session's held delivery is [`Self::delivery_needs_you`]'s to say.
    pub(super) fn delivery_paused(&self, agent: &AgentRecord) -> bool {
        use agentdocker_core::readiness::State;
        matches!(
            self.readiness_decision(agent).state,
            State::ProviderBlocked(_) | State::Paused
        )
    }

    /// Whether this window can do the session's fix itself: an ended session
    /// whose decided fix is its reconnect, with nothing in the way of
    /// **Reconnect here**.
    pub(super) fn reconnects_here(&self, agent: &AgentRecord) -> bool {
        !agent.status.is_live()
            && matches!(
                self.readiness_decision(agent).fix,
                agentdocker_core::readiness::Fix::Reconnect { .. }
            )
            && self.reconnect_blocker(agent).is_none()
    }

    /// Messages this session holds that no model has taken. The binding's
    /// uncertain set is offered input it cannot prove was handed over; those
    /// may also still be queued, so the larger of the two is the count, never
    /// their sum. `None` while the queue count is unknown.
    pub(super) fn undelivered(&self, agent: &AgentRecord) -> Option<usize> {
        let uncertain = agent
            .input_binding
            .as_ref()
            .map_or(0, |binding| binding.uncertain.len());
        self.queued_inputs
            .get(agent.id.as_str())
            .map(|queued| (*queued).max(uncertain))
    }

    /// An ended session whose paused delivery still holds messages, or
    /// might: the one delivery case where an ended session asks something of
    /// the person. Ended with nothing waiting is simply ended. Unknown counts
    /// as holding once snapshots are arriving (a wrong "nothing waits" would
    /// hide kept messages; a wrong "holding" costs one dismissal), but not
    /// before the first one, or every ended session would flash here on
    /// launch.
    pub(super) fn ended_with_undelivered(&self, agent: &AgentRecord) -> bool {
        !agent.status.is_live()
            && agent
                .input_delivery
                .as_ref()
                .is_some_and(|d| d.paused_for(agent.process_started_at))
            && match self.undelivered(agent) {
                Some(count) => count > 0,
                None => self.activity_seen,
            }
    }

    /// Whether the person dismissed this ended session's notice.
    pub(super) fn notice_dismissed(&self, agent: &AgentRecord) -> bool {
        self.shell
            .catalog
            .is_dismissed(agent.id.as_str(), agent.process_started_at, agent.pid)
    }

    /// Paused delivery the session's row and details say: a live session
    /// held by a provider block or not receiving messages, or an ended
    /// session still held by a block or still holding messages, until
    /// dismissed. It colours the row; it is not a question for the person,
    /// so Needs you and Needs input leave it out.
    pub(super) fn delivery_needs_you(&self, agent: &AgentRecord) -> bool {
        if agent.status.is_live() {
            return self.delivery_paused(agent);
        }
        // Ended, the decision is only that; a block it ended under, or
        // messages it left, stay on its row until the notice is put away.
        let blocked = agentdocker_core::provider_block(agent, &self.agents).is_some();
        (blocked || self.ended_with_undelivered(agent)) && !self.notice_dismissed(agent)
    }

    /// The name of the project an agent works in, as the sidebar shows
    /// it: the catalog's name when the person kept the project, else the
    /// folder's.
    pub(super) fn project_name_of(&self, agent: &str) -> Option<String> {
        let id = self.canonical_agent(agent);
        let project = self
            .agents
            .iter()
            .find(|a| a.id.as_str() == id)?
            .project
            .as_ref()?;
        Some(
            self.shell
                .catalog
                .projects
                .iter()
                .find(|entry| entry.project.root == project.root)
                .map(|entry| entry.name())
                .unwrap_or_else(|| project.name()),
        )
    }

    /// Needs input is a question waiting on the person, nothing else. A
    /// session that is blocked, paused or ended with messages queued says
    /// so on its own row and in its details; it is not a decision for the
    /// person to make.
    fn needs_attention(&self, agent: &AgentRecord) -> bool {
        self.needs_input(agent.id.as_str())
    }

    pub(super) fn session_records(&self, filter: Filter) -> Vec<&AgentRecord> {
        let needle = self.shell.search.to_lowercase();
        let naming = self.naming();
        let now = Utc::now();
        let mut records: Vec<_> = self
            .agents
            .iter()
            .filter(|a| {
                a.spec.runtime != agentdocker_core::HUMAN_RUNTIME
                    && self.has_project(a.project.as_ref())
                    // One session, one row, in every list.
                    && !naming.folded(a)
                    && match filter {
                        Filter::Current => a.is_present(now),
                        Filter::NeedsInput => self.needs_attention(a),
                        // Ended, or a browser agent nobody has used lately.
                        Filter::Earlier => !a.is_present(now),
                    }
                    && format!(
                        "{} {} {} {}",
                        a.spec.name,
                        a.spec.runtime,
                        a.id,
                        a.vcs.as_ref().map(|v| v.describe()).unwrap_or_default()
                    )
                    .to_lowercase()
                    .contains(&needle)
            })
            .collect();
        records.sort_by(|a, b| {
            (if self.all_projects() {
                a.project
                    .as_ref()
                    .map(|p| &p.root)
                    .cmp(&b.project.as_ref().map(|p| &p.root))
            } else {
                std::cmp::Ordering::Equal
            })
            .then_with(|| (!self.needs_attention(a)).cmp(&!self.needs_attention(b)))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
        });
        records
    }

    /// Separate snapshots can overlap briefly after adoption. Only a known
    /// PID *and* birth time prove a discovery row already has a registration.
    pub(super) fn available_processes(&self) -> Vec<&DiscoveredProcess> {
        let needle = self.shell.search.to_lowercase();
        let mut seen = BTreeSet::new();
        self.discovered
            .iter()
            .filter(|p| {
                self.has_project(p.project.as_ref())
                    && !self.agents.iter().any(|a| {
                        a.status.is_live()
                            && a.pid == Some(p.pid)
                            && p.started_at.is_some()
                            && a.process_started_at == p.started_at
                    })
                    && format!("{} {}", p.runtime, p.command)
                        .to_lowercase()
                        .contains(&needle)
                    && seen.insert((p.pid, p.started_at))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{AgentSpec, AgentStatus};

    fn app() -> App {
        let (tx, _) = queue::channel();
        let (_, rx) = sync_channel(MESSAGE_CAPACITY);
        App::bare(tx, rx)
    }
    fn record(name: &str) -> AgentRecord {
        let mut record = AgentRecord::new(
            AgentSpec {
                name: name.into(),
                runtime: "codex".into(),
                ..Default::default()
            },
            false,
            Utc::now(),
        );
        record.status = AgentStatus::Running;
        record
    }

    #[test]
    fn provider_limits_override_ready_receivers_and_keep_attention_after_exit() {
        use agentdocker_core::{ProviderAvailability, ProviderIssue, ProviderIssueKind};
        let mut app = app();
        let mut limited = record("limited");
        let now = Utc::now();
        limited.process_started_at = Some(now);
        limited.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: now,
            paused: false,
            pause_reason: None,
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        limited.provider_availability = Some(ProviderAvailability::blocked(
            now,
            now,
            ProviderIssue::local(ProviderIssueKind::Usage),
            0,
        ));
        app.agents.push(limited.clone());
        app.shell.unfocused = true;
        app.activity
            .insert(limited.id.to_string(), Activity::Working { since: now });
        app.note_completions(&BTreeMap::from([(
            limited.id.to_string(),
            Activity::Idle { since: now },
        )]));
        assert!(
            !app.shell.unviewed_done.contains(limited.id.as_str()),
            "a failed or limited turn is not Done"
        );
        assert!(
            app.delivery_paused(&limited),
            "a ready receiver cannot erase a provider limit"
        );
        app.agents[0].status = AgentStatus::Exited { code: Some(1) };
        app.agents[0].process_started_at = Some(now + chrono::Duration::seconds(2));
        // Flagged on its row; Needs input is for questions to the person.
        assert!(app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        assert!(
            !app.needs_input(limited.id.as_str()),
            "availability is not a question or an approval"
        );
    }

    #[test]
    fn paused_delivery_remains_visible_after_exit_but_does_not_open_the_question_inbox() {
        let mut app = app();
        // Snapshots are arriving; this session's count is simply unknown.
        app.activity_seen = true;
        let mut paused = record("paused");
        let now = Utc::now();
        paused.status = AgentStatus::Exited { code: Some(1) };
        paused.process_started_at = Some(now);
        paused.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: now,
            paused: true,
            pause_reason: Some("Retained input requires review".into()),
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        app.agents.push(paused.clone());
        assert!(app.session_records(Filter::Current).is_empty());
        assert!(app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        assert!(
            !app.needs_input(paused.id.as_str()),
            "delivery recovery is not a human question"
        );
        app.agents[0].process_started_at = Some(now + chrono::Duration::seconds(1));
        assert!(
            app.session_records(Filter::NeedsInput).is_empty(),
            "an old pause cannot describe a successor process"
        );
    }

    /// An ended session with paused delivery is flagged on its row only
    /// while messages are left, until dismissed, and dismissing keeps them.
    /// It is never in Needs input: that is for questions to the person.
    #[test]
    fn ended_sessions_need_the_person_only_while_messages_wait_and_until_dismissed() {
        let mut app = app();
        let mut ended = record("ended");
        let now = Utc::now();
        ended.status = AgentStatus::Exited { code: None };
        ended.process_started_at = Some(now);
        ended.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: now,
            paused: true,
            pause_reason: Some(agentdocker_core::input::PAUSE_CONTROLLER_ENDED.into()),
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        app.agents.push(ended.clone());
        let id = ended.id.to_string();

        // Before the first activity snapshot nothing is known, and nothing
        // is shown; once snapshots arrive, unknown errs on the side of
        // holding.
        assert!(!app.delivery_needs_you(&app.agents[0]));
        app.activity_seen = true;
        assert!(app.delivery_needs_you(&app.agents[0]));

        // Nothing queued: ended, not waiting on anyone.
        app.queued_inputs.insert(id.clone(), 0);
        assert!(!app.ended_with_undelivered(&app.agents[0]));
        assert!(!app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        assert_eq!(app.session_records(Filter::Earlier)[0].id, ended.id);

        // Two queued: the one thing it still asks of the person.
        app.queued_inputs.insert(id.clone(), 2);
        assert_eq!(app.undelivered(&app.agents[0]), Some(2));
        // Uncertain input may still be queued too: the count is the larger,
        // never the sum.
        app.agents[0].input_binding = Some(
            serde_json::from_value(serde_json::json!({
                "provider": {"process": {"pid": 1, "started_at": now}, "session": "s", "profile": "/p"},
                "controller": {"pid": 2, "started_at": now},
                "token_sha256": "0".repeat(64), "bound_at": now,
                "controller_generations": 1, "uncertain": ["m1"]
            }))
            .unwrap(),
        );
        assert_eq!(app.undelivered(&app.agents[0]), Some(2));
        app.queued_inputs.insert(id.clone(), 0);
        assert_eq!(app.undelivered(&app.agents[0]), Some(1));
        app.queued_inputs.insert(id.clone(), 2);
        app.agents[0].input_binding = None;
        assert!(app.delivery_needs_you(&app.agents[0]));
        // Its row says so; Needs input is for questions to the person.
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        assert_eq!(app.session_records(Filter::Earlier)[0].id, ended.id);

        // Dismissed: off Needs input, the count and the queue untouched.
        let _ = app.update(Message::DismissDelivery(id.clone()));
        assert!(app.notice_dismissed(&app.agents[0]));
        assert!(!app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        assert_eq!(app.undelivered(&app.agents[0]), Some(2));
        assert_eq!(app.shell.catalog.dismissed.len(), 1);
        // Dismissing twice records nothing new.
        let _ = app.update(Message::DismissDelivery(id));
        assert_eq!(app.shell.catalog.dismissed.len(), 1);

        // A resumed process is a different notice: the old dismissal does
        // not hide it.
        app.agents[0].process_started_at = Some(now + chrono::Duration::seconds(5));
        app.agents[0]
            .input_delivery
            .as_mut()
            .unwrap()
            .process_started_at = now + chrono::Duration::seconds(5);
        assert!(!app.notice_dismissed(&app.agents[0]));
        assert!(app.delivery_needs_you(&app.agents[0]));
    }

    /// An ended session held by a provider block can report no recovery,
    /// so its notice can be put away like any other ended one.
    #[test]
    fn an_ended_provider_block_can_be_dismissed() {
        use agentdocker_core::{ProviderAvailability, ProviderIssue, ProviderIssueKind};
        let mut app = app();
        let mut limited = record("limited");
        let now = Utc::now();
        limited.status = AgentStatus::Exited { code: Some(1) };
        limited.process_started_at = Some(now);
        limited.provider_availability = Some(ProviderAvailability::blocked(
            now,
            now,
            ProviderIssue::local(ProviderIssueKind::Usage),
            0,
        ));
        app.agents.push(limited.clone());
        assert!(app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
        let _ = app.update(Message::DismissDelivery(limited.id.to_string()));
        assert!(!app.delivery_needs_you(&app.agents[0]));
        assert!(app.session_records(Filter::NeedsInput).is_empty());
    }

    /// A live session whose delivery stopped always needs the person;
    /// dismissal is only for ended ones.
    #[test]
    fn live_paused_delivery_is_never_dismissed_away() {
        let mut app = app();
        let mut live = record("live");
        let now = Utc::now();
        live.process_started_at = Some(now);
        live.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: now,
            paused: true,
            pause_reason: None,
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        app.agents.push(live.clone());
        app.queued_inputs.insert(live.id.to_string(), 0);
        assert!(app.delivery_needs_you(&app.agents[0]));
        app.shell
            .catalog
            .dismiss(live.id.as_str(), live.process_started_at, live.pid);
        assert!(app.delivery_needs_you(&app.agents[0]));
    }

    #[test]
    fn current_sessions_exclude_earlier_ones_and_humans_without_losing_records() {
        let mut app = app();
        let live = record("codex");
        let mut finished = record("codex");
        finished.status = AgentStatus::Exited { code: Some(0) };
        let mut human = record("user");
        human.spec.runtime = agentdocker_core::HUMAN_RUNTIME.into();
        app.agents = vec![finished.clone(), live.clone(), human];
        assert_eq!(app.session_records(Filter::Current)[0].id, live.id);
        assert_eq!(app.session_records(Filter::Current).len(), 1);
        assert_eq!(app.session_records(Filter::Earlier)[0].id, finished.id);
        assert_eq!(app.agents.len(), 3);
        app.shell.search = finished.id.to_string();
        assert!(app.session_records(Filter::Current).is_empty());
        assert_eq!(app.session_records(Filter::Earlier).len(), 1);
    }

    /// What the desktop counted on the machine that reported it: one Claude
    /// Code session held twice by the daemon (a hook from a subdirectory
    /// registered a second record for the same process and session) beside
    /// a second real session, and browser agents nobody had used for days,
    /// which no process ends. The project read five where there were two.
    /// Each session counts once, under the record that stays, and a browser
    /// agent counts while it is heard from.
    #[test]
    fn a_session_held_twice_and_an_unused_browser_agent_are_not_live_sessions() {
        let mut app = app();
        let root = std::path::PathBuf::from("/fixture/AgentDocker");
        let project = ProjectRef::directory(&root);
        let born = Utc::now() - chrono::Duration::hours(1);
        let claude = |name: &str, session: &str, pid: u32, minutes: i64| {
            let mut record = record(name);
            record.spec.runtime = "claude-code".into();
            record.project = Some(project.clone());
            record.pid = Some(pid);
            record.process_started_at = Some(born);
            record.created_at = born + chrono::Duration::minutes(minutes);
            record
                .spec
                .labels
                .insert("session_id".into(), session.into());
            record
        };
        let first = claude("claude-code-4321", "c960824c", 4300, 0);
        let drifted = claude("claude-c960824c", "c960824c", 4300, 35);
        let second = claude("claude-code-4244", "58ca8caa", 4244, 10);
        let mut unused = record("chatgpt-browser-ab12");
        unused.spec.runtime = "chatgpt-browser".into();
        unused.project = Some(project.clone());
        unused.spec.labels.insert(
            agentdocker_core::agent::CONNECTOR_LABEL.into(),
            "true".into(),
        );
        unused.last_seen = Utc::now() - chrono::Duration::days(9);
        let mut in_use = unused.clone();
        in_use.id = agentdocker_core::AgentId::generate();
        in_use.spec.name = "claude-browser-cd34".into();
        in_use.last_seen = Utc::now();
        app.agents = vec![
            first.clone(),
            drifted.clone(),
            second.clone(),
            unused.clone(),
            in_use.clone(),
        ];
        assert_eq!(app.live_in(&root), 3, "two sessions and one browser agent");
        let ids = |records: Vec<&AgentRecord>| {
            let mut ids: Vec<String> = records.iter().map(|r| r.id.to_string()).collect();
            ids.sort();
            ids
        };
        let mut expected = vec![
            first.id.to_string(),
            second.id.to_string(),
            in_use.id.to_string(),
        ];
        expected.sort();
        assert_eq!(ids(app.session_records(Filter::Current)), expected);
        assert_eq!(
            ids(app.session_records(Filter::Earlier)),
            vec![unused.id.to_string()],
            "the unused browser agent is kept, not current; the duplicate is in no list"
        );
        assert_eq!(app.activity_label(&unused), "not connected");
        // Heard from again, it is current again.
        app.agents[3].last_seen = Utc::now();
        assert_eq!(app.live_in(&root), 4);
    }

    #[test]
    fn overlapping_adoption_snapshots_require_process_birth_evidence() {
        let mut app = app();
        let mut agent = record("registered");
        agent.pid = Some(42);
        agent.process_started_at = Some(Utc::now());
        let process = DiscoveredProcess {
            pid: 42,
            ppid: 1,
            runtime: "codex".into(),
            command: "codex".into(),
            cwd: None,
            project: None,
            started_at: agent.process_started_at,
            session: None,
            team: None,
        };
        app.agents.push(agent);
        app.discovered = vec![process.clone(), process];
        assert!(app.available_processes().is_empty());
        app.agents[0].process_started_at = Some(Utc::now() + chrono::Duration::seconds(1));
        assert_eq!(
            app.available_processes().len(),
            1,
            "PID reuse remains visible"
        );
        app.agents[0].process_started_at = None;
        assert_eq!(
            app.available_processes().len(),
            1,
            "unknown birth is not a match"
        );
        app.agents[0].status = AgentStatus::Exited { code: Some(0) };
        assert_eq!(app.available_processes().len(), 1);
    }

    #[test]
    fn attention_is_scoped_to_the_project_and_keeps_unanswered_finished_sessions() {
        let mut app = app();
        // Other sessions: the projectless view. With nothing selected and
        // this flag off, the home view would show every project at once.
        app.shell.catalog.unassigned = true;
        let first = record("needs-input");
        let quiet = record("quiet");
        let mut finished = record("finished-but-unanswered");
        finished.status = AgentStatus::Exited { code: Some(0) };
        let mut elsewhere = record("other-project");
        elsewhere.project = Some(ProjectRef::directory("/other"));
        let now = Utc::now();
        for agent in [&first, &finished, &elsewhere] {
            app.questions.push(Question {
                presentation: None,
                id: agent.id.to_string().into(),
                from: agent.id.to_string(),
                to: agentdocker_core::Destination::Agent("user".into()),
                text: "Continue?".into(),
                asked_at: now,
                expires_at: now + chrono::Duration::minutes(1),
                form: Default::default(),
                stale_since: None,
            });
        }
        app.agents = vec![quiet, first.clone(), finished, elsewhere];
        assert_eq!(app.session_records(Filter::Current)[0].id, first.id);
        assert_eq!(app.session_records(Filter::NeedsInput).len(), 2);
        app.questions[0].expires_at = now - chrono::Duration::seconds(1);
        assert_eq!(app.session_records(Filter::NeedsInput).len(), 1);
    }
}
