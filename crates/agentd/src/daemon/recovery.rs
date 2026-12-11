//! Journal checkpoints are persisted before optional lease release. A replacement
//! explicitly accepts only after content verification; acceptance never transfers locks.
use super::*;
use agentdocker_core::container::ContainerEnvironment;
use agentdocker_core::{Checkpoint, ReadMark, Recovery, Validation};
use agentdocker_host::content;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::Stdio;

/// What a checkpoint keeps, as the request spelt it; `release` ends the
/// agent's leases once it is durable.
pub(super) struct CheckpointArgs {
    pub key: String,
    pub task: String,
    pub assumptions: Vec<String>,
    pub next_steps: Vec<String>,
    pub links: Vec<agentdocker_core::Link>,
    pub release: bool,
}

impl Daemon {
    pub(super) fn checkpoints(&self, reference: Option<&str>) -> Response {
        let mut state = lock(&self.state);
        let agent = match reference.map(|r| state.resolve(r)).transpose() {
            Ok(a) => a,
            Err(e) => return *e,
        };
        match state.read_store("checkpoint", |store| {
            store.documents::<Checkpoint>("checkpoint", agent.as_ref())
        }) {
            Ok(checkpoints) => Response::Checkpoints { checkpoints },
            Err(e) => *e,
        }
    }

    /// Forget checkpoints older than `older_than_secs`, and the handoff
    /// bundles that carry them. A checkpoint stays while anyone who could
    /// still act on it is live: its author, the agent that accepted it, or
    /// the agent a handoff of it is addressed to.
    pub(super) fn checkpoint_prune(
        &self,
        reference: Option<&str>,
        older_than_secs: u64,
    ) -> Response {
        let mut state = lock(&self.state);
        let agent = match reference.map(|r| state.resolve(r)).transpose() {
            Ok(a) => a,
            Err(e) => return *e,
        };
        let Some(cutoff) = cutoff_before(older_than_secs) else {
            return Response::Pruned { removed: 0 };
        };
        let checkpoints = match state.read_store("checkpoint", |store| {
            store.documents::<Checkpoint>("checkpoint", agent.as_ref())
        }) {
            Ok(checkpoints) => checkpoints,
            Err(e) => return *e,
        };
        let handoffs = match state.read_store("handoff", |store| {
            store.documents::<agentdocker_core::HandoffBundle>("handoff", None)
        }) {
            Ok(handoffs) => handoffs,
            Err(e) => return *e,
        };
        let addressed: HashMap<&str, &AgentId> = handoffs
            .iter()
            .filter_map(|bundle| Some((bundle.id.as_str(), bundle.to.as_ref()?)))
            .collect();
        let gone: Vec<String> = checkpoints
            .iter()
            .filter(|c| c.created_at <= cutoff)
            .filter(|c| {
                let mut parties = vec![&c.from];
                parties.extend(c.accepted_by.iter());
                parties.extend(addressed.get(c.id.as_str()).copied());
                !parties.into_iter().any(|party| state.is_live(party))
            })
            .map(|c| c.id.clone())
            .collect();
        if gone.is_empty() {
            return Response::Pruned { removed: 0 };
        }
        // The rows and their announcement are one transaction, so memory
        // never believes a deletion the store did not keep.
        let event = Event::new(
            EventKind::CheckpointsPruned {
                checkpoints: gone.clone(),
            },
            Utc::now(),
        );
        let _ = state.transition(
            "checkpoint prune",
            event,
            |store, event| store.delete_checkpoints_with_event(&gone, event),
            |_| {},
        );
        if let Some(error) = state.write_failure() {
            return error;
        }
        info!(removed = gone.len(), "pruned checkpoints");
        Response::Pruned {
            removed: gone.len(),
        }
    }

