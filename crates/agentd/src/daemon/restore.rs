//! Snapshot restore: what a restarted daemon brings back.
//!
//! `agentd` going down takes its managed agents with it — they are its
//! children and its shutdown SIGTERMs them. Until now that was the end of
//! them: the records stayed, the processes did not, and the next `ps`
//! showed a column of exited agents.
//!
//! A restarted daemon can do better, because everything needed is already
//! stored. A managed agent's record carries its command, directory,
//! environment and whether it wanted a terminal, so the process can be
//! started again. More usefully, everything *about* the agent is keyed by
//! its id — the read set, the journal cursor, its checkpoints, the leases
//! it held, its rows in the ledger — so relaunching it under the **same
//! id** brings the working set back with it rather than handing it a bare
//! shell in the right directory.
//!
//! That is the whole difference from restoring a terminal multiplexer's
//! layout. A restored agent is told what it was doing, what it had read,
//! which of that changed while it was gone, what it still holds, and
//! where its journal reading had got to. It resumes with evidence.
//!
//! Opt-in, per agent (`run --restore`, or `restore = true` in an
//! `Agentfile.toml`): starting a daemon should never spawn processes
//! nobody asked it to, and `agentdocker ps` starts the daemon.

use super::working::check_reads;
use super::*;
use agentdocker_core::protocol::DEFAULT_LEASE_TTL_SECS;
use agentdocker_core::{Checkpoint, ReadMark, ResourceKey};
use serde::{Deserialize, Serialize};

/// What the daemon knew about a restorable agent when it stopped it.
///
/// Written on shutdown and retained while restoration is being prepared,
/// only for agents that asked to be restored. Stopping an agent correctly
/// releases its leases — the resource really is free once nothing is
/// working on it — so by the time a new daemon starts, the lease table no
/// longer says what the agent had. After a crash there is no restore
/// point initially: current leases supply a point before relaunch begins.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct RestorePoint {
    pub at: DateTime<Utc>,
    pub leases: Vec<HeldLease>,
}

/// A lease as it was held, minus the parts a new one gets fresh: the id,
/// the times, and the ledger watermark.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct HeldLease {
    pub resource: ResourceKey,
    pub mode: LeaseMode,
    #[serde(default)]
    pub note: Option<String>,
}

/// How long a restore point is worth acting on. A daemon that has been
/// down for a day is not resuming a session; re-taking a day-old lease
/// would be claiming a resource on behalf of work nobody is doing.
const RESTORE_POINT_LIFE: Duration = Duration::hours(12);

impl Daemon {
    /// Take back the managed agents whose session owners outlived the
    /// previous daemon. Runs before the liveness sweep, so an agent with a
    /// live owner is never retired for lacking a supervisor here.
    pub async fn reattach_owners(self: &Arc<Self>) {
        let candidates: Vec<AgentRecord> = lock(&self.state)
            .registry
            .live()
            .filter(|a| a.managed && a.owner.is_some())
            .cloned()
            .collect();
        for record in candidates {
            let id = record.id.clone();
            // The address is claimed for this record's run through the
            // connect and whatever is installed of its answer. Not to be
            // had only where the id has moved on since the look above, or
            // where another part of the daemon is at the address.
            let Some(address) = self.address_for_reattachment(&record) else {
                tracing::debug!(agent = %id.short(), "the agent's address is not this reattachment's to open");
                continue;
            };
            match supervisor::reattach(self, &record, &address).await {
                Ok(supervisor::Reattached::Running(spawned)) => {
                    let supervising = self.supervision_of(&id, &spawned);
                    let owner_pid = spawned.owner.pid;
                    {
                        let mut state = lock(&self.state);
                        state.install(
                            &supervising,
                            spawned.control.clone(),
                            spawned.session.clone(),
                            true,
                        );
                        state.emit(EventKind::AgentOwnerReattached {
                            agent: id.clone(),
                            owner_pid,
                        });
                    }
                    info!(agent = %id.short(), owner_pid, "reattached to the session owner");
                    supervisor::supervise(self.clone(), supervising, *spawned);
                }
                Ok(supervisor::Reattached::Exited(report)) => {
                    info!(agent = %id.short(), "the agent finished while no daemon was watching");
                    // Nothing of this run is installed here yet: the exit
                    // is the record's while the record carries the run
                    // and no installation holds the agent.
                    let found = self.supervision(
                        &id,
                        &report.owner,
                        Some(report.child.pid),
                        Some(report.child.started_at),
                    );
                    self.recover_owner_exit(report, &found, address);
                }
                Err(error) => {
                    let owner = record.owner.clone().expect("candidates have owners");
                    if !supervisor::owner_alive(&owner) {
                        let reason = format!("session owner lost across restart: {error:#}");
                        warn!(agent = %id.short(), %reason, "cannot reattach");
                        // Nothing of this run was installed here: the
                        // record is ended only while it still carries it.
                        let lost =
                            self.supervision(&id, &owner, record.pid, record.process_started_at);
                        self.owner_lost(&lost, reason);
                        continue;
                    }
                    // The owner lives but did not answer in time: the agent
                    // stays owned, out of the liveness sweep's and restore's
                    // reach, and attachment is retried until the owner
                    // answers, exits or dies. Other recovery is not held up.
                    warn!(agent = %id.short(), %error, "session owner alive but not answering; retrying");
                    let (control, stopped) = tokio::sync::watch::channel(None);
                    let waiting =
                        self.supervision(&id, &owner, record.pid, record.process_started_at);
                    self.install(&waiting, control, None, true);
                    let daemon = self.clone();
                    tokio::spawn(async move {
                        daemon.retry_reattach(record, waiting, stopped).await;
                    });
                }
            }
        }
    }