    pub(super) async fn checkpoint(&self, reference: &str, args: CheckpointArgs) -> Response {
        let CheckpointArgs {
            key,
            task,
            assumptions,
            next_steps,
            links,
            release,
        } = args;
        if let Err(reason) = agentdocker_core::link::check(&links) {
            return Response::error(ErrorCode::Invalid, reason);
        }
        if key.is_empty()
            || key.len() > 128
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Response::error(
                ErrorCode::Invalid,
                "checkpoint key must be 1–128 letters, digits, hyphens or underscores",
            );
        }
        if task.is_empty()
            || task.len()
                + assumptions
                    .iter()
                    .chain(&next_steps)
                    .map(String::len)
                    .sum::<usize>()
                > 65536
        {
            return Response::error(
                ErrorCode::Invalid,
                "checkpoint needs a task and at most 64 KiB of notes",
            );
        }
        let (agent, checkout, _) = match self.reader_checkout(reference) {
            Ok(v) => v,
            Err(e) => return *e,
        };
        if release {
            // The release barrier, passed before any lock is taken: changes
            // the watcher is still debouncing reach the ledger first, so the
            // release entry written under the lock below sees them.
            self.flush_release_watcher(reference, None).await;
        }
        let id = format!("{}:{key}", agent.as_str());
        {
            let mut state = lock(&self.state);
            match state.read_store("checkpoint", |store| {
                store.document::<Checkpoint>("checkpoint", &id)
            }) {
                Ok(Some(checkpoint)) => {
                    return checkpoint_retry(checkpoint, release, &task, &assumptions, &next_steps);
                }
                Ok(None) => {}
                Err(e) => return *e,
            }
        }
        let root = checkout.clone();
        let version = match tokio::task::spawn_blocking(move || content::fingerprint(&root)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return unreadable_checkout(e),
            Err(e) => return Response::internal(e),
        };
        let mut state = lock(&self.state);
        if !state
            .registry
            .get(&agent)
            .is_some_and(|a| a.status == AgentStatus::Running)
        {
            return Response::error(ErrorCode::Forbidden, "agent stopped during checkpoint");
        }
        // Recheck under the mutation lock after host I/O: concurrent retries must
        // not overwrite the winning checkpoint or its acknowledgement.
        match state.read_store("checkpoint", |store| {
            store.document::<Checkpoint>("checkpoint", &id)
        }) {
            Ok(Some(checkpoint)) => {
                return checkpoint_retry(checkpoint, release, &task, &assumptions, &next_steps);
            }
            Ok(None) => {}
            Err(e) => return *e,
        }
        let reads = match state.read_store("reads", |store| {
            store.document::<Vec<ReadMark>>("reads", agent.as_str())
        }) {
            Ok(reads) => reads.unwrap_or_default(),
            Err(e) => return *e,
        };
        let checkpoint = Checkpoint {
            id: id.clone(),
            from: agent.clone(),
            checkout,
            created_at: Utc::now(),
            task,
            assumptions,
            next_steps,
            links,
            reads,
            version,
            environment: state
                .registry
                .get(&agent)
                .and_then(ContainerEnvironment::of),
            accepted_by: None,
            release_leases: release,
        };
        let event = Event::new(
            EventKind::CheckpointSaved {
                agent: agent.clone(),
                checkpoint: id.clone(),
            },
            Utc::now(),
        );
        let _ = state.transition(
            "checkpoint",
            event,
            |store, event| store.put_document_with_event("checkpoint", &id, &checkpoint, event),
            |_| {},
        );
        if let Some(error) = state.write_failure() {
            return error;
        }
        if release {
            state.release_all(
                agent.as_str(),
                None,
                agentdocker_core::SummarySource::Explicit,
                false,
                None,
            );
        }
        Response::Checkpoint { checkpoint }
    }

    pub(super) async fn resume(&self, reference: &str, id: &str, acknowledge: bool) -> Response {
        let (agent, checkout, _) = match self.reader_checkout(reference) {
            Ok(v) => v,
            Err(e) => return *e,
        };
        let checkpoint = match lock(&self.state).read_store("checkpoint", |store| {
            store.document::<Checkpoint>("checkpoint", id)
        }) {
            Ok(Some(c)) => c,
            Ok(None) => return Response::error(ErrorCode::NotFound, "checkpoint not found"),
            Err(e) => return *e,
        };
        if checkpoint.checkout != checkout {
            return Response::error(
                ErrorCode::Forbidden,
                "handoff belongs to a different physical checkout; integrate it before resuming",
            );
        }
        let saved = checkpoint.clone();
        let checked = tokio::task::spawn_blocking(move || {
            let stale = super::working::check_reads(&saved.reads);
            let same = content::fingerprint(&saved.checkout).is_ok_and(|v| v == saved.version);
            (stale, same)
        })
        .await;
        let (stale, checkout_matches) = match checked {
            Ok(v) => v,
            Err(e) => return Response::internal(e),
        };
        let mut state = lock(&self.state);
        if !state
            .registry
            .get(&agent)
            .is_some_and(|a| a.status == AgentStatus::Running)
        {
            return Response::error(
                ErrorCode::Forbidden,
                "replacement stopped during verification",
            );
        }
        let mut checkpoint = match state.read_store("checkpoint", |store| {
            store.document::<Checkpoint>("checkpoint", id)
        }) {
            Ok(Some(c)) => c,
            Ok(None) => return Response::error(ErrorCode::NotFound, "checkpoint disappeared"),
            Err(e) => return *e,
        };
        let environment = state
            .registry
            .get(&agent)
            .and_then(ContainerEnvironment::of);
        let environment_matches =
            ContainerEnvironment::matches(&checkpoint.environment, &environment);
        // A checkpoint made by a handoff carries a bundle: it may name its
        // recipient, ask for its leases to move, and say where the sender
        // had read the journal to.
        let bundle = match state.read_store("handoff", |store| {
            store.document::<agentdocker_core::HandoffBundle>("handoff", id)
        }) {
            Ok(bundle) => bundle,
            Err(e) => return *e,
        };
        if acknowledge
            && bundle
                .as_ref()
                .and_then(|b| b.to.as_ref())
                .is_some_and(|to| to != &agent)
        {
            return Response::error(
                ErrorCode::Forbidden,
                "handoff is addressed to another agent",
            );
        }
        if acknowledge {
            if !stale.is_empty() || !checkout_matches || !environment_matches {
                return Response::error(
                    ErrorCode::Conflict,
                    "handoff content or image environment changed; review it, reread, and create a new checkpoint before accepting",
                );
            }
            if checkpoint.accepted_by.as_ref().is_some_and(|a| a != &agent) {
                return Response::error(
                    ErrorCode::Conflict,
                    "handoff was already accepted by another session",
                );
            }
            if checkpoint.accepted_by.is_none() {
                // Do not overwrite observations the replacement already made.
                let current = match state.read_store("reads", |store| {
                    store.document::<Vec<ReadMark>>("reads", agent.as_str())
                }) {
                    Ok(v) => v.unwrap_or_default(),
                    Err(e) => return *e,
                };
                let mut reads: BTreeMap<_, _> = checkpoint
                    .reads
                    .iter()
                    .cloned()
                    .map(|m| (m.path.clone(), m))
                    .collect();
                for mark in current {
                    reads.insert(mark.path.clone(), mark);
                }
                let capacity = state.store.read_capacity();
                if reads.len() > capacity {
                    return Response::error(
                        ErrorCode::Invalid,
                        format!(
                            "combined read set of {} observations exceeds the read-set capacity of {capacity}",
                            reads.len()
                        ),
                    );
                }
                checkpoint.accepted_by = Some(agent.clone());
                let now = Utc::now();
                // Ownership moves with acceptance, in the same transaction:
                // a bundle that asked for it hands its leases over here.
                // What they were before, to put back exactly if the write
                // fails: the holder and when it took each.
                let before: std::collections::HashMap<LeaseId, Lease> = bundle
                    .iter()
                    .filter(|b| b.transfer_leases)
                    .flat_map(|b| b.leases.iter())
                    .filter_map(|lease| state.leases.get(&lease.id).cloned())
                    .map(|lease| (lease.id.clone(), lease))
                    .collect();
                let transferred = match &bundle {
                    Some(b) if b.transfer_leases => state.leases.transfer_selected(
                        &b.from,
                        &agent,
                        &b.leases.iter().map(|lease| lease.id.clone()).collect(),
                        now,
                    ),
                    _ => Vec::new(),
                };
                let mut events = vec![Event::new(
                    EventKind::HandoffAccepted {
                        agent: agent.clone(),
                        checkpoint: id.into(),
                    },
                    now,
                )];
                if let Some(b) = &bundle {
                    events.extend(transferred.iter().map(|lease| {
                        Event::new(
                            EventKind::LeaseTransferred {
                                lease: lease.clone(),
                                from: b.from.clone(),
                                to: agent.clone(),
                            },
                            now,
                        )
                    }));
                }
                // The recipient continues reading the journal where the
                // sender left off: the cursor and its event commit with the
                // acceptance, never after it.
                let cursor = bundle
                    .as_ref()
                    .and_then(|b| Some((b.project.clone()?, b.journal_cursor?)))
                    .filter(|(project, seq)| {
                        state
                            .cursor(agent.as_str(), project)
                            .is_none_or(|current| current < *seq)
                    });
                if let Some((project, seq)) = &cursor {
                    events.push(Event::new(
                        EventKind::JournalRead {
                            reader: agent.to_string(),
                            project: project.clone(),
                            seq: *seq,
                        },
                        now,
                    ));
                }
                let _ = state.commit(
                    "handoff acceptance",
                    events,
                    |store, events| {
                        store.accept_handoff(
                            &checkpoint,
                            &agent,
                            &reads.into_values().collect::<Vec<_>>(),
                            &transferred,
                            cursor
                                .as_ref()
                                .map(|(project, seq)| (agent.as_str(), project, *seq, now)),
                            events,
                        )
                    },
                    |state, _, ()| {
                        if let Some((project, seq)) = &cursor {
                            state
                                .journal_cursors
                                .insert((agent.to_string(), project.clone()), *seq);
                        }
                    },
                );
                if let Some(error) = state.write_failure() {
                    // The table already moved these leases; put exactly
                    // them back so memory matches what was (not) written.
                    if let Some(b) = &bundle {
                        for lease in &transferred {
                            let back = before.get(&lease.id).cloned().unwrap_or_else(|| {
                                let mut back = lease.clone();
                                back.holder = b.from.clone();
                                back
                            });
                            state.leases.restore(back);
                        }
                    }
                    return error;
                }
            }
        }
        let validations = match state.read_store("matching_validations", |store| {
            store.matching_validations(&checkpoint.checkout, &checkpoint.version)
        }) {
            Ok(v) => v
                .into_iter()
                .filter(|v| {
                    checkout_matches
                        && environment_matches
                        && ContainerEnvironment::matches(&v.environment, &environment)
                })
                .collect(),
            Err(e) => return *e,
        };
        Response::Recovery {
            recovery: Recovery {
                checkpoint,
                stale,
                checkout_matches,
                environment_matches,
                validations,
            },
        }
    }

    pub(super) fn validations(&self, reference: &str) -> Response {
        let mut state = lock(&self.state);
        let agent = match state.resolve(reference) {
            Ok(a) => a,
            Err(e) => return *e,
        };
        match state.read_store("validation", |store| {
            store.documents::<Validation>("validation", Some(&agent))
        }) {
            Ok(validations) => Response::Validations { validations },
            Err(e) => *e,
        }
    }

    pub(super) async fn validate(
        self: &Arc<Self>,
        reference: &str,
        command: Vec<String>,
        timeout_secs: u64,
    ) -> Response {
        if command.first().is_none_or(String::is_empty)
            || command.len() > 256
            || timeout_secs == 0
            || timeout_secs > 600
        {
            return Response::error(
                ErrorCode::Invalid,
                "validation needs a command and a timeout of 1–600 seconds",
            );
        }
        let (agent, checkout, _) = match self.reader_checkout(reference) {
            Ok(v) => v,
            Err(e) => return *e,
        };
        let container_record = self.container_record(&agent);
        if container_record
            .as_ref()
            .is_some_and(|r| r.container.as_ref().unwrap().workspace.is_none())
        {
            return Response::error(
                ErrorCode::Invalid,
                "image validation requires a mounted checkout; launch with --mount-checkout",
            );
        }
        let root = checkout.clone();
        let (before, head) = match tokio::task::spawn_blocking(move || {
            content::fingerprint(&root)
                .map(|version| (version, vcs::state(&root).and_then(|v| v.head)))
        })
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return unreadable_checkout(e),
            Err(e) => return Response::internal(e),
        };
        let id = MessageId::generate().to_string();
        let log = self
            .home
            .join(agentdocker_core::paths::LOGS_DIR)
            .join(format!("validation-{id}.log"));
        if let Err(e) = std::fs::create_dir_all(self.home.join(agentdocker_core::paths::LOGS_DIR)) {
            return storage(e);
        }
        let output = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log)
        {
            Ok(f) => f,
            Err(e) => return storage(e),
        };
        let error = match output.try_clone() {
            Ok(f) => f,
            Err(e) => return storage(e),
        };
        let mut validation = Validation {
            id: id.clone(),
            agent: agent.clone(),
            checkout: checkout.clone(),
            command: command.clone(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            head,
            before,
            after: None,
            exit_code: None,
            timed_out: false,
            descendants_survived: false,
            log,
            environment: container_record.as_ref().and_then(ContainerEnvironment::of),
            container: None,
            error: None,
        };
        {
            let mut state = lock(&self.state);
            if !state
                .registry
                .get(&agent)
                .is_some_and(|a| a.status == AgentStatus::Running)
            {
                return Response::error(
                    ErrorCode::Forbidden,
                    "agent stopped before validation started",
                );
            }
            let event = Event::new(
                EventKind::ValidationStarted {
                    agent: agent.clone(),
                    validation: id.clone(),
                },
                Utc::now(),
            );
            let _ = state.transition(
                "validation start",
                event,
                |store, event| store.put_document_with_event("validation", &id, &validation, event),
                |_| {},
            );
            if let Some(error) = state.write_failure() {
                return error;
            }
        }
        if let Some(record) = container_record {
            drop(output);
            drop(error);
            if let Err(message) = self
                .validate_container(record, &mut validation, timeout_secs)
                .await
            {
                // The durable runner deadline remains active if the engine is unavailable.
                let _ = std::fs::write(&validation.log, &message);
                validation.error = Some(message);
            }
        } else {
            let mut cmd = tokio::process::Command::new(&command[0]);
            cmd.args(&command[1..])
                .current_dir(&checkout)
                .stdin(Stdio::null())
                .stdout(output)
                .stderr(error)
                .kill_on_drop(true);
            #[cfg(unix)]
            cmd.as_std_mut().process_group(0);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => return launch_failed(e),
            };
            // On Unix the command leads its own process group, ended as a
            // whole on a timeout and checked for survivors afterwards. On
            // Windows only the child itself is ended (kill_on_drop stands);
            // whether descendants survived is not known there yet, and the
            // field stays false rather than guessed.
            #[cfg(unix)]
            {
                let pid = child.id().and_then(signal_pid).unwrap();
                let mut group = ValidationGroup(Some(Pid::from_raw(-pid.as_raw())));
                match tokio::time::timeout(
                    std::time::Duration::from_secs(timeout_secs),
                    child.wait(),
                )
                .await
                {
                    Ok(Ok(status)) => validation.exit_code = status.code(),
                    Ok(Err(e)) => return Response::internal(e),
                    Err(_) => {
                        validation.timed_out = true;
                        let _ = kill(group.0.unwrap(), Signal::SIGKILL);
                        let _ = child.wait().await;
                    }
                }
                if !validation.timed_out && kill(group.0.unwrap(), None).is_ok() {
                    validation.descendants_survived = true;
                    let _ = kill(group.0.unwrap(), Signal::SIGKILL);
                }
                group.0 = None;
            }
            #[cfg(windows)]
            {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(timeout_secs),
                    child.wait(),
                )
                .await
                {
                    Ok(Ok(status)) => validation.exit_code = status.code(),
                    Ok(Err(e)) => return Response::internal(e),
                    Err(_) => {
                        validation.timed_out = true;
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                }
            }
        }
        validation.finished_at = Utc::now();
        validation.after = tokio::task::spawn_blocking(move || content::fingerprint(&checkout))
            .await
            .ok()
            .and_then(Result::ok);
        let passed = validation.passed();
        let mut state = lock(&self.state);
        let event = Event::new(
            EventKind::ValidationFinished {
                agent,
                validation: id.clone(),
                passed,
            },
            Utc::now(),
        );
        let _ = state.transition(
            "validation finish",
            event,
            |store, event| store.put_document_with_event("validation", &id, &validation, event),
            |_| {},
        );
        if let Some(error) = state.write_failure() {
            return error;
        }
        Response::Validation { validation, passed }
    }
}