    /// Keep trying to attach to a living owner. Ends when the owner answers
    /// (supervision resumes, a stop asked meanwhile is delivered), exits
    /// (its report is recorded) or dies (the agent is recorded as lost).
    async fn retry_reattach(
        self: Arc<Self>,
        record: AgentRecord,
        waiting: Supervision,
        stopped: tokio::sync::watch::Receiver<Option<bool>>,
    ) {
        let id = record.id.clone();
        let owner = record.owner.clone().expect("candidates have owners");
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // Each try under the address's claim, for as long as the
            // record is still at this run. A try that cannot have it
            // skips its turn: where the id has moved on, the placeholder
            // is somebody else's to remove and this ends with it.
            let Some(address) = self.address_for_reattachment(&record) else {
                let state = lock(&self.state);
                if !state.carries(&waiting) || !state.holds(&waiting) {
                    tracing::debug!(agent = %id.short(), "a waiting reattachment was overtaken");
                    return;
                }
                continue;
            };
            match supervisor::reattach(&self, &record, &address).await {
                Ok(supervisor::Reattached::Running(spawned)) => {
                    self.reattached(&waiting, &stopped, *spawned);
                    return;
                }
                Ok(supervisor::Reattached::Exited(report)) => {
                    info!(agent = %id.short(), "the agent finished while no daemon was watching");
                    // As the placeholder's: where another installation
                    // holds the agent now, the exit is that one's to
                    // record and acknowledge.
                    self.recover_owner_exit(report, &waiting, address);
                    return;
                }
                Err(error) if supervisor::owner_alive(&owner) => {
                    tracing::debug!(agent = %id.short(), %error, "session owner still not answering");
                }
                Err(error) => {
                    let reason = format!("session owner lost across restart: {error:#}");
                    warn!(agent = %id.short(), %reason, "cannot reattach");
                    self.owner_lost(&waiting, reason);
                    return;
                }
            }
        }
    }

    /// A retry reached the owner it was waiting for. What it does with the
    /// connection goes by what holds the agent now.
    ///
    /// Its own placeholder still in place, the record still carrying the
    /// run: it takes the placeholder's place, with the stop asked of the
    /// placeholder meanwhile. Another installation serving the same live
    /// run (another receiver got there first): it lost, and does nothing.
    /// No stop is forwarded and no relay started, since the owner obeys
    /// its newest connection and a stop from here would end the child the
    /// winner serves; the connection is dropped. Anything else (the record
    /// moved to another start, or ended): the child it reached is no
    /// record's, and is seen to its end, stopped, under a supervision
    /// that holds nothing of the agent's.
    fn reattached(
        self: &Arc<Self>,
        waiting: &Supervision,
        stopped: &tokio::sync::watch::Receiver<Option<bool>>,
        spawned: supervisor::Spawned,
    ) {
        enum Came {
            Installed,
            Lost,
            Orphaned,
        }
        let id = waiting.agent.clone();
        let supervising = self.supervision_of(&id, &spawned);
        let owner_pid = spawned.owner.pid;
        let came = {
            let mut state = lock(&self.state);
            if state.install_after(
                waiting,
                &supervising,
                spawned.control.clone(),
                spawned.session.clone(),
            ) {
                // Stop requests use this same mutex. Read the pending stop
                // and replace its target atomically so neither the
                // placeholder nor the new controller can miss it.
                // The installation above took the record's stop already;
                // this can only raise it.
                if let Some(force) = *stopped.borrow() {
                    spawned.control.send_modify(|pending| {
                        *pending = Some(force || pending.unwrap_or(false));
                    });
                }
                state.emit(EventKind::AgentOwnerReattached {
                    agent: id.clone(),
                    owner_pid,
                });
                Came::Installed
            } else if state.carries(&supervising) {
                Came::Lost
            } else {
                Came::Orphaned
            }
        };
        match came {
            Came::Installed => {
                info!(agent = %id.short(), owner_pid, "reattached to the session owner after retrying");
                supervisor::supervise(self.clone(), supervising, spawned);
            }
            Came::Lost => {
                info!(agent = %id.short(), owner_pid, "another receiver holds this run; the late reattachment lets go");
                drop(spawned);
            }
            Came::Orphaned => {
                warn!(agent = %id.short(), owner_pid, "reattached to an owner whose run is no longer the record's; stopping it");
                spawned.control.send_replace(Some(true));
                supervisor::supervise(self.clone(), supervising, spawned);
            }
        }
    }

    /// A run's owner died where no daemon could see how: say so and end
    /// the run, while the record is live, still carries the run, and the
    /// agent's control is this supervision's or nobody's. A run that
    /// replaced it under the same id is neither reported lost nor ended,
    /// and a run already ended is not reported lost again.
    fn owner_lost(&self, supervision: &Supervision, reason: String) {
        let mut state = lock(&self.state);
        if !state.carries(supervision) || !state.holds(supervision) {
            tracing::debug!(agent = %supervision.agent.short(), "a lost owner's run was already replaced");
            return;
        }
        state.emit(EventKind::AgentOwnerLost {
            agent: supervision.agent.clone(),
            reason: reason.clone(),
        });
        // Gone, with no report of its own at the address (one would have
        // been read as its exit): nobody is left to let go.
        let _ =
            state.end_supervised_leaving(supervision, AgentStatus::Failed { reason }, None, false);
    }

    /// Let go the owners the store still holds as owed their leave
    /// ([`Unacknowledged`]): the ones whose run's exit a daemon committed
    /// and then went away, or could not finish with, before it had
    /// acknowledged them and removed their reports. Read from what the
    /// store kept and not from the registry, whose record of the agent
    /// may be ended, relaunched or gone. Each is its own task: a slow
    /// owner holds up nobody else's, and nothing here waits for them.
    ///
    /// Called before anything is reattached, restored or restarted, and
    /// which addresses may be opened is settled here, in one hold of the
    /// state: each task is handed the claim on its owner's address, or
    /// none where the id runs again (the address is that run's) or
    /// another part of the daemon holds it (a launch that holds it has
    /// waited for the earlier owner to leave already). An owner whose
    /// address is not to be had stays owed. What is started afterwards
    /// under an id whose earlier owner still waits does not get ahead of
    /// this: its launch waits for that owner to leave, and then for the
    /// claim (`supervisor::spawn`).
    pub fn acknowledge_owners(self: &Arc<Self>) {
        let owed: Vec<_> = {
            let mut state = lock(&self.state);
            let owed: Vec<_> = state.unacknowledged.values().cloned().collect();
            owed.into_iter()
                .map(|owed| {
                    let address = state.address_for_acknowledgement(&owed);
                    (owed, address)
                })
                .collect()
        };
        for (owed, address) in owed {
            tokio::spawn(supervisor::acknowledge_owner(self.clone(), owed, address));
        }
    }

    /// Persist a recovered exit before acknowledging its owner, as the
    /// supervision `by`: the current run and installation are checked
    /// under the same lock as the write. Recovery must not retire an agent
    /// that was restarted while attachment was pending, and must not take
    /// the control, the leases or the acknowledgement from another
    /// receiver that holds the run by now.
    ///
    /// `address` is the claim the reattachment that found the report
    /// holds: the acknowledgement that follows opens the address under
    /// it, with no moment in between when another could.
    fn recover_owner_exit(
        self: &Arc<Self>,
        report: agentdocker_core::session::ExitReport,
        by: &Supervision,
        address: crate::daemon::Address,
    ) {
        let (ended, owed) = {
            let mut state = lock(&self.state);
            let ended = state.end_supervised(
                by,
                supervisor::exit_status(&report),
                supervisor::exit_ending(&report),
            );
            let owed = state
                .unacknowledged
                .get(&report.agent)
                .filter(|owed| owed.reported_by(&report))
                .cloned();
            (ended, owed)
        };
        match ended {
            // Acknowledged and its report removed as the owner the store
            // holds as owed, which is then owed nothing more. One whose
            // exit was found written with nothing kept of its owner is
            // acknowledged for the report in hand all the same.
            Ended::Recorded { .. } => match owed {
                // The run this ended is the one the id carried: its
                // address is that owner's still.
                Some(owed) => {
                    tokio::spawn(supervisor::acknowledge_owner(
                        self.clone(),
                        owed,
                        Some(address),
                    ));
                }
                None => {
                    tokio::spawn(supervisor::acknowledge_recovered_exit(
                        self.home.clone(),
                        report,
                        Some(address),
                    ));
                }
            },
            Ended::NotWritten => {
                warn!(agent = %report.agent, "recovered exit not durable; owner report kept without acknowledgement");
            }
            Ended::Superseded { .. } => {
                tracing::debug!(agent = %report.agent, "a recovered exit is not this recovery's to record");
            }
        }
    }

    /// Recheck after asynchronous log preparation, immediately before spawn.
    /// Restore checks may have yielded while a stop, a storage failure or an
    /// expired/reassigned lease changed whether this writer can start.
    #[cfg_attr(windows, allow(dead_code))] // only the Unix supervisor spawns
    pub(crate) fn validate_native_launch(&self, expected: &AgentRecord) -> anyhow::Result<()> {
        self.refresh_policy_for(expected.project.as_ref());
        let mut state = lock(&self.state);
        storage_ready(&state)?;
        if let Some(response) = state.run_refusal(expected) {
            return Err(policies::LaunchDenied(response).into());
        }
        // The statuses a launch may legitimately start from: `created`
        // for a fresh `run`, and an ended one for a restart or a
        // restore, which start the same agent again under its own id.
        // What this rejects is a record that is gone, one whose restore
        // flag changed under it, and — the case the check exists for —
        // one that is already `running` or `stopping`, meaning somebody
        // else started or stopped it while this launch was preparing.
        anyhow::ensure!(
            state.registry.get(&expected.id).is_some_and(|record| {
                matches!(
                    record.status,
                    AgentStatus::Created | AgentStatus::Exited { .. } | AgentStatus::Failed { .. }
                ) && record.spec.restore == expected.spec.restore
                    && record.spec.restart == expected.spec.restart
                    && record.restarts == expected.restarts
            }),
            "launch was cancelled or its starting identity changed"
        );
        if expected.spec.restore {
            let point: Option<RestorePoint> = state
                .store_read("restore protection", |store| {
                    store.document("restore_point", expected.id.as_str())
                })
                .ok_or_else(|| storage_error(&state))?;
            if let Some(point) = point {
                let now = Utc::now();
                anyhow::ensure!(
                    point.leases.iter().all(|held| state
                        .leases
                        .by_holder(&expected.id)
                        .into_iter()
                        .any(|lease| lease.resource == held.resource
                            && lease.mode == held.mode
                            && !lease.is_expired(now))),
                    "restored protection expired or changed before launch"
                );
            }
        }
        Ok(())
    }

    /// Bring back the agents that were running when the last daemon
    /// stopped. Called once at startup, before the liveness sweep can
    /// retire them and take their leases with them.
    ///
    /// Never fatal: an agent whose command or directory has gone is
    /// recorded as failed and the rest still come back.
    pub async fn restore_agents(self: &Arc<Self>) {
        // Not `live()`: how the last daemon ended decides what the store
        // says. A clean shutdown stopped these agents, so their records
        // read `exited`; a crash wrote nothing, so they still read
        // `running`. Either way the process is gone and the agent asked
        // to come back, which is the whole of the question.
        let candidates: Vec<AgentRecord> = {
            let state = lock(&self.state);
            state
                .registry
                .all()
                .filter(|a| a.managed && a.spec.restore && a.container.is_none())
                .cloned()
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        info!(agents = candidates.len(), "restoring agents");
        for record in candidates {
            let id = record.id.clone();
            if let Err(error) = self.restore_one(record).await {
                warn!(agent = %id.short(), %error, "could not restore agent");
                // Storage failure freezes durable protection. Ordinary failures
                // can be recorded and released because no writer was started.
                let mut state = lock(&self.state);
                if state.storage_error.is_some() {
                    break;
                }
                let status = AgentStatus::Failed {
                    reason: format!("could not be restored: {error:#}"),
                };
                if let Some(mut record) = state.registry.get(&id).cloned() {
                    // The restore's own failure, not how its last run ended.
                    record.end_run(status.clone(), None);
                    record.finished_at = Some(Utc::now());
                    record.last_seen = Utc::now();
                    let event = Event::new(
                        EventKind::AgentExited {
                            agent: id.clone(),
                            status: status.clone(),
                            ending: None,
                        },
                        Utc::now(),
                    );
                    let committed = state.transition(
                        "restore failure",
                        event,
                        |store, event| store.agent_transition(&record, event),
                        |state| {
                            *state
                                .registry
                                .get_mut(&id)
                                .expect("restore identity retained") = record.clone();
                        },
                    );
                    if committed != Persisted::Committed {
                        break;
                    }
                }
                if state
                    .store_op("restore_point", |store| {
                        store.delete_document("restore_point", id.as_str())
                    })
                    .is_none()
                {
                    break;
                }
                state.release_all(id.as_str(), None, SummarySource::Explicit, false, None);
                if state.storage_error.is_some() {
                    break;
                }
            }
        }
    }

    /// Record what each restorable agent holds, just before the daemon
    /// stops them. Stopping an agent correctly releases its leases, so
    /// this is the only moment the answer still exists.
    pub fn save_restore_points(self: &Arc<Self>) {
        let mut state = lock(&self.state);
        let restorable: Vec<AgentId> = state
            .registry
            .live()
            .filter(|a| a.managed && a.spec.restore && a.container.is_none())
            .map(|a| a.id.clone())
            .collect();
        let now = Utc::now();
        for id in restorable {
            let leases: Vec<HeldLease> = state
                .leases
                .by_holder(&id)
                .into_iter()
                .map(|lease| HeldLease {
                    resource: lease.resource.clone(),
                    mode: lease.mode,
                    note: lease.note.clone(),
                })
                .collect();
            let point = RestorePoint { at: now, leases };
            state.store_op("restore_point", |store| {
                store.put_document("restore_point", id.as_str(), &point)
            });
        }
    }

    /// An agent stopped on purpose stays stopped. Clearing the flag says
    /// so in the record itself rather than in state nobody can see.
    pub(super) fn clear_restore(self: &Arc<Self>, id: &AgentId) -> bool {
        let mut state = lock(&self.state);
        let Some(current) = state.registry.get(id) else {
            return true;
        };
        if !current.spec.restore {
            return true;
        }
        let mut record = current.clone();
        record.spec.restore = false;
        let event = Event::new(
            EventKind::AgentRestoreCleared {
                agent: record.id.clone(),
            },
            Utc::now(),
        );
        // The intent stays until its clearing is durable: a fenced or
        // failed write leaves memory saying what the disk still says.
        state.transition(
            "restore intent",
            event,
            |store, event| {
                store.agent_transition(&record, event)?;
                store.delete_document("restore_point", id.as_str())
            },
            |state| {
                *state.registry.get_mut(id).expect("resolved agent") = record.clone();
            },
        ) == Persisted::Committed
    }

    async fn restore_one(self: &Arc<Self>, record: AgentRecord) -> anyhow::Result<()> {
        let _admitted = self
            .admit_background()
            .map_err(|error| anyhow::anyhow!("restore refused: {error:?}"))?;
        let id = record.id.clone();
        // Process inspection is host I/O: do it without the coordination lock.
        if record.process_group.is_some_and(supervisor::group_exists) {
            warn!(agent = %id.short(), "process group is still alive; not restoring");
            return Ok(());
        }
        let Some((record, reclaimed)) = self.prepare_restore(&record)? else {
            return Ok(());
        };
        if watchable(&record) {
            self.ensure_watched(&record, super::WATCHER_LAUNCH_TIMEOUT)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        let mut brief = self.brief(&record).await?;
        brief.reclaimed = reclaimed;
        {
            let state = lock(&self.state);
            storage_ready(&state)?;
            // A stop may arrive while attachment/content checks are pending.
            anyhow::ensure!(
                state
                    .registry
                    .get(&id)
                    .is_some_and(|current| current.spec.restore),
                "restoration cancelled by explicit stop"
            );
        }
        let mut spawned = supervisor::spawn(self, &record).await?;
        let pid = spawned.pid;
        let process_started_at = Some(spawned.process_started_at);
        let supervising = self.supervision_of(&id, &spawned);
        let persisted = {
            let mut state = lock(&self.state);
            // Supervision must own even a child whose registration fails.
            state.install(
                &supervising,
                spawned.control.clone(),
                spawned.session.clone(),
                false,
            );
            let mut running = state.registry.get(&id).cloned().unwrap_or(record.clone());
            let cancelled = !running.spec.restore || state.run_refusal(&record).is_some();
            running.pid = Some(pid);
            running.process_started_at = process_started_at;
            running.process_group = Some(pid);
            running.owner = Some(spawned.owner.clone());
            running.status = AgentStatus::Running;
            // A new run, committed with `agent_restored`: the stop the
            // daemon's own shutdown asked of the last one is not its.
            running.begin_run();
            running.started_at = Some(Utc::now());
            running.finished_at = None;
            running.last_seen = Utc::now();
            let event = Event::new(
                EventKind::AgentRestored {
                    agent: id.clone(),
                    pid: Some(pid),
                    stale: brief.stale.len(),
                },
                Utc::now(),
            );
            // The supervisor owns the child/PID on every path. Expose the
            // Running record only alongside its committed restore event: a
            // write the fence skipped commits nothing, so nothing is exposed
            // and the child is stopped below like any failed completion.
            let committed = !cancelled
                && state.transition(
                    "restore completion",
                    event,
                    |store, event| store.finish_restore(&running, event),
                    |state| {
                        *state
                            .registry
                            .get_mut(&id)
                            .expect("restore identity retained") = running.clone();
                    },
                ) == Persisted::Committed;
            if committed {
                state.written(&supervising);
                state.send(
                    "agentd".to_owned(),
                    Destination::Agent(id.clone()),
                    "restored".to_owned(),
                    brief.payload(&record),
                    None,
                );
            }
            committed
        };
        let activation_error = if persisted {
            spawned.activate("restored").await.err()
        } else {
            None
        };
        if !persisted || activation_error.is_some() {
            // Kill through the child we own; the supervisor reaps the leader
            // and waits for descendants before releasing any protection.
            spawned.control.send_replace(Some(true));
        }
        let supervision = supervisor::supervise(self.clone(), supervising, spawned);
        if !persisted || activation_error.is_some() {
            if tokio::time::timeout(SUPERVISION_STOP_TIMEOUT, supervision)
                .await
                .is_err()
            {
                warn!(agent = %id.short(), "restore cleanup still supervised; protection retained");
            }
            // The supervisor records exit and releases protection only after
            // confirmed cleanup; a timeout retains that responsibility.
            if let Some(error) = activation_error {
                warn!(agent = %id.short(), %error, "restored command could not execute");
            }
            return Ok(());
        }
        info!(agent = %id.short(), name = %record.spec.name, pid, "restored");
        Ok(())
    }

    /// Stage a live starting identity, the complete required lease set and
    /// replay events atomically. Retain the point until launch is recorded so
    /// a restart between preparation and spawn can recover the same intent.
    fn prepare_restore(
        &self,
        previous: &AgentRecord,
    ) -> anyhow::Result<Option<(AgentRecord, Vec<String>)>> {
        let mut state = lock(&self.state);
        storage_ready(&state)?;
        let point: Option<RestorePoint> = state
            .store_read("restore_point", |store| {
                store.document("restore_point", previous.id.as_str())
            })
            .ok_or_else(|| storage_error(&state))?;
        let now = Utc::now();
        let point = match point {
            Some(point) if now - point.at < RESTORE_POINT_LIFE => point,
            Some(_) => return Ok(None),
            None if !previous.status.is_live() || previous.status == AgentStatus::Created => {
                return Ok(None);
            }
            None => RestorePoint {
                at: now,
                leases: state
                    .leases
                    .by_holder(&previous.id)
                    .into_iter()
                    .map(|lease| HeldLease {
                        resource: lease.resource.clone(),
                        mode: lease.mode,
                        note: lease.note.clone(),
                    })
                    .collect(),
            },
        };
        let Some(current) = state.registry.get(&previous.id) else {
            return Ok(None);
        };
        if !current.spec.restore || current.pid != previous.pid || current.status != previous.status
        {
            return Ok(None);
        }
        anyhow::ensure!(
            !state
                .registry
                .live()
                .any(|agent| agent.id != previous.id && agent.spec.name == previous.spec.name),
            "another live agent now owns this name"
        );
        anyhow::ensure!(
            state.removal_refuses_record(current).is_none(),
            "its worktree is being removed"
        );
        let mut record = current.clone();
        record.status = AgentStatus::Created;
        record.begin_run();
        record.pid = None;
        record.process_started_at = None;
        record.process_group = None;
        record.finished_at = None;
        record.last_seen = now;
        // Claiming on a trial table expires old entries. Persist expiration
        // with its events first, so swapping in that table loses no evidence.
        state.expire_leases_at(now);
        storage_ready(&state)?;
        let mut planned = state.leases.clone();
        let mut leases = Vec::new();
        let mut reclaimed = Vec::new();
        for held in &point.leases {
            // A lease it held is not taken back in a worktree on its way
            // out: this claims on the table itself, past the claim loop.
            anyhow::ensure!(
                state.removal_refuses_claim(&held.resource).is_none(),
                "a lease it held is in a worktree being removed"
            );
            if planned.by_holder(&record.id).into_iter().any(|lease| {
                lease.resource == held.resource && lease.mode == held.mode && !lease.is_expired(now)
            }) {
                continue;
            }
            let claimed = planned.claim(
                held.resource.clone(),
                record.id.clone(),
                held.mode,
                ttl(DEFAULT_LEASE_TTL_SECS),
                held.note.clone(),
                now,
            )?;
            let mut lease = match claimed {
                Claimed::New(lease) | Claimed::Renewed(lease) => lease,
            };
            lease.change_seq = Some(
                state
                    .store_read("lease ledger boundary", |store| store.change_watermark())
                    .ok_or_else(|| storage_error(&state))?,
            );
            planned.restore(lease.clone());
            reclaimed.push(lease.resource.to_string());
            leases.push(lease);
        }
        let mut events: Vec<Event> = leases
            .iter()
            .map(|lease| {
                Event::new(
                    EventKind::LeaseClaimed {
                        lease: lease.clone(),
                    },
                    now,
                )
            })
            .collect();
        events.push(Event::new(
            EventKind::AgentRestoring {
                agent: record.id.clone(),
            },
            now,
        ));
        let committed = state.commit(
            "restore preparation",
            events,
            |store, events| store.prepare_restore(&record, &point, &leases, events),
            |state, _, ()| {
                state.leases = planned;
                *state
                    .registry
                    .get_mut(&record.id)
                    .expect("restore identity retained") = record.clone();
            },
        );
        if committed != Persisted::Committed {
            return Err(storage_error(&state));
        }
        Ok(Some((record, reclaimed)))
    }

    /// Everything the agent needs to pick up where it left off.
    async fn brief(self: &Arc<Self>, record: &AgentRecord) -> anyhow::Result<Brief> {
        let reads: Vec<ReadMark> = {
            let mut state = lock(&self.state);
            state
                .store_read("restore reads", |store| {
                    store.document("reads", record.id.as_str())
                })
                .ok_or_else(|| storage_error(&state))?
                .unwrap_or_default()
        };
        let read_count = reads.len();
        // Content hashing touches the disk, so it does not hold the lock.
        let stale = tokio::task::spawn_blocking(move || check_reads(&reads))
            .await?
            .into_iter()
            .map(|path| path.path)
            .collect();

        let mut state = lock(&self.state);
        let checkpoint = state
            .store_read("restore checkpoint", |store| {
                store.documents::<Checkpoint>("checkpoint", Some(&record.id))
            })
            .ok_or_else(|| storage_error(&state))?
            .into_iter()
            .max_by_key(|c| c.created_at);
        let leases = state
            .leases
            .by_holder(&record.id)
            .into_iter()
            .map(|lease| lease.resource.to_string())
            .collect();
        let cursor = record
            .project
            .as_ref()
            .and_then(|project| state.cursor(record.id.as_str(), &project.id()));
        storage_ready(&state)?;
        Ok(Brief {
            checkpoint,
            read_count,
            stale,
            leases,
            reclaimed: Vec::new(),
            cursor,
        })
    }
}

fn storage_error(state: &State) -> anyhow::Error {
    if state.storage_error.is_none() && state.fenced() {
        return anyhow::anyhow!(
            "coordination is being transferred; restoration is left to the daemon that writes next"
        );
    }
    anyhow::anyhow!(
        "storage unavailable: {}",
        state.storage_error.as_deref().unwrap_or("unknown failure")
    )
}

fn storage_ready(state: &State) -> anyhow::Result<()> {
    if state.storage_error.is_some() {
        Err(storage_error(state))
    } else {
        Ok(())
    }
}

/// What a restored agent is told.
struct Brief {
    checkpoint: Option<Checkpoint>,
    read_count: usize,
    stale: Vec<PathBuf>,
    leases: Vec<String>,
    /// The subset of `leases` that had to be put back, as opposed to
    /// the ones it never lost. `brief` runs after the reclaim, so
    /// `leases` already includes these.
    reclaimed: Vec<String>,
    cursor: Option<u64>,
}

impl Brief {
    fn payload(&self, record: &AgentRecord) -> Value {
        let mut text = format!(
            "You were relaunched after agentd restarted. You are still {}, so your read set, \
             journal cursor, checkpoints and leases are the ones you had.",
            record.spec.name
        );
        if let Some(checkpoint) = &self.checkpoint {
            text.push_str(&format!(
                " Your last checkpoint ({}) was: {}.",
                checkpoint.id, checkpoint.task
            ));
            if !checkpoint.next_steps.is_empty() {
                text.push_str(&format!(
                    " Next steps you recorded: {}.",
                    checkpoint.next_steps.join("; ")
                ));
            }
            text.push_str(" `resume_checkpoint` on it for the full context.");
        }
        if self.stale.is_empty() {
            text.push_str(" Nothing you had read changed while you were down.");
        } else {
            text.push_str(&format!(
                " {} path(s) you had read changed while you were down; reread them before \
                 editing: {}.",
                self.stale.len(),
                self.stale
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.leases.is_empty() {
            text.push_str(&format!(" You still hold {}.", self.leases.join(", ")));
        }
        json!({
            "text": text,
            "restored": true,
            "checkpoint": self.checkpoint.as_ref().map(|c| c.id.clone()),
            "task": self.checkpoint.as_ref().map(|c| c.task.clone()),
            "next_steps": self.checkpoint.as_ref().map(|c| c.next_steps.clone()),
            "reads": self.read_count,
            "stale": self.stale,
            "leases": self.leases,
            "reclaimed_leases": self.reclaimed,
            "journal_cursor": self.cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    use crate::daemon::Reconnect;
    use agentdocker_core::session::{
        ChildIdentity, ExitReport, OwnerCommand, SessionOwner, Unacknowledged,
    };

    /// A managed, running record carrying one run, with a policy that
    /// would start it again were its end believed.
    fn carrying(owner: &SessionOwner, pid: u32) -> AgentRecord {
        let mut record = AgentRecord::new(
            agentdocker_core::AgentSpec {
                name: "worker".into(),
                restart: agentdocker_core::RestartPolicy::Always,
                ..Default::default()
            },
            true,
            Utc::now(),
        );
        record.status = AgentStatus::Running;
        record.owner = Some(owner.clone());
        record.pid = Some(pid);
        record.process_started_at = Some(owner.started_at);
        record.process_group = Some(pid);
        record
    }

    /// A daemon holding one record that carries a run of `owner`.
    fn holding(dir: &TempDir, owner: &SessionOwner) -> (Arc<Daemon>, AgentId) {
        let daemon = Arc::new(
            Daemon::open(dir.path().join("state"), dir.path().join("daemon.sock")).unwrap(),
        );
        let record = carrying(owner, owner.pid);
        let id = record.id.clone();
        assert!(matches!(
            daemon.insert_record_for_test(record),
            Response::Agent { .. }
        ));
        (daemon, id)
    }

    fn an_owner(later: i64) -> SessionOwner {
        SessionOwner {
            pid: std::process::id(),
            started_at: Utc::now() + chrono::Duration::seconds(later),
        }
    }

    /// A supervision of the run `owner` holds, as one that found it on the
    /// record names it.
    fn of(daemon: &Daemon, id: &AgentId, owner: &SessionOwner) -> Supervision {
        daemon.supervision(id, owner, Some(owner.pid), Some(owner.started_at))
    }

    /// The record goes back to starting, as a relaunch commits it: a new
    /// start with no run written yet.
    fn relaunched(daemon: &Daemon, id: &AgentId) {
        let mut state = lock(&daemon.state);
        let starting = state.registry.get_mut(id).unwrap();
        starting.status = AgentStatus::Created;
        starting.owner = None;
        starting.pid = None;
        starting.process_started_at = None;
        starting.finished_at = None;
    }

    fn installed(daemon: &Daemon, id: &AgentId, control: &watch::Sender<Option<bool>>) -> bool {
        lock(&daemon.state)
            .control(id)
            .is_some_and(|there| there.same_channel(control))
    }

    fn terminal_is(daemon: &Daemon, id: &AgentId, terminal: &supervisor::Session) -> bool {
        daemon
            .session(id)
            .is_some_and(|there| there.input.same_channel(&terminal.input))
    }

    /// What an old supervision asks at its end names itself, never the
    /// agent id. Here one is overtaken while it is still at work: by a new
    /// run under the same id (a relaunch after the record was ended some
    /// other way), and by another receiver for the very same run. Either
    /// way the terminal, the control, the record and the socket that are
    /// there now are the later installation's, and stay; nothing is
    /// restarted on the old one's word. The old owner is let go where its
    /// run is no longer the record's, and left to the receiver that holds
    /// the run where it still is.
    #[tokio::test]
    async fn an_overtaken_supervision_ends_nothing_of_what_replaced_it() {
        for same_run in [false, true] {
            let dir = TempDir::new().unwrap();
            let old_owner = an_owner(0);
            let new_owner = if same_run {
                old_owner.clone()
            } else {
                an_owner(1)
            };
            let (daemon, id) = holding(&dir, &new_owner);
            let (spawned, peer) = supervisor::spawned_for_test(
                old_owner.clone(),
                old_owner.pid,
                old_owner.started_at,
                false,
            )
            .await;
            let old = daemon.supervision_of(&id, &spawned);
            daemon.install(
                &old,
                spawned.control.clone(),
                Some(supervisor::Session::for_test()),
                true,
            );

            // The id is taken over while the old supervision still runs.
            let (control, _stop) = watch::channel(None);
            let terminal = supervisor::Session::for_test();
            let new = of(&daemon, &id, &new_owner);
            daemon.install(&new, control.clone(), Some(terminal.clone()), true);
            // And its owner serves on the id's socket, holding the id's lock.
            #[cfg(unix)]
            let socket = agentdocker_core::session::socket_path(&daemon.home, &id);
            #[cfg(unix)]
            let _serving = {
                std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
                std::fs::write(&socket, b"").unwrap();
                agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
                    .unwrap()
                    .expect("the new owner holds the lock")
            };

            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                supervisor::supervise(daemon.clone(), old.clone(), spawned),
            )
            .await
            .expect("the old supervision ends")
            .unwrap();

            let sent = supervisor::sent_for_test(peer).await;
            let stop = OwnerCommand::Stop { force: true };
            if same_run {
                assert_eq!(sent, [stop], "the run's owner is its receiver's to let go");
            } else {
                assert_eq!(sent, [stop, OwnerCommand::Acknowledge]);
            }
            {
                let state = lock(&daemon.state);
                let after = state.registry.get(&id).unwrap();
                assert_eq!(after.status, AgentStatus::Running, "same_run={same_run}");
                assert_eq!(after.restarts, 0);
                assert!(state.pending_restarts.is_empty(), "nothing is restarted");
                assert!(state.holds(&new) && !state.holds(&old));
            }
            assert!(installed(&daemon, &id, &control), "the later control stays");
            assert!(terminal_is(&daemon, &id, &terminal), "and its terminal");
            #[cfg(unix)]
            assert!(socket.exists(), "a socket its owner still serves on stays");

            // The later supervision ends what is its own, terminal included.
            assert!(matches!(
                daemon.end_supervised(&new, AgentStatus::Exited { code: Some(0) }, None),
                Ended::Recorded { .. }
            ));
            assert!(lock(&daemon.state).control(&id).is_none());
            assert!(daemon.session(&id).is_none());
            assert!(!daemon.is_live(&id));
        }
    }

    /// Who may end the record's run is one question, and whose entry is in
    /// the map another. With no installation in place a supervision ends
    /// only the run it names. With its own in place and its run once
    /// written, it still ends nothing of a record that has moved to
    /// another start, though its entry is taken out. Only a launch whose
    /// start is on no record yet ends a record by its installation alone.
    #[tokio::test]
    async fn a_supervision_ends_only_the_run_that_is_its_own() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let failed = || AgentStatus::Exited { code: Some(1) };
        // Nothing in place, another run named: not its.
        let stale = of(&daemon, &id, &an_owner(1));
        assert_eq!(
            daemon.end_supervised(&stale, failed(), None),
            Ended::Superseded { same_run: false }
        );
        assert!(daemon.is_live(&id));
        // Its control still in place, its run once on the record, and the
        // record relaunched since without a run written: an old callback
        // with its control still present. Not its, and its entry goes.
        let before = of(&daemon, &id, &owner);
        let (old_control, _old_stop) = watch::channel(None);
        daemon.install(&before, old_control, None, true);
        relaunched(&daemon, &id);
        assert!(!lock(&daemon.state).holds(&before));
        assert_eq!(
            daemon.end_supervised(&before, failed(), None),
            Ended::Superseded { same_run: false }
        );
        assert!(daemon.is_live(&id), "the new start is not ended");
        assert!(lock(&daemon.state).control(&id).is_none());
        // Nothing in place, the record between Created and registration:
        // still not the old supervision's.
        assert_eq!(
            daemon.end_supervised(&before, failed(), None),
            Ended::Superseded { same_run: false }
        );
        assert!(daemon.is_live(&id));
        // The launch that owns the unwritten start: its installation is
        // in place and its run on no record yet. Its failure is the
        // record's.
        let launching = of(&daemon, &id, &an_owner(2));
        let (control, _stop) = watch::channel(None);
        daemon.install(&launching, control, None, false);
        assert!(lock(&daemon.state).holds(&launching));
        assert!(matches!(
            daemon.end_supervised(&launching, failed(), None),
            Ended::Recorded { .. }
        ));
        assert!(!daemon.is_live(&id));
        daemon.clear_restart(&id);
    }

    /// A record can lack the child's birth (it could not be read, or an
    /// older daemon wrote the row). A supervision whose own installation
    /// is in place still ends that run: the same owner and child are
    /// enough there. With nothing in place the record must say all of it,
    /// and another owner or child is another run either way.
    #[tokio::test]
    async fn a_record_without_the_childs_birth_is_still_its_supervisions_to_end() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .process_started_at = None;
        let supervising = of(&daemon, &id, &owner);
        // Nothing in place: not proven.
        assert!(!lock(&daemon.state).holds(&supervising));
        let (control, _stop) = watch::channel(None);
        daemon.install(&supervising, control, None, true);
        assert!(lock(&daemon.state).holds(&supervising));
        // Another child under the same owner is another run.
        lock(&daemon.state).registry.get_mut(&id).unwrap().pid = Some(owner.pid + 1);
        assert!(!lock(&daemon.state).holds(&supervising));
        lock(&daemon.state).registry.get_mut(&id).unwrap().pid = Some(owner.pid);
        assert!(matches!(
            daemon.end_supervised(&supervising, AgentStatus::Exited { code: Some(0) }, None),
            Ended::Recorded { .. }
        ));
        assert!(!daemon.is_live(&id));
        daemon.clear_restart(&id);
    }

    /// A retry that reattaches takes the place of the placeholder it
    /// installed, on the run the record still carries, and of nothing
    /// else: not of an empty slot (its placeholder retired, the next start
    /// committed and not yet registered), where it would become the next
    /// run's stop target and could end it; and not of a later
    /// installation.
    #[tokio::test]
    async fn a_late_reattachment_replaces_only_its_own_placeholder() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, _stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        // Its own placeholder, its run on the record: replaced.
        let reattached = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        assert!(lock(&daemon.state).install_after(&waiting, &reattached, control.clone(), None));
        assert!(lock(&daemon.state).holds(&reattached));
        // Not its placeholder any more: a second one is refused.
        let late = of(&daemon, &id, &owner);
        let (late_control, _late_stop) = watch::channel(None);
        assert!(!lock(&daemon.state).install_after(&waiting, &late, late_control, None));
        assert!(installed(&daemon, &id, &control));

        // The placeholder retired with its run, and the next start
        // committed under the same id before the retry came back.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, _stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        daemon.mark_exited(&id, AgentStatus::Exited { code: Some(1) });
        assert!(lock(&daemon.state).control(&id).is_none());
        relaunched(&daemon, &id);
        let reattached = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        assert!(
            !lock(&daemon.state).install_after(&waiting, &reattached, control, None),
            "an empty slot is not its placeholder"
        );
        assert!(lock(&daemon.state).control(&id).is_none());
        // Nor is the next start its to end, or to report lost.
        let mut events = daemon.subscribe_events();
        assert_eq!(
            daemon.end_supervised(&reattached, AgentStatus::Exited { code: Some(1) }, None),
            Ended::Superseded { same_run: false }
        );
        daemon.owner_lost(&waiting, "session owner lost across restart".into());
        assert!(daemon.is_live(&id));
        assert!(events.try_recv().is_err(), "nothing was said");
    }

    /// An owner found dead is reported lost once, and its run ended, only
    /// while the record is live and carries that run: not after it was
    /// replaced, and not a second time after its end was recorded (the
    /// ended record still carries the owner and the child).
    #[tokio::test]
    async fn an_owner_is_reported_lost_once_and_only_for_the_run_on_the_record() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let mut events = daemon.subscribe_events();
        let mut lost = || {
            let mut said = 0;
            while let Ok(event) = events.try_recv() {
                if matches!(event.kind, EventKind::AgentOwnerLost { .. }) {
                    said += 1;
                }
            }
            said
        };
        let reason = || "session owner lost across restart".to_owned();
        // Another receiver holds the run: not this one's to report.
        let waiting = of(&daemon, &id, &owner);
        let holder = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        daemon.install(&holder, control, None, true);
        daemon.owner_lost(&waiting, reason());
        assert!(daemon.is_live(&id));
        assert_eq!(lost(), 0);
        // The one that holds it: said, and ended.
        daemon.owner_lost(&holder, reason());
        assert!(!daemon.is_live(&id));
        assert_eq!(lost(), 1);
        // Again, after the end: nothing.
        daemon.owner_lost(&holder, reason());
        daemon.owner_lost(&waiting, reason());
        assert_eq!(lost(), 0);
        daemon.clear_restart(&id);
    }

    /// A retry that reaches its owner after another receiver took the same
    /// live run has lost: it forwards no stop and starts no relay, since
    /// the owner obeys its newest connection and a stop from here would
    /// end the child the winner is serving. The winner keeps its control
    /// and terminal. Where instead the record has moved to another start,
    /// the child it reached is no record's, and is stopped.
    #[tokio::test]
    async fn a_reattachment_that_lost_to_another_receiver_stops_nothing() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        // Another receiver for the same run got there first.
        let winner = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        let terminal = supervisor::Session::for_test();
        daemon.install(&winner, control.clone(), Some(terminal.clone()), true);
        // The retry comes back, attached to the living, activated owner,
        // with a terminal of its own. No stop was asked.
        let (spawned, peer) =
            supervisor::spawned_for_test(owner.clone(), owner.pid, owner.started_at, true).await;
        let spawned = spawned.with_session_for_test(supervisor::Session::for_test());
        daemon.reattached(&waiting, &stopped, spawned);
        assert_eq!(
            supervisor::sent_for_test(peer).await,
            [],
            "the owner hears nothing from the loser"
        );
        assert!(
            installed(&daemon, &id, &control),
            "the winner keeps control"
        );
        assert!(terminal_is(&daemon, &id, &terminal), "and its terminal");
        assert!(lock(&daemon.state).holds(&winner));
        assert_eq!(
            lock(&daemon.state).registry.get(&id).unwrap().status,
            AgentStatus::Running
        );

        // The record moved to another start instead: the child the retry
        // reached is stopped, and the new start is left alone.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        daemon.mark_exited(&id, AgentStatus::Exited { code: Some(1) });
        relaunched(&daemon, &id);
        let (spawned, peer) =
            supervisor::spawned_for_test(owner.clone(), owner.pid, owner.started_at, true).await;
        daemon.reattached(&waiting, &stopped, spawned);
        let sent = supervisor::sent_for_test(peer).await;
        assert_eq!(sent.first(), Some(&OwnerCommand::Stop { force: true }));
        assert!(lock(&daemon.state).control(&id).is_none());
        assert_eq!(
            lock(&daemon.state).registry.get(&id).unwrap().status,
            AgentStatus::Created
        );
    }

    /// A saved exit is recorded by whoever holds the run. Returned to a
    /// retry whose placeholder another receiver has replaced, it changes
    /// nothing: that receiver keeps its control, the leases stay, and the
    /// exit and its acknowledgement are its. Found at startup with nothing
    /// installed, it is recorded, as before.
    #[tokio::test]
    async fn a_saved_exit_is_recorded_only_by_whoever_holds_the_run() {
        let owner = an_owner(0);
        let report = |id: &AgentId| ExitReport {
            agent: id.clone(),
            owner: owner.clone(),
            child: ChildIdentity {
                pid: owner.pid,
                started_at: owner.started_at,
                tty: false,
            },
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: None,
        };
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, _stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        let holder = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        daemon.install(&holder, control.clone(), None, true);
        daemon.recover_owner_exit(report(&id), &waiting, claimed(&daemon, &id));
        assert!(daemon.is_live(&id), "the run is its holder's to end");
        assert!(installed(&daemon, &id, &control));
        assert!(lock(&daemon.state).holds(&holder));
        // The holder records it.
        daemon.recover_owner_exit(report(&id), &holder, claimed(&daemon, &id));
        assert!(!daemon.is_live(&id));
        daemon.clear_restart(&id);

        // Ordinary startup recovery: nothing installed.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let found = of(&daemon, &id, &owner);
        daemon.recover_owner_exit(report(&id), &found, claimed(&daemon, &id));
        assert!(!daemon.is_live(&id));
        assert_eq!(
            lock(&daemon.state).registry.get(&id).unwrap().status,
            AgentStatus::Exited { code: Some(0) }
        );
        daemon.clear_restart(&id);
    }

    /// The terminal an attachment reaches and the control a stop reaches
    /// are one installation's: they go in together and come out together.
    /// A retry whose swap succeeded has nothing left to publish afterwards
    /// that could land over a later installation; an installation with no
    /// terminal leaves none behind from the one before; and the end of an
    /// overtaken supervision takes no terminal that is not its own.
    #[tokio::test]
    async fn a_terminal_and_its_control_are_one_installations() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let waiting = of(&daemon, &id, &owner);
        let (placeholder, _stopped) = watch::channel(None);
        daemon.install(&waiting, placeholder, None, true);
        assert!(daemon.session(&id).is_none());
        // A reattaches with its terminal: both are there at once.
        let a = of(&daemon, &id, &owner);
        let (a_control, _a_stop) = watch::channel(None);
        let a_terminal = supervisor::Session::for_test();
        assert!(lock(&daemon.state).install_after(
            &waiting,
            &a,
            a_control.clone(),
            Some(a_terminal.clone())
        ));
        assert!(installed(&daemon, &id, &a_control) && terminal_is(&daemon, &id, &a_terminal));
        // B takes the run over with its own.
        let b = of(&daemon, &id, &owner);
        let (b_control, _b_stop) = watch::channel(None);
        let b_terminal = supervisor::Session::for_test();
        daemon.install(&b, b_control.clone(), Some(b_terminal.clone()), true);
        assert!(installed(&daemon, &id, &b_control) && terminal_is(&daemon, &id, &b_terminal));
        // A ends: neither is touched.
        assert_eq!(
            daemon.end_supervised(&a, AgentStatus::Exited { code: Some(0) }, None),
            Ended::Superseded { same_run: true }
        );
        assert!(installed(&daemon, &id, &b_control) && terminal_is(&daemon, &id, &b_terminal));
        assert_eq!(daemon.terminals().len(), 1);
        // C takes it over with no terminal: none is left from B.
        let c = of(&daemon, &id, &owner);
        let (c_control, _c_stop) = watch::channel(None);
        daemon.install(&c, c_control.clone(), None, true);
        assert!(installed(&daemon, &id, &c_control));
        assert!(daemon.session(&id).is_none());
        assert!(daemon.terminals().is_empty());
    }

    /// A launcher whose run another receiver serves by now does not kill
    /// the owner for outliving it. Its owner is a child process here, as a
    /// launch's is; the old code waited five seconds for it and then
    /// killed it, cutting short the time the owner gives its current
    /// receiver to acknowledge the exit. The supervision ends at once,
    /// and the owner lives on.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_owner_another_receiver_serves_outlives_the_launcher_that_started_it() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let process = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let process_id = process.id();
        let (spawned, _peer) =
            supervisor::spawned_for_test(owner.clone(), owner.pid, owner.started_at, false).await;
        let spawned = spawned.with_owner_process_for_test(process);
        let launcher = daemon.supervision_of(&id, &spawned);
        daemon.install(&launcher, spawned.control.clone(), None, true);
        // Another receiver takes the same run.
        let receiver = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        daemon.install(&receiver, control.clone(), None, true);

        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            supervisor::supervise(daemon.clone(), launcher, spawned),
        )
        .await
        .expect("it ends without waiting the owner out")
        .unwrap();
        assert!(
            agentdocker_host::procinfo::alive(process_id),
            "the owner was not killed"
        );
        assert!(installed(&daemon, &id, &control));
        assert!(daemon.is_live(&id));
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(process_id as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    /// A restart is for one ending. A supervision asks for it on the
    /// ending the record holds, not on its own word: an end found already
    /// written as a success is not restarted because a late callback
    /// called it a failure. And a later ending is not this one's.
    #[tokio::test]
    async fn a_restart_goes_by_the_ending_the_record_holds() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.spec.restart = agentdocker_core::RestartPolicy::OnFailure { max: 3 };
        }
        // Recorded as a success, some other way.
        let done = AgentStatus::Exited { code: Some(0) };
        daemon.mark_exited(&id, done.clone());
        // The supervision's late word is a failure.
        let supervising = of(&daemon, &id, &owner);
        let late = AgentStatus::Failed {
            reason: "its owner went away".into(),
        };
        let Ended::Recorded {
            finished_at,
            status,
        } = daemon.end_supervised(&supervising, late, None)
        else {
            panic!("the end is the record's");
        };
        assert_eq!(status, done, "the ending the record holds");
        daemon.consider_restart_of(&id, &status, finished_at);
        assert!(lock(&daemon.state).pending_restarts.is_empty());
        // A failure the record holds is restarted, for that ending only.
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.status = AgentStatus::Exited { code: Some(1) };
            // Many attempts in, so the delay outlasts the test.
            record.spec.restart = agentdocker_core::RestartPolicy::Always;
            record.restarts = 8;
            record.finished_at = Some(Utc::now());
        }
        let failed = AgentStatus::Exited { code: Some(1) };
        let ended = lock(&daemon.state).registry.get(&id).unwrap().finished_at;
        let later = ended.map(|at| at + chrono::Duration::seconds(5));
        daemon.consider_restart_of(&id, &failed, later);
        assert!(lock(&daemon.state).pending_restarts.is_empty());
        daemon.consider_restart_of(&id, &failed, ended);
        assert!(lock(&daemon.state).pending_restarts.contains_key(&id));
        lock(&daemon.state).release_restart(&id, ended);
    }

    /// Two runs under one id, the first one's restart still waiting when
    /// the second ends. The second gets a delay of its own; the first
    /// one's timer, waking, starts nothing on its deadline and leaves the
    /// second's marker as it is, phase included; and releasing the first
    /// one's marker takes nothing of the second's.
    #[tokio::test]
    async fn a_later_run_under_the_same_id_gets_its_own_restart() {
        use crate::daemon::restarts::Attempt;
        use agentdocker_core::restart::Phase;
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let failed = AgentStatus::Exited { code: Some(1) };
        let first = Some(Utc::now());
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.status = failed.clone();
            // Many attempts in, so both delays outlast the test.
            record.restarts = 8;
            record.finished_at = first;
        }
        daemon.consider_restart(&id, &failed);
        assert_eq!(lock(&daemon.state).restart_endings.get(&id), Some(&first));
        // Relaunched and ended again while the first delay runs.
        let second = first.map(|at| at + chrono::Duration::seconds(1));
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .finished_at = second;
        daemon.consider_restart(&id, &failed);
        assert_eq!(
            lock(&daemon.state).restart_endings.get(&id),
            Some(&second),
            "the second ending has a restart of its own"
        );
        let phase = lock(&daemon.state).pending_restarts.get(&id).copied();
        assert!(matches!(phase, Some(Phase::Delay { .. })));
        // The first timer wakes.
        assert_eq!(
            daemon
                .restart_now(&id, std::time::Duration::ZERO, first)
                .await,
            Attempt::Superseded
        );
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get(&id).unwrap();
            assert!(!record.status.is_live(), "nothing was started");
            assert_eq!(record.restarts, 8);
            assert_eq!(state.pending_restarts.get(&id).copied(), phase);
            // And lets go of its marker: the second's stays.
            state.release_restart(&id, first);
            assert!(state.pending_restarts.contains_key(&id));
            state.release_restart(&id, second);
            assert!(!state.pending_restarts.contains_key(&id));
            assert!(state.restart_endings.is_empty());
        }
    }

    /// A restart's timer wakes to a record at another ending than the one
    /// it was scheduled for: relaunched and running, ended some way its
    /// policy does not restart, or failed again before a spawn (where no
    /// supervision asks for anything). It starts nothing, and it takes its
    /// own marker off, so nothing goes on saying "about to be restarted".
    /// The third is then scheduled by the daemon's own look, which is not
    /// put off by a marker for an ending that is past.
    #[tokio::test]
    async fn a_restart_overtaken_before_its_timer_leaves_no_marker_behind() {
        enum Then {
            Running,
            EndedForGood,
            FailedBeforeItsSpawn,
        }
        for then in [
            Then::Running,
            Then::EndedForGood,
            Then::FailedBeforeItsSpawn,
        ] {
            let dir = TempDir::new().unwrap();
            let owner = an_owner(0);
            let (daemon, id) = holding(&dir, &owner);
            let failed = AgentStatus::Exited { code: Some(1) };
            let first = Some(Utc::now());
            {
                let mut state = lock(&daemon.state);
                let record = state.registry.get_mut(&id).unwrap();
                record.status = failed.clone();
                record.finished_at = first;
            }
            // The first restart: a fifth of a second away.
            daemon.consider_restart(&id, &failed);
            assert!(lock(&daemon.state).restart_waits(&id, first));
            // The session is relaunched meanwhile.
            let second = first.map(|at| at + chrono::Duration::seconds(1));
            let (status, restarts) = {
                let mut state = lock(&daemon.state);
                let record = state.registry.get_mut(&id).unwrap();
                match then {
                    Then::Running => {
                        record.status = AgentStatus::Running;
                        record.finished_at = None;
                    }
                    Then::EndedForGood => {
                        record.status = AgentStatus::Exited { code: Some(0) };
                        record.spec.restart = agentdocker_core::RestartPolicy::No;
                        record.finished_at = second;
                    }
                    Then::FailedBeforeItsSpawn => {
                        record.status = AgentStatus::Failed {
                            reason: "its checkout could not be watched".into(),
                        };
                        record.finished_at = second;
                        // Many attempts in, so its own restart, once
                        // scheduled, outlasts the test.
                        record.restarts = 8;
                    }
                }
                (record.status.clone(), record.restarts)
            };
            // The timer wakes and lets its marker go.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while lock(&daemon.state).pending_restarts.contains_key(&id) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the overtaken restart takes its marker off");
            {
                let state = lock(&daemon.state);
                assert!(state.restart_endings.is_empty());
                let record = state.registry.get(&id).unwrap();
                assert_eq!(record.status, status, "nothing was started");
                assert_eq!(record.restarts, restarts);
            }
            if matches!(then, Then::FailedBeforeItsSpawn) {
                daemon.resume_restarts();
                let mut state = lock(&daemon.state);
                assert!(
                    state.restart_waits(&id, second),
                    "its own restart is scheduled"
                );
                state.release_restart(&id, second);
            } else {
                daemon.resume_restarts();
                assert!(lock(&daemon.state).pending_restarts.is_empty());
            }
        }
    }

    /// A marker for an ending that is past does not put off the restart of
    /// the ending the record holds, even before the earlier timer wakes.
    #[tokio::test]
    async fn the_daemons_own_look_is_not_put_off_by_an_earlier_endings_marker() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let failed = AgentStatus::Exited { code: Some(1) };
        let first = Some(Utc::now());
        let second = first.map(|at| at + chrono::Duration::seconds(1));
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.status = failed.clone();
            // Many attempts in, so both delays outlast the test.
            record.restarts = 8;
            record.finished_at = first;
        }
        daemon.consider_restart(&id, &failed);
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .finished_at = second;
        assert!(!lock(&daemon.state).restart_waits(&id, second));
        daemon.resume_restarts();
        let mut state = lock(&daemon.state);
        assert!(state.restart_waits(&id, second));
        state.release_restart(&id, second);
    }

    /// A restart is for one ending after its spawn as before it. The spawn
    /// takes time; here the session is relaunched under the id while it
    /// runs, and is starting again, or has failed again, when the
    /// restart's child comes back. Nothing is installed over the newer
    /// start, nothing of the record is written, and the child is stopped.
    /// A spawn that failed instead writes nothing over the newer ending.
    #[tokio::test]
    async fn a_restart_that_was_overtaken_during_its_spawn_touches_nothing_of_the_newer_start() {
        for failed_again in [false, true] {
            let dir = TempDir::new().unwrap();
            let owner = an_owner(0);
            let (daemon, id) = holding(&dir, &owner);
            let first = Some(Utc::now());
            let scheduled_for = {
                let mut state = lock(&daemon.state);
                let record = state.registry.get_mut(&id).unwrap();
                record.status = AgentStatus::Exited { code: Some(1) };
                record.finished_at = first;
                record.clone()
            };
            // Relaunched while the restart's spawn runs.
            relaunched(&daemon, &id);
            let second = first.map(|at| at + chrono::Duration::seconds(1));
            if failed_again {
                let mut state = lock(&daemon.state);
                let record = state.registry.get_mut(&id).unwrap();
                record.status = AgentStatus::Failed {
                    reason: "its checkout could not be watched".into(),
                };
                record.finished_at = second;
            }
            let before = lock(&daemon.state).registry.get(&id).cloned().unwrap();
            // The restart's child comes back from its spawn.
            let child = an_owner(2);
            let (spawned, peer) =
                supervisor::spawned_for_test(child.clone(), child.pid, child.started_at, false)
                    .await;
            daemon.restarted(&scheduled_for, first, spawned).await;
            assert_eq!(
                supervisor::sent_for_test(peer).await.first(),
                Some(&OwnerCommand::Stop { force: true }),
                "the restart's child is stopped"
            );
            {
                let state = lock(&daemon.state);
                assert_eq!(
                    state.registry.get(&id),
                    Some(&before),
                    "failed_again={failed_again}: the newer start is as it was"
                );
                assert!(
                    state.control(&id).is_none(),
                    "nothing of the restart's is installed"
                );
            }
            // Its spawn failing instead: the newer ending is not written over.
            daemon.restart_failed(&scheduled_for, first, "no such program".into());
            assert_eq!(lock(&daemon.state).registry.get(&id), Some(&before));
        }
        // Still at the ending it was scheduled for: a failed spawn is the
        // record's, and counted.
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let first = Some(Utc::now());
        let scheduled_for = {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.status = AgentStatus::Exited { code: Some(1) };
            record.finished_at = first;
            record.clone()
        };
        daemon.restart_failed(&scheduled_for, first, "no such program".into());
        let after = lock(&daemon.state).registry.get(&id).cloned().unwrap();
        assert_eq!(after.restarts, 1);
        assert!(matches!(after.status, AgentStatus::Failed { .. }));
        daemon.clear_restart(&id);
    }

    /// A stopping daemon leaves nothing in the session directory, with a
    /// supervision still tidying when it comes to sweep. The owner here is
    /// a child process that has written its exit report and let its lock
    /// go, and takes a moment more to exit; its supervision has recorded
    /// the end and waits to reap it before it removes the report. The
    /// shutdown waits for that: a sweep that ran first would find the
    /// report there, take it for unacknowledged, and leave it with its
    /// lock and the directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopping_daemon_waits_for_a_supervision_that_is_still_tidying() {
        use agentdocker_core::session::{exit_path, sessions_dir, socket_path};
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .spec
            .restart = agentdocker_core::RestartPolicy::No;
        // The owner's files: its socket, its lock (let go already) and its
        // exit report.
        let socket = socket_path(&daemon.home, &id);
        let lock_path = socket.with_extension("lock");
        let exit = exit_path(&daemon.home, &id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"").unwrap();
        std::fs::write(&lock_path, b"").unwrap();
        // As an owner makes it where the daemon's umask is 002.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o664)).unwrap();
        }
        let report = ExitReport {
            agent: id.clone(),
            owner: owner.clone(),
            child: ChildIdentity {
                pid: owner.pid,
                started_at: owner.started_at,
                tty: false,
            },
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: None,
        };
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        // The owner process, a second from gone.
        let process = std::process::Command::new("sleep")
            .arg("1")
            .spawn()
            .unwrap();
        let (spawned, peer) =
            supervisor::spawned_for_test(owner.clone(), owner.pid, owner.started_at, true).await;
        let spawned = spawned.with_owner_process_for_test(process);
        let supervising = daemon.supervision_of(&id, &spawned);
        daemon.install(&supervising, spawned.control.clone(), None, true);
        supervisor::supervise(daemon.clone(), supervising, spawned);
        // The connection goes with the owner; the report says how it ended.
        drop(peer);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while daemon.is_live(&id) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the exit is recorded");
        assert!(exit.exists(), "the report waits for the owner to be reaped");
        assert_eq!(
            still_owed(&daemon).len(),
            1,
            "and its owner is still to be let go"
        );

        daemon.stop_all().await;
        assert!(!exit.exists(), "the report was retired before the sweep");
        assert!(
            still_owed(&daemon).is_empty(),
            "an owner that is gone with its report removed is owed nothing"
        );
        assert!(!lock_path.exists() && !socket.exists());
        assert!(
            !sessions_dir(&daemon.home).exists(),
            "nothing is left behind"
        );
    }

    /// The shutdown's sweep runs once whatever is still at work when its
    /// time is up. A supervision that outlasts the budget does not keep
    /// the files of every other ended session from being removed: the
    /// sweep leaves by itself what it must (a held lock, a report).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_supervision_that_outlasts_the_budget_does_not_stop_the_sweep() {
        use agentdocker_core::session::{exit_path, sessions_dir, socket_path};
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let daemon = Arc::new(
            Daemon::open(dir.path().join("state"), dir.path().join("daemon.sock")).unwrap(),
        );
        // An ended session's files: its socket and its lock, let go.
        let ended = AgentId::generate();
        let socket = socket_path(&daemon.home, &ended);
        let lock_path = socket.with_extension("lock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"").unwrap();
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o664)).unwrap();
        // Another's, with a report nobody acknowledged: left.
        let unacknowledged = AgentId::generate();
        let kept_lock = socket_path(&daemon.home, &unacknowledged).with_extension("lock");
        let kept_report = exit_path(&daemon.home, &unacknowledged);
        std::fs::write(&kept_lock, b"").unwrap();
        std::fs::write(&kept_report, b"{}").unwrap();
        // A supervision still at work when the time is up.
        let at_work = daemon.supervising();
        daemon
            .stop_all_within(std::time::Duration::from_millis(150))
            .await;
        assert!(
            !socket.exists() && !lock_path.exists(),
            "the ended session's files go"
        );
        assert!(
            kept_lock.exists() && kept_report.exists(),
            "the report is protected"
        );
        assert!(sessions_dir(&daemon.home).exists());
        drop(at_work);
    }

    #[tokio::test]
    async fn an_exit_the_store_cannot_keep_leaves_the_owner_report_in_place() {
        failed_live_exit(false).await;
    }

    #[tokio::test]
    async fn an_already_failed_store_never_acknowledges_a_live_owner_exit() {
        failed_live_exit(true).await;
    }

    /// Hold the child until storage is poisoned. Test both failure during the
    /// exit write and a previous failure that takes mark_exited's early return.
    async fn failed_live_exit(already_failed: bool) {
        let dir = TempDir::new().unwrap();
        let daemon =
            Arc::new(Daemon::open(dir.path().join("state"), dir.path().join("sock")).unwrap());
        let Response::Agent { agent } = daemon
            .handle(Request::Run {
                spec: AgentSpec {
                    name: "poisoned".into(),
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        "while [ ! -e finish ]; do sleep 0.02; done; exit 5".into(),
                    ],
                    workdir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            })
            .await
        else {
            panic!("launch failed")
        };
        {
            let mut state = lock(&daemon.state);
            state.store.reject_writes_for_test();
            if already_failed {
                let _ = state.persist("prior failure", |store| store.upsert_agent(&agent));
            }
            assert_eq!(state.storage_error.is_some(), already_failed);
        }
        std::fs::write(dir.path().join("finish"), b"exit now").unwrap();
        let exit = agentdocker_core::session::exit_path(&daemon.home, &agent.id);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if !lock(&daemon.state).supervised.contains_key(&agent.id) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "supervision did not end"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let state = lock(&daemon.state);
        assert!(state.storage_error.is_some());
        assert!(
            exit.exists(),
            "the owner's exit report must survive an exit the store could not keep"
        );
        let report: agentdocker_core::session::ExitReport =
            serde_json::from_slice(&std::fs::read(&exit).unwrap()).unwrap();
        assert_eq!(report.agent, agent.id);
        assert_eq!(report.code, Some(5));
    }

    #[tokio::test]
    async fn recovered_disk_exit_is_durable_before_acknowledgement_and_cleanup() {
        recovered_exit(0, false, false).await;
    }

    #[tokio::test]
    async fn failed_recovered_exit_write_keeps_the_report_without_acknowledgement() {
        recovered_exit(1, false, false).await;
    }

    #[tokio::test]
    async fn previously_failed_store_keeps_recovered_exit_without_acknowledgement() {
        recovered_exit(2, false, false).await;
    }

    #[tokio::test]
    async fn recovered_exit_does_not_acknowledge_another_agent_on_the_socket() {
        recovered_exit(0, true, false).await;
    }

    #[tokio::test]
    async fn recovered_exit_cleanup_preserves_another_generations_report() {
        recovered_exit(0, false, true).await;
    }

    /// This test process as an owner: one that lives, as far as its pid
    /// and birth say. ([`an_owner`] is one that is gone.)
    fn a_living_owner() -> SessionOwner {
        let pid = std::process::id();
        SessionOwner {
            pid,
            started_at: agentdocker_host::procinfo::start_time(pid).unwrap(),
        }
    }

    /// The claim on `id`'s address, which nobody holds.
    fn claimed(daemon: &Daemon, id: &AgentId) -> crate::daemon::Address {
        daemon.address_for_launch(id).expect("the address is free")
    }

    /// Let `owed` go as the pass of a daemon that opens would: with the
    /// claim on its address where that is to be had.
    async fn let_go(daemon: &Arc<Daemon>, owed: &Unacknowledged) {
        let address = lock(&daemon.state).address_for_acknowledgement(owed);
        supervisor::acknowledge_owner(daemon.clone(), owed.clone(), address).await;
    }

    /// The owners still to be let go, as the store holds them, which is
    /// as the daemon does.
    fn still_owed(daemon: &Daemon) -> Vec<Unacknowledged> {
        let state = lock(&daemon.state);
        let stored = state
            .store
            .documents::<Unacknowledged>(crate::store::UNACKNOWLEDGED_EXIT, None)
            .unwrap();
        let mut held: Vec<_> = state.unacknowledged.values().cloned().collect();
        held.sort_by(|a, b| a.agent.as_str().cmp(b.agent.as_str()));
        assert_eq!(stored, held, "the store and the daemon agree");
        stored
    }

    /// The run `owner` holds under `id` ends, as a supervision of it
    /// records its exit; what the store then holds of the owner.
    fn ended(daemon: &Daemon, id: &AgentId, owner: &SessionOwner) -> Unacknowledged {
        let ended = daemon.end_supervised(
            &of(daemon, id, owner),
            AgentStatus::Exited { code: Some(3) },
            None,
        );
        assert!(matches!(ended, Ended::Recorded { .. }), "{ended:?}");
        let owed = still_owed(daemon);
        assert_eq!(owed.len(), 1, "{owed:?}");
        owed.into_iter().next().unwrap()
    }

    /// What an owner leaves at the agent's address: its lock, held by
    /// nobody, and the exit report of its run. The socket's path and the
    /// report's.
    fn left_behind(
        daemon: &Daemon,
        id: &AgentId,
        owner: &SessionOwner,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        use agentdocker_core::session::{exit_path, socket_path};
        let socket = socket_path(&daemon.home, id);
        let exit = exit_path(&daemon.home, id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(socket.with_extension("lock"), b"").unwrap();
        let report = ExitReport {
            agent: id.clone(),
            owner: owner.clone(),
            child: ChildIdentity {
                pid: owner.pid,
                started_at: owner.started_at,
                tty: false,
            },
            code: Some(3),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: None,
        };
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        (socket, exit)
    }

    /// The exit of a run that had an owner is committed with what says
    /// the owner is still to be let go: the agent, the owner and the
    /// child, in the store and in the daemon alike. It is only that run's
    /// to forget: a later run that ends under the same id puts its own in
    /// its place, which the earlier one's letting-go leaves alone. An
    /// exit the store refuses leaves nothing owed, and neither does the
    /// exit of a run with no owner.
    #[tokio::test]
    async fn an_exit_is_committed_with_what_its_owner_is_still_owed() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(5);
        let (daemon, id) = holding(&dir, &owner);
        assert!(still_owed(&daemon).is_empty());
        let first = ended(&daemon, &id, &owner);
        assert_eq!(
            (
                &first.agent,
                &first.owner,
                first.child_pid,
                first.child_started_at
            ),
            (&id, &owner, Some(owner.pid), Some(owner.started_at))
        );
        let another = Unacknowledged {
            owner: an_owner(9),
            ..first.clone()
        };
        assert!(!daemon.let_go(&another), "not that run's to forget");
        assert_eq!(still_owed(&daemon), vec![first.clone()]);

        // A later run under the same id, which ends in its turn.
        let later = an_owner(7);
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&id).unwrap();
            record.status = AgentStatus::Running;
            record.owner = Some(later.clone());
            record.process_started_at = Some(later.started_at);
        }
        let second = ended(&daemon, &id, &later);
        assert_eq!(second.owner, later);
        assert!(!daemon.let_go(&first), "the later run's is in its place");
        assert_eq!(still_owed(&daemon), vec![second.clone()]);
        assert!(daemon.let_go(&second));
        assert!(still_owed(&daemon).is_empty());
        assert!(!daemon.let_go(&second), "once");

        // An exit the store refuses: the record and what would be owed
        // are both as they were.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state)
            .store
            .reject_event_for_test("agent_exited");
        let refused = daemon.end_supervised(
            &of(&daemon, &id, &owner),
            AgentStatus::Exited { code: Some(3) },
            None,
        );
        assert_eq!(refused, Ended::NotWritten);
        assert!(still_owed(&daemon).is_empty());
        assert_eq!(
            daemon.stored_agents_for_test()[0].status,
            AgentStatus::Running
        );

        // An exit found by the record alone names the owner the record
        // carries; a run with no owner owes nothing.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        assert!(
            daemon
                .mark_exited(&id, AgentStatus::Exited { code: Some(0) })
                .is_some()
        );
        let found = still_owed(&daemon);
        assert_eq!(found.len(), 1);
        assert_eq!((&found[0].agent, &found[0].owner), (&id, &owner));
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state).registry.get_mut(&id).unwrap().owner = None;
        assert!(
            daemon
                .mark_exited(&id, AgentStatus::Exited { code: Some(0) })
                .is_some()
        );
        assert!(still_owed(&daemon).is_empty());

        // Whoever ends a run having found its owner gone keeps nothing of
        // it: a reattachment that lost the owner, and the liveness check,
        // which keeps an owner only where one is still there.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        daemon.owner_lost(&of(&daemon, &id, &owner), "gone".into());
        assert!(!daemon.is_live(&id));
        assert!(still_owed(&daemon).is_empty());
        for (owner, kept) in [(an_owner(5), 0), (a_living_owner(), 1)] {
            let dir = TempDir::new().unwrap();
            let (daemon, id) = holding(&dir, &owner);
            {
                // No process of that birth, and no group.
                let mut state = lock(&daemon.state);
                let record = state.registry.get_mut(&id).unwrap();
                record.process_started_at = Some(Utc::now() + Duration::seconds(30));
                record.process_group = None;
            }
            daemon.check_liveness();
            assert!(!daemon.is_live(&id));
            assert_eq!(still_owed(&daemon).len(), kept, "{owner:?}");
        }
    }

    /// An owner that is gone has nobody to acknowledge: the report of its
    /// run is removed if it left one, and it is owed nothing more. A
    /// report another run left at the same address is not its own, and
    /// stays.
    #[tokio::test]
    async fn an_owner_that_is_gone_is_owed_nothing_once_its_report_is_removed() {
        let owner = an_owner(5);
        // Nothing of it is left.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let_go(&daemon, &owed).await;
        assert!(still_owed(&daemon).is_empty());

        // Its report is.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let (_, exit) = left_behind(&daemon, &id, &owner);
        let_go(&daemon, &owed).await;
        assert!(!exit.exists(), "its report is removed");
        assert!(still_owed(&daemon).is_empty());

        // The report at its address is another run's.
        let dir = TempDir::new().unwrap();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let (_, exit) = left_behind(&daemon, &id, &an_owner(9));
        let theirs = std::fs::read(&exit).unwrap();
        let_go(&daemon, &owed).await;
        assert_eq!(std::fs::read(&exit).unwrap(), theirs, "left where it is");
        assert!(still_owed(&daemon).is_empty());
    }

    /// An owner that lives is let go for the report it saved and for
    /// nothing else. With no report it is sent nothing: it has not
    /// finished, and an acknowledgement would let it leave without
    /// writing one. While its agent id runs again its address is not
    /// opened: whoever answers there is the later run's owner. And where
    /// nobody answers, the report and what is owed both stay for the next
    /// daemon that opens.
    #[tokio::test]
    async fn a_living_owner_is_let_go_only_for_the_report_it_saved() {
        use agentdocker_core::session::socket_path;
        let dir = TempDir::new().unwrap();
        let owner = a_living_owner();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let socket = socket_path(&daemon.home, &id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let unopened = || async {
            let quiet = std::time::Duration::from_millis(100);
            assert!(
                tokio::time::timeout(quiet, listener.accept())
                    .await
                    .is_err(),
                "its address is not opened"
            );
        };

        // No report yet.
        let_go(&daemon, &owed).await;
        unopened().await;
        assert_eq!(still_owed(&daemon), vec![owed.clone()]);

        // Its report, and a later run installed under the agent id:
        // the pass of a daemon that opens decides it, and opens nothing.
        let (_, exit) = left_behind(&daemon, &id, &owner);
        relaunched(&daemon, &id);
        let later = of(&daemon, &id, &an_owner(7));
        let (control, _stop) = watch::channel(None);
        daemon.install(&later, control, None, false);
        daemon.acknowledge_owners();
        unopened().await;
        assert!(exit.exists());
        assert_eq!(still_owed(&daemon), vec![owed.clone()]);

        // Ended again, and nobody answers at the address.
        {
            let mut state = lock(&daemon.state);
            state.supervised.remove(&id);
            state.registry.get_mut(&id).unwrap().status = AgentStatus::Exited { code: Some(3) };
        }
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        let_go(&daemon, &owed).await;
        assert!(exit.exists(), "an owner nobody reached keeps its report");
        assert_eq!(still_owed(&daemon), vec![owed]);
    }

    /// What is left to do for an owner depends on its having been
    /// released: one that lives and was not acknowledged keeps its report
    /// and stays owed, and so does one whose report could not be removed
    /// because its lock did not come free. Once it is released and its
    /// report gone, it is owed nothing.
    #[tokio::test]
    async fn an_owner_stays_owed_while_it_is_not_released_or_its_report_remains() {
        let dir = TempDir::new().unwrap();
        let owner = a_living_owner();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let (socket, exit) = left_behind(&daemon, &id, &owner);

        // It lives and nobody acknowledged it.
        supervisor::retire_owner(&daemon, &owed, false).await;
        assert!(exit.exists(), "its report is its own until it is released");
        assert_eq!(still_owed(&daemon), vec![owed.clone()]);

        // Acknowledged, and still holding the id's lock when the wait
        // for it runs out: the report cannot be removed under it.
        let held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();
        supervisor::retire_owner(&daemon, &owed, true).await;
        assert!(exit.exists());
        assert_eq!(
            still_owed(&daemon),
            vec![owed.clone()],
            "owed for as long as its report is there"
        );

        // It lets the lock go.
        drop(held);
        supervisor::retire_owner(&daemon, &owed, true).await;
        assert!(!exit.exists());
        assert!(still_owed(&daemon).is_empty());
    }

    /// A daemon commits a run's exit and goes away before it has
    /// acknowledged the owner. The record is ended, so the reattachment
    /// of the daemon that opens next does not look at it; what the store
    /// kept of the owner is what finds it. The owner is acknowledged,
    /// its report removed once it lets its lock go, and nothing is owed
    /// it any more.
    #[tokio::test]
    async fn an_owner_left_waiting_by_one_daemon_is_let_go_by_the_next() {
        let_go_after_reopening(false).await;
    }

    /// The same with the agent's record removed in between: the owner is
    /// found all the same, by its address and not by a record.
    #[tokio::test]
    async fn an_owner_whose_record_was_removed_is_still_let_go() {
        let_go_after_reopening(true).await;
    }

    async fn let_go_after_reopening(removed: bool) {
        use agentdocker_core::session::{FORMAT, OwnerHello};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = TempDir::new().unwrap();
        let owner = a_living_owner();
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .spec
            .restart = agentdocker_core::RestartPolicy::No;
        let owed = ended(&daemon, &id, &owner);
        // The owner: waiting at its address with its report saved,
        // holding the id's lock.
        let (socket, exit) = left_behind(&daemon, &id, &owner);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();
        if removed {
            let response = daemon
                .handle(Request::Remove {
                    agent: id.to_string(),
                })
                .await;
            assert_eq!(response, Response::Ok);
        }
        // That daemon goes, having acknowledged nobody.
        drop(daemon);

        let daemon = Arc::new(
            Daemon::open(dir.path().join("state"), dir.path().join("daemon.sock")).unwrap(),
        );
        assert_eq!(still_owed(&daemon), vec![owed.clone()]);
        assert_eq!(
            lock(&daemon.state).registry.get(&id).is_some(),
            !removed,
            "found whether or not the record is there"
        );
        daemon.reattach_owners().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "the reattachment looks at live records only"
        );
        daemon.acknowledge_owners();
        let (stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .expect("the owner is connected to")
                .unwrap();
        let (reader, mut writer) = stream.into_split();
        let hello = OwnerHello {
            format: FORMAT,
            agent: id.clone(),
            owner_pid: owner.pid,
            owner_started_at: owner.started_at,
            child: Some(ChildIdentity {
                pid: owner.pid,
                started_at: owner.started_at,
                tty: false,
            }),
            activated: true,
            output_offset: 0,
        };
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<OwnerCommand>(&received.unwrap()).unwrap(),
            OwnerCommand::Acknowledge
        );
        // Acknowledged, and owed its report's removal for as long as it
        // holds its lock.
        assert!(exit.exists());
        assert_eq!(still_owed(&daemon), vec![owed]);
        drop(held);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        while exit.exists() || !still_owed(&daemon).is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the owner was not let go"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        if !removed {
            assert_eq!(
                lock(&daemon.state).registry.get(&id).unwrap().status,
                AgentStatus::Exited { code: Some(3) },
                "the record is as the daemon before left it"
            );
        }
    }

    /// The owner's proof that the program never began survives the exit
    /// file: recovered, the ending is NeverStarted beside the status the
    /// report always gave; a write that fails keeps the proof in the file
    /// for the daemon that can record it, and acknowledges nothing.
    #[tokio::test]
    async fn a_recovered_exit_keeps_the_owners_proof_that_nothing_ran() {
        recovered_exit_proving(0, false, false, true).await;
        recovered_exit_proving(1, false, false, true).await;
    }

    async fn recovered_exit(storage_failure: u8, wrong_agent: bool, replace_report: bool) {
        recovered_exit_proving(storage_failure, wrong_agent, replace_report, false).await
    }

    async fn recovered_exit_proving(
        storage_failure: u8,
        wrong_agent: bool,
        replace_report: bool,
        never_ran: bool,
    ) {
        use agentdocker_core::session::{
            ChildIdentity, ExitReport, FORMAT, OwnerCommand, OwnerHello, SessionOwner, exit_path,
            socket_path,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = TempDir::new().unwrap();
        let daemon =
            Arc::new(Daemon::open(dir.path().join("state"), dir.path().join("sock")).unwrap());
        let Response::Agent { mut agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "disk-exit".into(),
                    ..Default::default()
                },
                pid: None,
                session: None,
            })
            .await
        else {
            panic!("register failed")
        };
        let owner = SessionOwner {
            pid: std::process::id(),
            started_at: agentdocker_host::procinfo::start_time(std::process::id()).unwrap(),
        };
        let child = ChildIdentity {
            pid: 1234,
            started_at: Utc::now(),
            tty: false,
        };
        agent.managed = true;
        agent.pid = Some(child.pid);
        agent.process_started_at = Some(child.started_at);
        agent.owner = Some(owner.clone());
        agent.status = AgentStatus::Running;
        {
            let mut state = lock(&daemon.state);
            *state.registry.get_mut(&agent.id).unwrap() = agent.clone();
            state.store.upsert_agent(&agent).unwrap();
            if storage_failure != 0 {
                state.store.reject_writes_for_test();
            }
            if storage_failure == 2 {
                let _ = state.persist("previous failure", |store| store.upsert_agent(&agent));
            }
            assert_eq!(state.storage_error.is_some(), storage_failure == 2);
        }
        let report = ExitReport {
            agent: agent.id.clone(),
            owner: owner.clone(),
            child: child.clone(),
            code: (!never_ran).then_some(7),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: never_ran.then_some(true),
        };
        let (exited, ending) = if never_ran {
            (
                AgentStatus::Exited { code: None },
                Some(agentdocker_core::RunEnd::NeverStarted),
            )
        } else {
            (AgentStatus::Exited { code: Some(7) }, None)
        };
        let socket = socket_path(&daemon.home, &agent.id);
        let exit = exit_path(&daemon.home, &agent.id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();
        daemon.reattach_owners().await;
        if storage_failure != 0 {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "no connection or ACK before durable exit"
            );
            let state = lock(&daemon.state);
            assert!(state.storage_error.is_some());
            assert_eq!(
                state.store.load_agents().unwrap()[0].status,
                AgentStatus::Running
            );
            assert_eq!(
                std::fs::read(&exit).unwrap(),
                serde_json::to_vec(&report).unwrap()
            );
            drop(state);
            assert!(
                still_owed(&daemon).is_empty(),
                "an exit that was not kept leaves no owner to let go"
            );
            return;
        }
        let (stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
        let (reader, mut writer) = stream.into_split();
        let hello = OwnerHello {
            format: FORMAT,
            agent: if wrong_agent {
                AgentId::from("stranger")
            } else {
                agent.id.clone()
            },
            owner_pid: owner.pid,
            owner_started_at: owner.started_at,
            child: Some(child),
            activated: true,
            output_offset: 0,
        };
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        if wrong_agent {
            assert!(received.is_none(), "a different agent must receive no ACK");
            assert!(exit.exists());
            assert_eq!(
                still_owed(&daemon).len(),
                1,
                "the owner it could not reach is still to be let go"
            );
            return;
        }
        assert_eq!(
            serde_json::from_str::<OwnerCommand>(&received.unwrap()).unwrap(),
            OwnerCommand::Acknowledge
        );
        let durable = lock(&daemon.state).store.load_agents().unwrap()[0].clone();
        assert_eq!(
            (durable.status, durable.ending),
            (exited, ending),
            "the exit, and how it ended, are already durable at ACK"
        );
        let replacement = if replace_report {
            let mut changed = report.clone();
            changed.child.started_at += Duration::seconds(1);
            let bytes = serde_json::to_vec(&changed).unwrap();
            std::fs::write(&exit, &bytes).unwrap();
            Some(bytes)
        } else {
            None
        };
        drop(held);
        // Successful cleanup releases the stable lock and removes only this
        // generation's exit. A replacement must survive the same cleanup path.
        if let Some(bytes) = replacement {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            assert_eq!(std::fs::read(&exit).unwrap(), bytes);
        } else {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while exit.exists() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "exit report was not cleaned up"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
        // Acknowledged, and nothing of that run left at its address: the
        // owner is owed nothing more.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !still_owed(&daemon).is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the owner is still held as owed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// An owner that is alive but slow to answer at daemon startup keeps its
    /// agent owned: no liveness retirement, no relaunch, and once it answers
    /// supervision resumes and its exit is recorded exactly.
    #[tokio::test]
    async fn a_slow_owner_at_startup_keeps_its_agent_owned_until_it_answers() {
        reattached_owner(1500, Asked::Nothing).await;
    }

    #[tokio::test]
    async fn a_stop_queued_while_the_owner_is_unavailable_reaches_the_new_controller() {
        reattached_owner(1500, Asked::WhileUnavailable).await;
    }

    /// A kill was committed and the daemon went away before it reached
    /// the owner. The daemon that reopens finds the owner answering, and
    /// the first thing it sends is that kill.
    #[tokio::test]
    async fn a_kill_committed_before_a_restart_is_sent_to_the_owner_that_is_reattached() {
        reattached_owner(0, Asked::Before(StopIntent::Kill)).await;
    }

    /// The same for the gentler stop, and for an owner that answers only
    /// after the first attempt gave up: the late reattachment sends what
    /// the record holds, at the strength it holds it.
    #[tokio::test]
    async fn a_stop_committed_before_a_restart_is_sent_at_its_own_strength() {
        reattached_owner(0, Asked::Before(StopIntent::Graceful)).await;
        reattached_owner(1500, Asked::Before(StopIntent::Graceful)).await;
        reattached_owner(1500, Asked::Before(StopIntent::Kill)).await;
    }

    /// A daemon stops its agents as it shuts down, and that stop is its
    /// own. An owner that outlived it is taken back by the next daemon
    /// and sent nothing: the agent carries on, as it did before stops
    /// were kept, and is not stopped by a shutdown that is over.
    #[tokio::test]
    async fn an_owner_that_outlived_a_shutdown_is_taken_back_and_sent_nothing() {
        reattached_owner(0, Asked::ByShutdown).await;
        reattached_owner(1500, Asked::ByShutdown).await;
    }

    /// A receiver installed for a run that is on the record takes that
    /// run's stop from the record, at the strongest strength asked: a
    /// gentler request after a kill is still sent as a kill, to the
    /// receiver in place and to one installed afterwards. A launch's
    /// installation, whose run is not on the record yet, and a
    /// supervision of another run take nothing; neither does a run nobody
    /// asked to stop, and neither does one whose stop is marked with no
    /// strength: the daemon's own.
    #[tokio::test]
    async fn a_receiver_takes_its_runs_stop_from_the_record_when_it_is_installed() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(0);
        let (daemon, id) = holding(&dir, &owner);
        let receiver = |written: bool, owner: &SessionOwner| {
            let (control, stop) = watch::channel(None);
            daemon.install(&of(&daemon, &id, owner), control.clone(), None, written);
            (control, stop)
        };
        let stop = |force: bool| {
            let daemon = daemon.clone();
            let agent = id.to_string();
            async move {
                let response = daemon.handle(Request::Stop { agent, force }).await;
                assert!(!matches!(response, Response::Error { .. }), "{response:?}");
            }
        };
        let intent = || lock(&daemon.state).registry.get(&id).unwrap().stop_intent;

        let (_first, heard) = receiver(true, &owner);
        assert_eq!(*heard.borrow(), None, "nobody asked this run to stop");
        stop(false).await;
        assert_eq!(*heard.borrow(), Some(false));
        assert_eq!(intent(), Some(StopIntent::Graceful));
        // A receiver that replaces it hears the stop it never saw asked.
        let (_second, heard) = receiver(true, &owner);
        assert_eq!(*heard.borrow(), Some(false));
        stop(true).await;
        assert_eq!(*heard.borrow(), Some(true));
        // A gentler request after the kill: committed, and still a kill,
        // on the record and to a receiver that only ever heard this one.
        let (_third, heard) = receiver(true, &owner);
        assert_eq!(*heard.borrow(), Some(true), "taken when it was installed");
        let (control, heard) = watch::channel(None);
        lock(&daemon.state).supervised.get_mut(&id).unwrap().sender = control;
        stop(false).await;
        assert_eq!(intent(), Some(StopIntent::Kill));
        assert_eq!(*heard.borrow(), Some(true), "sent as the record holds it");

        // A launch's installation is of a run that is not written yet,
        // and another run's supervision is not this record's run.
        let (_launch, heard) = receiver(false, &owner);
        assert_eq!(*heard.borrow(), None);
        let (_other, heard) = receiver(true, &an_owner(5));
        assert_eq!(*heard.borrow(), None);

        // A stop that is marked with no strength (the daemon's own, as it
        // shut down, or one a daemon that kept none wrote) is not sent.
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .stop_intent = None;
        let (_older, heard) = receiver(true, &owner);
        assert_eq!(*heard.borrow(), None);

        // Once the run has ended there is nothing to send.
        lock(&daemon.state).registry.get_mut(&id).unwrap().status =
            AgentStatus::Exited { code: Some(0) };
        let (_late, heard) = receiver(true, &owner);
        assert_eq!(*heard.borrow(), None);
    }

    /// What was asked of the agent, and when, in [`reattached_owner`].
    #[derive(Clone, Copy, PartialEq)]
    enum Asked {
        Nothing,
        /// A kill, while the owner did not answer yet.
        WhileUnavailable,
        /// A stop on the record before this daemon opened: committed by
        /// a daemon that went away before the owner heard it.
        Before(StopIntent),
        /// The daemon before this one stopped it as it shut down, and
        /// the owner outlived that.
        ByShutdown,
    }

    /// An owner that outlived a daemon is taken back by the next: at
    /// once where it answers (`answers_after` of 0), or by the retry
    /// where it binds only after the first attempt has given up.
    async fn reattached_owner(answers_after: u64, asked: Asked) {
        let pending_stop = match asked {
            Asked::Nothing | Asked::ByShutdown => None,
            Asked::WhileUnavailable => Some(true),
            Asked::Before(intent) => Some(intent.force()),
        };
        use agentdocker_core::session::{
            ChildIdentity, ExitReport, FORMAT, OwnerCommand, OwnerHello, OwnerReport, SessionOwner,
            socket_path,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("state");
        let daemon = Arc::new(Daemon::open(home.clone(), dir.path().join("sock")).unwrap());
        // The "owner" is this test process; the child is a real sleep, so
        // both identities are live and verifiable.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let child_started_at = agentdocker_host::procinfo::start_time(child_pid).unwrap();
        let owner = SessionOwner {
            pid: std::process::id(),
            started_at: agentdocker_host::procinfo::start_time(std::process::id()).unwrap(),
        };
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "slow-owned".into(),
                    command: vec!["sleep".into(), "30".into()],
                    workdir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
                pid: None,
                session: None,
            })
            .await
        else {
            panic!("register failed")
        };
        {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&agent.id).unwrap();
            record.managed = true;
            record.pid = Some(child_pid);
            record.process_started_at = Some(child_started_at);
            record.process_group = Some(child_pid);
            record.owner = Some(owner.clone());
            record.status = AgentStatus::Running;
            match asked {
                // As the daemon before this one committed it.
                Asked::Before(intent) => {
                    record.ask_stop(StopIntent::Graceful);
                    record.ask_stop(intent);
                }
                // As that daemon's own shutdown left it.
                Asked::ByShutdown => record.mark_stopping(),
                Asked::Nothing | Asked::WhileUnavailable => {}
            }
            let record = record.clone();
            state.store.upsert_agent(&record).unwrap();
        }
        let was = lock(&daemon.state)
            .registry
            .get(&agent.id)
            .unwrap()
            .status
            .clone();
        let socket = socket_path(&home, &agent.id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let identity = ChildIdentity {
            pid: child_pid,
            started_at: child_started_at,
            tty: false,
        };
        // The fake owner binds at once, or only after the daemon's first
        // attempt has given up, then answers like a real one.
        let (bound, listening) = tokio::sync::oneshot::channel();
        let fake = {
            let socket = socket.clone();
            let owner = owner.clone();
            let identity = identity.clone();
            let agent_id = agent.id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(answers_after)).await;
                let listener = tokio::net::UnixListener::bind(&socket).unwrap();
                let _ = bound.send(());
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let framed = |value: String| {
                    let mut line = value.into_bytes();
                    line.push(b'\n');
                    line
                };
                let hello = OwnerHello {
                    format: FORMAT,
                    agent: agent_id.clone(),
                    owner_pid: owner.pid,
                    owner_started_at: owner.started_at,
                    child: Some(identity.clone()),
                    activated: true,
                    output_offset: 0,
                };
                for text in [
                    serde_json::to_string(&hello).unwrap(),
                    serde_json::to_string(&OwnerReport::Prepared {
                        child: identity.clone(),
                    })
                    .unwrap(),
                    serde_json::to_string(&OwnerReport::Activated).unwrap(),
                ] {
                    writer.write_all(&framed(text)).await.unwrap();
                }
                if let Some(force) = pending_stop {
                    let command = lines.next_line().await.unwrap().unwrap();
                    assert_eq!(
                        serde_json::from_str::<OwnerCommand>(&command).unwrap(),
                        OwnerCommand::Stop { force },
                        "the first thing it is sent"
                    );
                } else {
                    let quiet = std::time::Duration::from_millis(400);
                    let sent = tokio::time::timeout(quiet, lines.next_line()).await;
                    assert!(sent.is_err(), "it is sent nothing: {sent:?}");
                }
                // Report an exit and expect the acknowledgement.
                let report = ExitReport {
                    agent: agent_id,
                    owner,
                    child: identity,
                    code: Some(9),
                    signal: None,
                    log_flushed: true,
                    at: Utc::now(),
                    never_ran: None,
                };
                let text = serde_json::to_string(&OwnerReport::Exited { status: report }).unwrap();
                writer.write_all(&framed(text)).await.unwrap();
                loop {
                    let Some(line) = lines.next_line().await.unwrap() else {
                        return false;
                    };
                    if matches!(
                        serde_json::from_str::<OwnerCommand>(&line),
                        Ok(OwnerCommand::Acknowledge)
                    ) {
                        return true;
                    }
                }
            })
        };
        if answers_after == 0 {
            listening.await.unwrap();
        }
        daemon.reattach_owners().await;
        if answers_after > 0 {
            // First attempt gave up, but the agent stays owned, as it was.
            {
                let state = lock(&daemon.state);
                assert!(
                    state.supervised.contains_key(&agent.id),
                    "kept owned while retrying"
                );
                assert_eq!(state.registry.get(&agent.id).unwrap().status, was);
            }
            daemon.check_liveness();
            assert_eq!(
                lock(&daemon.state).registry.get(&agent.id).unwrap().status,
                was,
                "the liveness sweep leaves an owned agent alone"
            );
        }
        if asked == Asked::WhileUnavailable {
            let response = daemon
                .handle(Request::Stop {
                    agent: agent.id.to_string(),
                    force: true,
                })
                .await;
            assert!(!matches!(response, Response::Error { .. }), "{response:?}");
        }
        let acknowledged = tokio::time::timeout(std::time::Duration::from_secs(10), fake)
            .await
            .expect("the retry attached in time")
            .unwrap();
        assert!(acknowledged, "the exit was acknowledged after recording");
        assert_eq!(
            lock(&daemon.state).registry.get(&agent.id).unwrap().status,
            AgentStatus::Exited { code: Some(9) }
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    async fn saved() -> (TempDir, Arc<Daemon>, AgentRecord, PathBuf) {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("state");
        let socket = dir.path().join("host.sock");
        let daemon = Arc::new(Daemon::open(home.clone(), socket.clone()).unwrap());
        let spec = AgentSpec {
            name: "restore-fixture".into(),
            workdir: Some(dir.path().to_path_buf()),
            command: vec!["sh".into(), "-c".into(), "exec sleep 30".into()],
            restore: true,
            ..Default::default()
        };
        let agent = match daemon.handle(Request::Run { spec }).await {
            Response::Agent { agent } => agent,
            other => panic!("fixture launch failed: {other:?}"),
        };
        assert!(matches!(
            daemon
                .handle(Request::Claim {
                    agent: agent.id.to_string(),
                    resource: "task:restore-protection".into(),
                    mode: LeaseMode::Exclusive,
                    ttl_secs: 300,
                    wait_secs: 0,
                    priority: 0,
                    note: None,
                    amount: None,
                    automatic: false,
                    actor: None,
                    fresh: false,
                })
                .await,
            Response::Lease { .. }
        ));
        daemon.stop_all().await;
        drop(daemon);
        let daemon = Arc::new(Daemon::open(home, socket).unwrap());
        let marker = dir.path().join("writer-started");
        let record = {
            let mut state = lock(&daemon.state);
            let record = state.registry.get_mut(&agent.id).unwrap();
            record.spec.command = vec![
                "sh".into(),
                "-c".into(),
                "printf started > \"$1\"; exec sleep 30".into(),
                "fixture".into(),
                marker.display().to_string(),
            ];
            let record = record.clone();
            state.store.upsert_agent(&record).unwrap();
            record
        };
        (dir, daemon, record, marker)
    }

    /// A session to be restored whose earlier owner still waits at its
    /// address when the next daemon starts: the owner is acknowledged
    /// first, nothing is started and nothing else connects while it is
    /// there, and the restored run is a new owner's, started once the
    /// earlier one has left.
    #[tokio::test]
    async fn a_restore_waits_for_the_earlier_owner_to_be_let_go() {
        use agentdocker_core::session::{FORMAT, OwnerHello, exit_path, socket_path};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (_dir, daemon, record, marker) = saved().await;
        assert!(still_owed(&daemon).is_empty());
        // The earlier owner, as a daemon that went away before it had
        // acknowledged it left things: the owner kept as owed, waiting at
        // the address with its report saved, holding the id's lock.
        let owner = a_living_owner();
        let child = ChildIdentity {
            pid: 1,
            started_at: Utc::now() - Duration::seconds(60),
            tty: false,
        };
        let owed = Unacknowledged {
            agent: record.id.clone(),
            owner: owner.clone(),
            child_pid: Some(child.pid),
            child_started_at: Some(child.started_at),
            at: Utc::now(),
        };
        {
            let mut state = lock(&daemon.state);
            state
                .store
                .put_document(
                    crate::store::UNACKNOWLEDGED_EXIT,
                    owed.agent.as_str(),
                    &owed,
                )
                .unwrap();
            state
                .unacknowledged
                .insert(owed.agent.clone(), owed.clone());
        }
        let socket = socket_path(&daemon.home, &record.id);
        let exit = exit_path(&daemon.home, &record.id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let report = ExitReport {
            agent: record.id.clone(),
            owner: owner.clone(),
            child: child.clone(),
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: None,
        };
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();

        // As a daemon starts: the owners left waiting, then the restore.
        daemon.acknowledge_owners();
        let restoring = tokio::spawn({
            let daemon = daemon.clone();
            async move { daemon.restore_agents().await }
        });
        let (stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .expect("the earlier owner is connected to")
                .unwrap();
        let (reader, mut writer) = stream.into_split();
        let hello = OwnerHello {
            format: FORMAT,
            agent: record.id.clone(),
            owner_pid: owner.pid,
            owner_started_at: owner.started_at,
            child: Some(child.clone()),
            activated: true,
            output_offset: 0,
        };
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<OwnerCommand>(&received.unwrap()).unwrap(),
            OwnerCommand::Acknowledge,
            "what the earlier owner hears is its acknowledgement"
        );
        // While it is still there nothing else comes to its address, and
        // the restored command has not begun.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "the restore does not connect to the earlier owner"
        );
        assert!(!marker.exists() && !restoring.is_finished());
        // It leaves, as an acknowledged owner does: its socket, then its
        // lock.
        drop(lines);
        drop(writer);
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(20), restoring)
            .await
            .expect("the restore goes on once the address is free")
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.exists() || !still_owed(&daemon).is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restored command did not start, or the earlier owner is still owed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let restored = lock(&daemon.state)
            .registry
            .get(&record.id)
            .unwrap()
            .clone();
        assert_eq!(restored.status, AgentStatus::Running);
        assert_ne!(
            (restored.pid, restored.process_started_at),
            (Some(child.pid), Some(child.started_at)),
            "the run on the record is the restored one's, not the earlier owner's"
        );
        daemon.stop_all().await;
    }

    /// An owner that does not leave: a launch under its id fails once it
    /// has waited, having started no owner and connected to nothing, and
    /// the earlier owner's report is where it was. For a session that was
    /// to be restored that is a restore that failed, said on its record
    /// with why.
    #[tokio::test]
    async fn a_launch_fails_while_an_earlier_owner_holds_the_address() {
        use agentdocker_core::session::socket_path;
        let (_dir, daemon, record, marker) = saved().await;
        let owner = a_living_owner();
        let (_, exit) = left_behind(&daemon, &record.id, &owner);
        let theirs = std::fs::read(&exit).unwrap();
        let socket = socket_path(&daemon.home, &record.id);
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let _held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();
        daemon.restore_agents().await;
        let status = lock(&daemon.state)
            .registry
            .get(&record.id)
            .unwrap()
            .status
            .clone();
        let AgentStatus::Failed { reason } = &status else {
            panic!("the restore failed: {status:?}")
        };
        assert!(
            reason.contains("another session owner holds this agent"),
            "{reason}"
        );
        assert!(!marker.exists(), "nothing was started");
        assert!(lock(&daemon.state).supervised.is_empty());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "nothing connected to the earlier owner"
        );
        assert_eq!(std::fs::read(&exit).unwrap(), theirs);
    }

    /// One holder at a time has an agent id's address, and a claim ends
    /// with its holder. A reattachment has it only for the run the record
    /// is at, and a relay only while its own installation holds the
    /// agent; an acknowledgement has it only where no run is installed
    /// under the id.
    #[tokio::test]
    async fn an_address_has_one_holder_and_each_takes_it_on_its_own_terms() {
        let dir = TempDir::new().unwrap();
        let owner = an_owner(5);
        let (daemon, id) = holding(&dir, &owner);
        let record = lock(&daemon.state).registry.get(&id).unwrap().clone();

        let first = claimed(&daemon, &id);
        assert!(daemon.address_for_launch(&id).is_none(), "held");
        assert!(daemon.address_for_reattachment(&record).is_none());
        drop(first);
        let again = daemon.address_for_reattachment(&record);
        assert!(again.is_some(), "free once its holder is gone");
        drop(again);
        // Another agent's address is another address.
        let other = AgentId::from("another-agent");
        let _theirs = daemon.address_for_launch(&other).unwrap();
        assert!(daemon.address_for_launch(&id).is_some());

        // A relay: while its installation holds the agent.
        let mine = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        daemon.install(&mine, control, None, true);
        let open = daemon.address_for_reconnect(&mine);
        assert!(matches!(open, Reconnect::Open(_)), "{open:?}");
        assert!(
            matches!(daemon.address_for_reconnect(&mine), Reconnect::Wait),
            "somebody has it: this relay, here"
        );
        drop(open);
        let theirs = of(&daemon, &id, &owner);
        let (control, _stop) = watch::channel(None);
        daemon.install(&theirs, control, None, true);
        assert!(
            matches!(daemon.address_for_reconnect(&mine), Reconnect::Overtaken),
            "another receiver was installed for the run"
        );
        assert!(matches!(
            daemon.address_for_reconnect(&theirs),
            Reconnect::Open(_)
        ));

        // A reattachment: only for the run the record is at, while it
        // is live.
        let mut earlier = record.clone();
        earlier.owner = Some(an_owner(9));
        assert!(daemon.address_for_reattachment(&earlier).is_none());
        lock(&daemon.state).supervised.remove(&id);
        let owed = ended(&daemon, &id, &owner);
        assert!(
            daemon.address_for_reattachment(&record).is_none(),
            "an ended run is not reattached"
        );

        // An acknowledgement: where no run is installed under the id.
        let free = lock(&daemon.state).address_for_acknowledgement(&owed);
        assert!(free.is_some());
        drop(free);
        let later = of(&daemon, &id, &an_owner(7));
        let (control, _stop) = watch::channel(None);
        daemon.install(&later, control, None, false);
        assert!(
            lock(&daemon.state)
                .address_for_acknowledgement(&owed)
                .is_none(),
            "the address is the installed run's"
        );
    }

    /// A relay whose link drops after the agent stopped being its own
    /// opens nothing: the address is the later run's, whose owner would
    /// take the connection for its controller. It ends without a word of
    /// its own, the later run's control stays as it is, and its own owner
    /// is still reaped and let go.
    #[tokio::test]
    async fn an_overtaken_relay_opens_nothing_and_its_owner_is_still_let_go() {
        use agentdocker_core::session::socket_path;
        let dir = TempDir::new().unwrap();
        let owner = a_living_owner();
        let (daemon, id) = holding(&dir, &owner);
        lock(&daemon.state)
            .registry
            .get_mut(&id)
            .unwrap()
            .spec
            .restart = agentdocker_core::RestartPolicy::No;
        // The relay of the first run, its owner a process of its own.
        let process = std::process::Command::new("sleep")
            .arg("1")
            .spawn()
            .unwrap();
        let (spawned, peer) =
            supervisor::spawned_for_test(owner.clone(), owner.pid, owner.started_at, true).await;
        let spawned = spawned.with_owner_process_for_test(process);
        let first = daemon.supervision_of(&id, &spawned);
        daemon.install(&first, spawned.control.clone(), None, true);
        let relaying = supervisor::supervise(daemon.clone(), first, spawned);

        // The record moves past that run: its end is written by another
        // hand, and a later run is installed under the id, its owner
        // serving at the address.
        assert!(
            daemon
                .mark_exited(&id, AgentStatus::Exited { code: Some(0) })
                .is_some()
        );
        assert_eq!(still_owed(&daemon).len(), 1, "the first run's owner");
        relaunched(&daemon, &id);
        let later = of(&daemon, &id, &an_owner(7));
        let (control, _stop) = watch::channel(None);
        daemon.install(&later, control.clone(), None, false);
        let socket = socket_path(&daemon.home, &id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        // The first relay's link goes.
        drop(peer);
        tokio::time::timeout(std::time::Duration::from_secs(10), relaying)
            .await
            .expect("an overtaken relay ends")
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "nothing connected to the later run's owner"
        );
        assert!(installed(&daemon, &id, &control), "the later run's control");
        assert_eq!(
            lock(&daemon.state).registry.get(&id).unwrap().status,
            AgentStatus::Created,
            "and its record, as it was"
        );
        assert!(
            still_owed(&daemon).is_empty(),
            "the first run's owner, reaped, is owed nothing more"
        );
    }

    /// A launch waits for a claim another part of the daemon holds on its
    /// address, and goes on once it is dropped: two things of one daemon
    /// are never at one address together.
    #[tokio::test]
    async fn a_launch_waits_for_the_address_while_another_holds_it() {
        let (_dir, daemon, record, marker) = saved().await;
        let held = claimed(&daemon, &record.id);
        let restoring = tokio::spawn({
            let daemon = daemon.clone();
            async move { daemon.restore_agents().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            !marker.exists() && !restoring.is_finished(),
            "nothing is started at an address somebody holds"
        );
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(20), restoring)
            .await
            .expect("the launch goes on once the address is free")
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restored command did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            daemon.address_for_launch(&record.id).is_some(),
            "and the address is free again once the run is supervised"
        );
        daemon.stop_all().await;
    }

    /// The pass of a daemon that opens leaves alone an address somebody
    /// holds: the owner stays owed and nothing connects. Where the
    /// address is free the owner is connected to, once.
    #[tokio::test]
    async fn the_pass_opens_no_address_that_somebody_holds() {
        let dir = TempDir::new().unwrap();
        let owner = a_living_owner();
        let (daemon, id) = holding(&dir, &owner);
        let owed = ended(&daemon, &id, &owner);
        let (socket, exit) = left_behind(&daemon, &id, &owner);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let held = claimed(&daemon, &id);
        daemon.acknowledge_owners();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "its address is somebody's"
        );
        assert!(exit.exists());
        assert_eq!(still_owed(&daemon), vec![owed.clone()]);
        drop(held);

        daemon.acknowledge_owners();
        // A second pass on its heels finds the first one's claim.
        daemon.acknowledge_owners();
        let connected =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await;
        assert!(connected.is_ok(), "the owner is connected to");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "and by one of them only"
        );
        assert_eq!(still_owed(&daemon), vec![owed]);
    }

    /// A launch that comes before the pass, at an id whose earlier owner
    /// still waits: it holds no claim while it waits for that owner to
    /// leave, so the pass can have the address and acknowledge the owner,
    /// and the launch then goes on. Were the claim taken first, each
    /// would wait for the other until the launch gave up.
    #[tokio::test]
    async fn a_launch_ahead_of_the_pass_does_not_keep_the_earlier_owner_from_being_let_go() {
        use agentdocker_core::session::{FORMAT, OwnerHello, exit_path, socket_path};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (_dir, daemon, record, marker) = saved().await;
        let owner = a_living_owner();
        let child = ChildIdentity {
            pid: 1,
            started_at: Utc::now() - Duration::seconds(60),
            tty: false,
        };
        let owed = Unacknowledged {
            agent: record.id.clone(),
            owner: owner.clone(),
            child_pid: Some(child.pid),
            child_started_at: Some(child.started_at),
            at: Utc::now(),
        };
        {
            let mut state = lock(&daemon.state);
            state
                .store
                .put_document(
                    crate::store::UNACKNOWLEDGED_EXIT,
                    owed.agent.as_str(),
                    &owed,
                )
                .unwrap();
            state
                .unacknowledged
                .insert(owed.agent.clone(), owed.clone());
        }
        let socket = socket_path(&daemon.home, &record.id);
        let exit = exit_path(&daemon.home, &record.id);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let report = ExitReport {
            agent: record.id.clone(),
            owner: owner.clone(),
            child: child.clone(),
            code: Some(0),
            signal: None,
            log_flushed: true,
            at: Utc::now(),
            never_ran: None,
        };
        std::fs::write(&exit, serde_json::to_vec(&report).unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let held = agentdocker_host::lock::try_exclusive(&socket.with_extension("lock"))
            .unwrap()
            .unwrap();

        // The launch first: it waits for the earlier owner to leave.
        let restoring = tokio::spawn({
            let daemon = daemon.clone();
            async move { daemon.restore_agents().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(!marker.exists() && !restoring.is_finished());
        // Then the pass, which can still have the address.
        daemon.acknowledge_owners();
        let (stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                .await
                .expect("the pass reaches the earlier owner while the launch waits")
                .unwrap();
        let (reader, mut writer) = stream.into_split();
        let hello = OwnerHello {
            format: FORMAT,
            agent: record.id.clone(),
            owner_pid: owner.pid,
            owner_started_at: owner.started_at,
            child: Some(child),
            activated: true,
            output_offset: 0,
        };
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<OwnerCommand>(&received.unwrap()).unwrap(),
            OwnerCommand::Acknowledge
        );
        drop(lines);
        drop(writer);
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(20), restoring)
            .await
            .expect("the launch goes on once the earlier owner has left")
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restored command did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        daemon.stop_all().await;
    }

    #[tokio::test]
    async fn failed_initial_launch_persistence_also_reaps_its_owned_group() {
        let dir = TempDir::new().unwrap();
        let daemon =
            Arc::new(Daemon::open(dir.path().join("state"), dir.path().join("host.sock")).unwrap());
        lock(&daemon.state)
            .store
            .reject_event_for_test("agent_started");
        let response = daemon
            .handle(Request::Run {
                spec: AgentSpec {
                    name: "failed-initial-launch".into(),
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        "printf executed > must-not-execute; exec sleep 30".into(),
                    ],
                    workdir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            })
            .await;
        assert!(matches!(
            response,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        let state = lock(&daemon.state);
        assert!(state.supervised.is_empty());
        let record = state.registry.all().next().unwrap();
        assert_eq!(record.status, AgentStatus::Created);
        assert!(record.pid.is_none());
        assert_eq!(
            state.store.load_agents().unwrap()[0].status,
            AgentStatus::Created
        );
        assert!(!dir.path().join("must-not-execute").exists());
    }

    #[tokio::test]
    async fn failed_restore_preparation_never_starts_a_writer_or_consumes_its_point() {
        for statement in [
            "CREATE TRIGGER fail BEFORE INSERT ON leases BEGIN SELECT RAISE(ABORT, 'lease fault'); END;",
            "CREATE TRIGGER fail BEFORE INSERT ON events WHEN json_extract(NEW.json, '$.kind.event') = 'agent_restoring' BEGIN SELECT RAISE(ABORT, 'event fault'); END;",
            "CREATE TRIGGER fail BEFORE INSERT ON agents WHEN json_extract(NEW.json, '$.status.state') = 'created' BEGIN SELECT RAISE(ABORT, 'identity fault'); END;",
        ] {
            let (_dir, daemon, record, marker) = saved().await;
            let conn = crate::sqlite_fixture::open(daemon.home.join("state.db")).unwrap();
            conn.execute_batch(statement).unwrap();
            daemon.restore_agents().await;
            let state = lock(&daemon.state);
            assert!(
                state.storage_error.is_some(),
                "fixture trigger must fire: {statement}"
            );
            assert!(!marker.exists(), "no writer starts on failed preparation");
            assert!(state.supervised.is_empty());
            assert!(
                state.store.load_leases().unwrap().is_empty(),
                "atomic lease rollback"
            );
            assert!(
                state
                    .store
                    .document::<RestorePoint>("restore_point", record.id.as_str())
                    .unwrap()
                    .is_some()
            );
            assert_eq!(state.store.load_agents().unwrap()[0].status, record.status);
        }
    }

    #[tokio::test]
    async fn failed_prelaunch_cleanup_preserves_memory_and_durable_protection() {
        for statement in [
            "CREATE TRIGGER fail BEFORE INSERT ON agents WHEN json_extract(NEW.json, '$.status.state') = 'failed' BEGIN SELECT RAISE(ABORT, 'status fault'); END;",
            "CREATE TRIGGER fail BEFORE DELETE ON documents WHEN OLD.kind = 'restore_point' BEGIN SELECT RAISE(ABORT, 'point fault'); END;",
            "CREATE TRIGGER fail BEFORE DELETE ON leases BEGIN SELECT RAISE(ABORT, 'release fault'); END;",
            "CREATE TRIGGER fail BEFORE INSERT ON events WHEN json_extract(NEW.json, '$.kind.event') = 'agent_exited' BEGIN SELECT RAISE(ABORT, 'exit event fault'); END;",
        ] {
            let (_dir, daemon, record, marker) = saved().await;
            {
                let mut state = lock(&daemon.state);
                let current = state.registry.get_mut(&record.id).unwrap();
                current.spec.command = vec!["/agentdocker-missing-fixture-executable".into()];
                let current = current.clone();
                state.store.upsert_agent(&current).unwrap();
            }
            let connection = crate::sqlite_fixture::open(daemon.home.join("state.db")).unwrap();
            connection.execute_batch(statement).unwrap();
            daemon.restore_agents().await;
            let state = lock(&daemon.state);
            assert!(state.storage_error.is_some(), "{statement}");
            assert_eq!(state.leases.by_holder(&record.id).len(), 1, "{statement}");
            assert_eq!(state.store.load_leases().unwrap().len(), 1, "{statement}");
            assert_eq!(
                state.registry.get(&record.id).unwrap().status,
                state.store.load_agents().unwrap()[0].status
            );
            assert!(!marker.exists());
            assert!(state.supervised.is_empty());
        }
    }

    #[tokio::test]
    async fn failed_restore_completion_kills_and_reaps_the_owned_group() {
        let (_dir, daemon, record, marker) = saved().await;
        lock(&daemon.state)
            .store
            .reject_event_for_test("agent_restored");
        daemon.restore_agents().await;
        let state = lock(&daemon.state);
        assert!(state.storage_error.is_some());
        assert!(state.supervised.is_empty(), "failed launch must be reaped");
        assert!(
            !marker.exists(),
            "failed completion cannot execute the command"
        );
        let current = state.registry.get(&record.id).unwrap();
        assert_eq!(current.status, AgentStatus::Created);
        assert!(
            current.pid.is_none(),
            "uncommitted Running identity stays private to supervision"
        );
        assert_eq!(state.leases.by_holder(&record.id).len(), 1);
        assert!(
            state
                .store
                .document::<RestorePoint>("restore_point", record.id.as_str())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            state.store.load_leases().unwrap().len(),
            1,
            "failed storage retains durable protection"
        );
    }

    #[tokio::test]
    async fn native_exit_faults_retain_the_record_leases_channel_and_journal() {
        use agentdocker_core::channel::{Channel, ChannelId, ChannelSubject};
        for fault in [
            "CREATE TRIGGER fail BEFORE INSERT ON events WHEN json_extract(NEW.json, '$.kind.event') = 'agent_exited' BEGIN SELECT RAISE(ABORT, 'exit event'); END;",
            "CREATE TRIGGER fail BEFORE DELETE ON leases BEGIN SELECT RAISE(ABORT, 'lease delete'); END;",
            "CREATE TRIGGER fail BEFORE INSERT ON documents WHEN NEW.kind = 'channel' AND json_extract(NEW.json, '$.closed_at') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'channel close'); END;",
            "CREATE TRIGGER fail BEFORE INSERT ON journal BEGIN SELECT RAISE(ABORT, 'journal'); END;",
        ] {
            let (_dir, daemon, record, _marker) = saved().await;
            daemon.restore_agents().await;
            let channel = Channel {
                id: ChannelId::from("exit-fixture"),
                project: record.project.as_ref().unwrap().id(),
                name: None,
                subject: ChannelSubject::Task {
                    task: "exit fixture".into(),
                },
                members: vec![record.id.clone()],
                opened_by: None,
                opened_at: Utc::now(),
                reviews: Vec::new(),
                closed_at: None,
                resolution: None,
                role: None,
            };
            let journal_before = {
                let mut state = lock(&daemon.state);
                state
                    .store
                    .put_document("channel", channel.id.as_str(), &channel)
                    .unwrap();
                state.channels.insert(channel.id.clone(), channel.clone());
                state.store.max_journal_seq(&channel.project).unwrap()
            };
            let connection = crate::sqlite_fixture::open(daemon.home.join("state.db")).unwrap();
            connection.execute_batch(fault).unwrap();
            let response = daemon
                .handle(Request::Stop {
                    agent: record.id.to_string(),
                    force: true,
                })
                .await;
            assert!(matches!(response, Response::Agent { .. }), "{response:?}");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !lock(&daemon.state).supervised.is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "owned fixture did not exit"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let state = lock(&daemon.state);
            assert!(
                state.storage_error.is_some(),
                "fault was not reached: {fault}"
            );
            let current = state.registry.get(&record.id).unwrap();
            assert_eq!(current.status, AgentStatus::Stopping);
            assert_eq!(state.store.load_agents().unwrap()[0].status, current.status);
            assert_eq!(state.leases.by_holder(&record.id).len(), 1);
            assert_eq!(state.store.load_leases().unwrap().len(), 1);
            assert_eq!(state.channels.get(&channel.id).unwrap(), &channel);
            assert_eq!(
                state
                    .store
                    .document::<Channel>("channel", channel.id.as_str())
                    .unwrap(),
                Some(channel.clone())
            );
            assert_eq!(
                state.store.max_journal_seq(&channel.project).unwrap(),
                journal_before
            );
            assert!(!supervisor::group_exists(current.pid.unwrap()));
        }
    }

    #[tokio::test]
    async fn a_restore_waits_for_coverage_and_failed_attachment_prevents_its_first_edit() {
        let (dir, daemon, record, marker) = saved().await;
        std::fs::write(dir.path().join("Agentfile.toml"), "").unwrap();
        {
            let project = project::discover(dir.path());
            let mut state = lock(&daemon.state);
            let current = state.registry.get_mut(&record.id).unwrap();
            current.project = Some(project);
            let current = current.clone();
            state.store.upsert_agent(&current).unwrap();
        }
        daemon.expect_watcher();
        let (sender, mut pending) = tokio::sync::mpsc::channel(8);
        daemon.set_watcher_attach(sender);
        let restoring = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.restore_agents().await })
        };
        let attachment = tokio::time::timeout(std::time::Duration::from_secs(2), pending.recv())
            .await
            .unwrap()
            .expect("restore requests actual checkout attachment");
        assert!(
            !marker.exists(),
            "worker cannot edit while attachment is pending"
        );
        attachment
            .ack
            .send(Err("fixture watcher unavailable".into()))
            .unwrap();
        restoring.await.unwrap();
        assert!(!marker.exists(), "no worker on failed attachment");
        assert!(lock(&daemon.state).supervised.is_empty());
    }

    /// While coordination is offered to a successor, a restore writes
    /// nothing and changes nothing: no lease moves in memory, no writer
    /// starts, the restore point stays, and the store has no fault. The
    /// daemon that writes next — this one after an abort — restores it.
    #[tokio::test]
    async fn a_fenced_restore_leaves_the_intent_for_the_daemon_that_writes_next() {
        let (_dir, daemon, record, marker) = saved().await;
        let leases_before = lock(&daemon.state).leases.by_holder(&record.id).len();
        let seq_before = lock(&daemon.state).next_seq;
        daemon.offer_transfer(1).expect("nothing in flight");

        daemon.restore_agents().await;
        {
            let state = lock(&daemon.state);
            assert!(
                state.storage_error.is_none(),
                "a fenced skip is not a fault"
            );
            assert!(!marker.exists(), "no writer starts while fenced");
            assert!(state.supervised.is_empty());
            assert_eq!(state.leases.by_holder(&record.id).len(), leases_before);
            assert_eq!(
                state.registry.get(&record.id).unwrap().status,
                record.status,
                "not even the starting identity moved"
            );
            assert!(
                state
                    .store
                    .document::<RestorePoint>("restore_point", record.id.as_str())
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                state.next_seq,
                seq_before + 1,
                "only the offer itself was recorded"
            );
        }
        // An explicit stop while fenced cannot clear the intent either:
        // memory keeps saying what the disk says.
        daemon.clear_restore(&record.id);
        assert!(
            lock(&daemon.state)
                .registry
                .get(&record.id)
                .unwrap()
                .spec
                .restore,
            "restore intent survives a fenced clear"
        );

        assert!(daemon.abort_transfer("test"));
        daemon.restore_agents().await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                deadline > std::time::Instant::now(),
                "restored after the abort"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            lock(&daemon.state).registry.get(&record.id).unwrap().status,
            AgentStatus::Running
        );
        daemon.stop_all().await;
    }

    #[tokio::test]
    async fn a_naturally_completed_restore_enabled_command_stays_completed() {
        let (_dir, daemon, record, marker) = saved().await;
        // A completed command has no shutdown point. Opt-in restore is not a
        // restart-on-success policy.
        lock(&daemon.state)
            .store
            .delete_document("restore_point", record.id.as_str())
            .unwrap();
        daemon.restore_agents().await;
        assert!(!marker.exists());
        assert!(lock(&daemon.state).supervised.is_empty());
    }

    #[tokio::test]
    async fn interrupted_preparation_recovers_the_same_identity_and_complete_protection() {
        let (_dir, daemon, record, marker) = saved().await;
        let home = daemon.home.clone();
        let socket = daemon.socket.clone();
        let (prepared, _) = daemon.prepare_restore(&record).unwrap().unwrap();
        assert_eq!(prepared.status, AgentStatus::Created);
        assert!(!marker.exists());
        // Lose the daemon after the transaction and before process spawn.
        drop(daemon);
        let daemon = Arc::new(Daemon::open(home, socket).unwrap());
        daemon.restore_agents().await;
        let (running, protected) = {
            let state = lock(&daemon.state);
            (
                state.registry.get(&record.id).unwrap().status == AgentStatus::Running,
                state.store.load_leases().unwrap().len() == 1,
            )
        };
        daemon.stop_all().await;
        assert!(running && protected);
    }

    #[tokio::test]
    async fn invalid_restore_evidence_disables_coordination_instead_of_becoming_empty_context() {
        let (_dir, daemon, record, marker) = saved().await;
        lock(&daemon.state)
            .store
            .put_document("reads", record.id.as_str(), &json!({"invalid":"read set"}))
            .unwrap();
        daemon.restore_agents().await;
        assert!(!marker.exists());
        let state = lock(&daemon.state);
        assert!(state.storage_error.is_some());
        assert!(state.supervised.is_empty());
        assert!(
            state
                .store
                .document::<RestorePoint>("restore_point", record.id.as_str())
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn protection_expiring_during_restore_checks_prevents_spawn() {
        let (_dir, daemon, record, marker) = saved().await;
        let (prepared, _) = daemon.prepare_restore(&record).unwrap().unwrap();
        {
            let mut state = lock(&daemon.state);
            let mut lease = state.leases.by_holder(&record.id)[0].clone();
            lease.expires_at = Utc::now() - Duration::seconds(1);
            state.leases.restore(lease);
        }
        assert!(supervisor::spawn(&daemon, &prepared).await.is_err());
        assert!(!marker.exists());
        assert!(lock(&daemon.state).supervised.is_empty());
    }

    #[tokio::test]
    async fn conflicting_reclaimed_protection_prevents_restore() {
        let (_dir, daemon, record, marker) = saved().await;
        let spec = AgentSpec {
            name: "rival".into(),
            ..Default::default()
        };
        let Response::Agent { agent: rival } = daemon
            .handle(Request::Register {
                spec,
                pid: None,
                session: None,
            })
            .await
        else {
            panic!("rival registration failed")
        };
        assert!(matches!(
            daemon
                .handle(Request::Claim {
                    agent: rival.id.to_string(),
                    resource: "task:restore-protection".into(),
                    mode: LeaseMode::Exclusive,
                    ttl_secs: 300,
                    wait_secs: 0,
                    priority: 0,
                    note: None,
                    amount: None,
                    automatic: false,
                    actor: None,
                    fresh: false,
                })
                .await,
            Response::Lease { .. }
        ));
        daemon.restore_agents().await;
        assert!(!marker.exists());
        let state = lock(&daemon.state);
        assert!(matches!(
            state.registry.get(&record.id).unwrap().status,
            AgentStatus::Failed { .. }
        ));
        assert_eq!(state.leases.by_holder(&rival.id).len(), 1);
    }
}