fn checkpoint_retry(
    checkpoint: Checkpoint,
    release: bool,
    task: &str,
    assumptions: &[String],
    next_steps: &[String],
) -> Response {
    if checkpoint.release_leases == release
        && checkpoint.task == task
        && checkpoint.assumptions == assumptions
        && checkpoint.next_steps == next_steps
    {
        Response::Checkpoint { checkpoint }
    } else {
        Response::error(
            ErrorCode::Conflict,
            "checkpoint key already names different content",
        )
    }
}

#[cfg(unix)]
struct ValidationGroup(Option<Pid>);
#[cfg(unix)]
impl Drop for ValidationGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = kill(group, Signal::SIGKILL);
        }
    }
}
/// The store, or a file under the daemon's home, could not be read or
/// written.
pub(super) fn storage(error: impl std::fmt::Display) -> Response {
    Response::error(ErrorCode::StorageUnavailable, error.to_string())
}

/// The checkout could not be read to fingerprint it.
fn unreadable_checkout(error: impl std::fmt::Display) -> Response {
    Response::error(
        ErrorCode::Invalid,
        format!("the checkout cannot be read: {error}"),
    )
}

/// The command could not be started.
fn launch_failed(error: impl std::fmt::Display) -> Response {
    Response::error(ErrorCode::LaunchFailed, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture(tmp: &tempfile::TempDir) -> (Arc<Daemon>, PathBuf) {
        let root = tmp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), "one").unwrap();
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        for name in ["original", "replacement", "other"] {
            daemon
                .handle(Request::Register {
                    spec: AgentSpec {
                        name: name.into(),
                        workdir: Some(root.clone()),
                        ..AgentSpec::default()
                    },
                    pid: None,
                    session: None,
                })
                .await;
        }
        (daemon, root)
    }
    /// A checkpoint the store cannot read latches storage like any other
    /// store failure: the read answers `storage_unavailable`, and so does
    /// the next write, which changes nothing.
    #[tokio::test]
    async fn an_unreadable_checkpoint_latches_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        lock(&daemon.state)
            .store
            .put_document(
                "checkpoint",
                "original:broken",
                &serde_json::json!({"not": "a checkpoint"}),
            )
            .unwrap();
        let read = daemon.handle(Request::Checkpoints { agent: None }).await;
        assert!(
            matches!(
                &read,
                Response::Error {
                    code: ErrorCode::StorageUnavailable,
                    ..
                }
            ),
            "{read:?}"
        );
        let claim = daemon
            .handle(Request::Claim {
                agent: "original".into(),
                resource: "task:after".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await;
        assert!(
            matches!(
                &claim,
                Response::Error {
                    code: ErrorCode::StorageUnavailable,
                    ..
                }
            ),
            "{claim:?}"
        );
        let state = lock(&daemon.state);
        let owner = state.registry.resolve("original").unwrap();
        assert!(state.leases.by_holder(&owner).is_empty(), "nothing claimed");
    }

    /// Accepting a handoff seeds the recipient's read set with the
    /// sender's, joined to its own: the union keeps to the capacity in
    /// `agentd.toml`, and a refused acceptance changes nothing.
    #[tokio::test]
    async fn accepting_a_handoff_keeps_to_the_configured_read_set_capacity() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, root) = fixture(&tmp).await;
        for i in 0..101 {
            std::fs::write(root.join(format!("f{i}")), format!("{i}")).unwrap();
        }
        std::fs::write(
            daemon.home.join(agentdocker_core::config::FILE_NAME),
            "[read_set]\ncapacity = 100\n",
        )
        .unwrap();
        daemon.apply_read_set_capacity();
        let files = |range: std::ops::Range<usize>| -> Vec<String> {
            range.map(|i| format!("f{i}")).collect()
        };
        daemon.observe("original", files(0..70)).await;
        let Response::Checkpoint { checkpoint } = daemon
            .handle(Request::Checkpoint {
                agent: "original".into(),
                key: "full".into(),
                task: "read widely".into(),
                assumptions: Vec::new(),
                next_steps: Vec::new(),
                release_leases: false,
                links: Vec::new(),
            })
            .await
        else {
            panic!()
        };
        daemon.observe("replacement", files(70..101)).await;
        assert!(matches!(
            daemon.resume("replacement", &checkpoint.id, true).await,
            Response::Error { code: ErrorCode::Invalid, message, .. }
                if message.contains("101 observations") && message.contains("capacity of 100")
        ));
        assert!(
            matches!(daemon.reads("replacement"), Response::Reads { reads } if reads.len() == 31)
        );
        std::fs::write(
            daemon.home.join(agentdocker_core::config::FILE_NAME),
            "[read_set]\ncapacity = 101\n",
        )
        .unwrap();
        daemon.apply_read_set_capacity();
        assert!(matches!(
            daemon.resume("replacement", &checkpoint.id, true).await,
            Response::Recovery { recovery } if recovery.checkpoint.accepted_by.is_some()
        ));
        assert!(
            matches!(daemon.reads("replacement"), Response::Reads { reads } if reads.len() == 101)
        );
    }

    #[tokio::test]
    async fn handoff_is_durable_idempotent_and_refuses_stale_content() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, root) = fixture(&tmp).await;
        daemon.observe("original", vec!["file".into()]).await;
        let save = || Request::Checkpoint {
            agent: "original".into(),
            key: "step1".into(),
            task: "fix parser".into(),
            assumptions: vec!["file is one".into()],
            next_steps: vec!["add regression".into()],
            release_leases: false,
            links: Vec::new(),
        };
        let Response::Checkpoint { checkpoint } = daemon.handle(save()).await else {
            panic!()
        };
        assert_eq!(
            daemon.handle(save()).await,
            Response::Checkpoint {
                checkpoint: checkpoint.clone()
            }
        );
        std::fs::write(root.join("file"), "two").unwrap();
        let Response::Recovery { recovery } =
            daemon.resume("replacement", &checkpoint.id, false).await
        else {
            panic!()
        };
        assert_eq!(recovery.stale.len(), 1);
        assert!(!recovery.checkout_matches);
        assert!(matches!(
            daemon.resume("replacement", &checkpoint.id, true).await,
            Response::Error {
                code: ErrorCode::Conflict,
                ..
            }
        ));
        std::fs::write(root.join("file"), "one").unwrap();
        drop(daemon);
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        for _ in 0..2 {
            assert!(
                matches!(daemon.resume("replacement", &checkpoint.id, true).await, Response::Recovery { recovery } if recovery.checkpoint.accepted_by.is_some())
            );
        }
        assert!(matches!(
            daemon.resume("other", &checkpoint.id, true).await,
            Response::Error {
                code: ErrorCode::Conflict,
                ..
            }
        ));
        assert!(
            matches!(daemon.reads("replacement"), Response::Reads { reads } if reads.len() == 1)
        );
    }
    #[tokio::test]
    async fn checkpoint_prune_spares_live_parties_and_removes_their_bundles() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        let Response::Checkpoint { checkpoint } = daemon
            .handle(Request::Checkpoint {
                agent: "original".into(),
                key: "step1".into(),
                task: "fix parser".into(),
                assumptions: vec![],
                next_steps: vec![],
                release_leases: false,
                links: Vec::new(),
            })
            .await
        else {
            panic!()
        };
        let Response::Handoff { bundle, .. } = daemon
            .handle(Request::Handoff {
                agent: "original".into(),
                to: Some("replacement".into()),
                task: Some("carry on".into()),
                note: None,
                transfer_leases: false,
                key: Some("step2".into()),
                links: Vec::new(),
            })
            .await
        else {
            panic!()
        };
        let prune = |agent: Option<&str>| Request::CheckpointPrune {
            agent: agent.map(str::to_owned),
            older_than_secs: 0,
        };
        // Everyone involved is live: nothing goes.
        assert_eq!(
            daemon.handle(prune(None)).await,
            Response::Pruned { removed: 0 }
        );
        let original = daemon.resolve("original").unwrap();
        daemon.mark_exited(&original, AgentStatus::Exited { code: Some(0) });
        // The plain checkpoint's author is gone; the handoff is still
        // addressed to a live replacement, so only the plain one goes.
        assert_eq!(
            daemon.handle(prune(None)).await,
            Response::Pruned { removed: 1 }
        );
        let Response::Checkpoints { checkpoints } =
            daemon.handle(Request::Checkpoints { agent: None }).await
        else {
            panic!()
        };
        assert_eq!(
            checkpoints
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            [bundle.id.as_str()]
        );
        assert!(!checkpoints.iter().any(|c| c.id == checkpoint.id));
        let replacement = daemon.resolve("replacement").unwrap();
        daemon.mark_exited(&replacement, AgentStatus::Exited { code: Some(0) });
        assert_eq!(
            daemon.handle(prune(Some("original"))).await,
            Response::Pruned { removed: 1 }
        );
        assert!(matches!(
            daemon.handle(Request::Handoffs { agent: None }).await,
            Response::Handoffs { bundles } if bundles.is_empty()
        ));
        let kinds: Vec<usize> = daemon
            .recent_events(50)
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::CheckpointsPruned { checkpoints } => Some(checkpoints.len()),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, [1, 1]);

        // A deletion whose announcement cannot be written is no deletion:
        // the rows survive the failed transaction and the restart.
        let Response::Checkpoint { checkpoint: kept } = daemon
            .handle(Request::Checkpoint {
                agent: "other".into(),
                key: "step3".into(),
                task: "later".into(),
                assumptions: vec![],
                next_steps: vec![],
                release_leases: false,
                links: Vec::new(),
            })
            .await
        else {
            panic!()
        };
        let other = daemon.resolve("other").unwrap();
        daemon.mark_exited(&other, AgentStatus::Exited { code: Some(0) });
        lock(&daemon.state)
            .store
            .reject_event_for_test("checkpoints_pruned");
        assert!(matches!(
            daemon.handle(prune(None)).await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        drop(daemon);
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        let Response::Checkpoints { checkpoints } =
            daemon.handle(Request::Checkpoints { agent: None }).await
        else {
            panic!()
        };
        assert_eq!(
            checkpoints
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            [kept.id.as_str()]
        );
        assert!(
            !daemon
                .recent_events(50)
                .iter()
                .any(|e| matches!(&e.kind, EventKind::CheckpointsPruned { checkpoints } if checkpoints.contains(&kept.id)))
        );
    }

    #[tokio::test]
    async fn validation_binds_success_to_unchanged_content_and_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        let command = |text: &str| vec!["sh".into(), "-c".into(), text.into()];
        assert!(matches!(
            daemon
                .validate("original", command("test -f file"), 5)
                .await,
            Response::Validation { passed: true, .. }
        ));
        assert!(
            matches!(daemon.validate("original", command("printf changed > file"), 5).await, Response::Validation { passed: false, validation } if Some(&validation.before) != validation.after.as_ref())
        );
        assert!(
            matches!(daemon.validate("original", command("sleep 10"), 1).await, Response::Validation { passed: false, validation } if validation.timed_out)
        );
        assert!(
            matches!(daemon.validations("original"), Response::Validations { validations } if validations.len() == 3)
        );
    }
    #[tokio::test]
    async fn failed_checkpoint_event_rolls_back_checkpoint_and_preserves_leases() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        daemon
            .handle(Request::Claim {
                agent: "original".into(),
                resource: "task:atomic".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await;
        let next = lock(&daemon.state).next_seq;
        lock(&daemon.state).next_seq = next - 1; // Force a unique-index failure at event insertion.
        let mut events = daemon.subscribe_events();
        let result = daemon
            .checkpoint(
                "original",
                CheckpointArgs {
                    key: "rollback".into(),
                    task: "task".into(),
                    assumptions: vec![],
                    next_steps: vec![],
                    links: vec![],
                    release: true,
                },
            )
            .await;
        assert!(matches!(
            result,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert!(
            events.try_recv().is_err(),
            "a failed checkpoint publishes nothing"
        );
        let state = lock(&daemon.state);
        let owner = state.registry.resolve("original").unwrap();
        assert!(
            state
                .store
                .document::<Checkpoint>("checkpoint", &format!("{owner}:rollback"))
                .unwrap()
                .is_none()
        );
        assert_eq!(state.leases.by_holder(&owner).len(), 1);
        assert!(state.write_failure().is_some());
    }

    #[tokio::test]
    async fn failed_acceptance_event_rolls_back_recipient_and_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        let Response::Checkpoint { checkpoint } = daemon
            .checkpoint(
                "original",
                CheckpointArgs {
                    key: "accept-rollback".into(),
                    task: "task".into(),
                    assumptions: vec![],
                    next_steps: vec![],
                    links: vec![],
                    release: false,
                },
            )
            .await
        else {
            panic!()
        };
        let next = lock(&daemon.state).next_seq;
        lock(&daemon.state).next_seq = next - 1;
        let mut events = daemon.subscribe_events();
        assert!(matches!(
            daemon.resume("replacement", &checkpoint.id, true).await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert!(
            events.try_recv().is_err(),
            "a failed acceptance publishes nothing"
        );
        let state = lock(&daemon.state);
        assert!(
            state
                .store
                .document::<Checkpoint>("checkpoint", &checkpoint.id)
                .unwrap()
                .unwrap()
                .accepted_by
                .is_none()
        );
        let recipient = state.registry.resolve("replacement").unwrap();
        assert!(
            state
                .store
                .document::<Vec<ReadMark>>("reads", recipient.as_str())
                .unwrap()
                .is_none()
        );
        assert!(state.write_failure().is_some());
    }

    #[tokio::test]
    async fn failed_validation_event_does_not_store_or_publish_passing_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        lock(&daemon.state)
            .store
            .reject_validation_finish_for_test();
        let mut events = daemon.subscribe_events();
        assert!(matches!(
            daemon.validate("original", vec!["true".into()], 5).await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert!(matches!(
            events.try_recv().unwrap().kind,
            EventKind::ValidationStarted { .. }
        ));
        assert!(
            events.try_recv().is_err(),
            "no finished event was published"
        );
        drop(daemon);
        let daemon =
            Arc::new(Daemon::open(tmp.path().join("state"), tmp.path().join("sock")).unwrap());
        let Response::Validations { validations } = daemon.validations("original") else {
            panic!("validation history unavailable");
        };
        assert_eq!(
            validations.len(),
            1,
            "the initial incomplete record survives"
        );
        assert!(!validations[0].passed());
        assert!(validations[0].exit_code.is_none());
    }

    #[tokio::test]
    async fn failed_validation_start_event_prevents_command_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, root) = fixture(&tmp).await;
        lock(&daemon.state).next_seq -= 1;
        let before = std::fs::read(root.join("file")).unwrap();
        assert!(matches!(
            daemon
                .validate(
                    "original",
                    vec!["sh".into(), "-c".into(), "printf changed > file".into()],
                    5
                )
                .await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert_eq!(std::fs::read(root.join("file")).unwrap(), before);
        assert!(
            lock(&daemon.state)
                .store
                .documents::<Validation>("validation", None)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn checkpoint_is_journalled_before_releasing_leases() {
        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _) = fixture(&tmp).await;
        daemon
            .handle(Request::Claim {
                agent: "original".into(),
                resource: "task:parse".into(),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await;
        assert!(matches!(
            daemon
                .checkpoint(
                    "original",
                    CheckpointArgs {
                        key: "barrier".into(),
                        task: "task".into(),
                        assumptions: vec![],
                        next_steps: vec![],
                        links: vec![],
                        release: true,
                    },
                )
                .await,
            Response::Checkpoint { .. }
        ));
        let events = daemon.recent_events(100);
        let saved = events
            .iter()
            .position(|e| matches!(e.kind, EventKind::CheckpointSaved { .. }))
            .unwrap();
        let released = events
            .iter()
            .position(|e| matches!(e.kind, EventKind::LeaseReleased { .. }))
            .unwrap();
        assert!(saved < released);
        assert!(events[saved].seq < events[released].seq);
    }
}
