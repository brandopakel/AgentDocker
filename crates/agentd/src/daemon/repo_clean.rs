//! Daemon-fenced repository footprint cleanup (`Request::RepoClean`).
//!
//! Coordinates with in-flight worktree creation (`State::creating_worktrees`),
//! live/restarting agents, leases, committing checkouts, `State::removing`,
//! live container transports, and the per-repository advisory ledger lock so
//! cleaning a repository never races a worktree creation or a live session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use agentdocker_host::repo::{self, CleanMode};

use super::*;

/// Maximum time `RepoClean` waits for already-in-flight worktree creations on
/// the same repository to finish before refusing with `ErrorCode::Conflict`.
const REPO_CLEAN_WAIT: StdDuration = StdDuration::from_secs(10);

/// Holds `common_git` in `State::cleaning_repos` for the duration of an apply
/// clean, refusing concurrent `worktree_create`, `isolate`, `witness_worktree`,
/// and second `RepoClean` calls on the same repository.
///
/// Dropping takes `daemon.state`, so never drop while holding a `State` guard.
struct CleaningRepo<'a> {
    daemon: &'a Daemon,
    common_git: PathBuf,
}

impl<'a> CleaningRepo<'a> {
    fn enter(daemon: &'a Daemon, common_git: PathBuf) -> Result<Self, Box<Response>> {
        let common_git = project::canonical(&common_git);
        let mut state = lock(&daemon.state);
        if !state.cleaning_repos.insert(common_git.clone()) {
            return Err(Box::new(Response::error(
                ErrorCode::Conflict,
                "another `agentdocker repo clean` is already running on this repository",
            )));
        }
        Ok(Self { daemon, common_git })
    }
}

impl Drop for CleaningRepo<'_> {
    fn drop(&mut self) {
        lock(&self.daemon.state)
            .cleaning_repos
            .remove(&self.common_git);
    }
}

/// Reserves a batch of idle live worktrees in `State::removing` while
/// `RepoClean` runs git removals off the state lock.
///
/// Dropping takes `daemon.state`, so never drop while holding a `State` guard.
struct RemovingBatch<'a> {
    daemon: &'a Daemon,
    paths: Vec<PathBuf>,
}

impl Drop for RemovingBatch<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.daemon.state);
        for path in &self.paths {
            state.removing.remove(path);
        }
    }
}

fn agent_uses_worktree(record: &AgentRecord, worktree: &Path) -> bool {
    if let Some(proj) = &record.project
        && project::canonical(proj.dir()).starts_with(worktree)
    {
        return true;
    }
    if let Some(wd) = &record.spec.workdir
        && project::canonical(wd).starts_with(worktree)
    {
        return true;
    }
    false
}

fn agent_belongs_to_project(record: &AgentRecord, project_root: &Path) -> bool {
    if let Some(proj) = &record.project
        && project::canonical(&proj.root) == project_root
    {
        return true;
    }
    if let Some(wd) = &record.spec.workdir
        && project::canonical(wd).starts_with(project_root)
    {
        return true;
    }
    false
}

impl State {
    /// Inspect busy state for `candidates` in `project_root`. When `reserve` is
    /// true, every idle candidate is inserted into `self.removing` in the same
    /// lock hold, returning the reserved paths.
    fn inspect_and_reserve_clean_candidates(
        &mut self,
        project_root: &Path,
        candidates: &[(PathBuf, Option<String>)],
        reserve: bool,
    ) -> (HashMap<PathBuf, String>, Vec<PathBuf>, bool) {
        self.expire_leases();
        let mut busy = HashMap::new();
        let mut reserved = Vec::new();

        for (wt, branch) in candidates {
            if self.removing.contains_key(wt) {
                busy.insert(wt.clone(), "already being removed".to_owned());
                continue;
            }
            if self.committing.contains(wt) {
                busy.insert(
                    wt.clone(),
                    "daemon is currently committing in this worktree".to_owned(),
                );
                continue;
            }
            if let Some(record) = self.registry.all().find(|record| {
                (record.status.is_live() || self.pending_restarts.contains_key(&record.id))
                    && agent_uses_worktree(record, wt)
            }) {
                let how = if record.status.is_live() {
                    "working"
                } else {
                    "about to be restarted"
                };
                busy.insert(
                    wt.clone(),
                    format!(
                        "{} ({}) is {how} in this worktree",
                        record.spec.name,
                        record.id.short()
                    ),
                );
                continue;
            }
            let path_key = ResourceKey::new(format!("path:{}", wt.display()));
            let branch_key = branch
                .as_ref()
                .map(|b| ResourceKey::new(format!("branch:{b}")));
            let held = self
                .leases
                .holders_of(&path_key)
                .into_iter()
                .next()
                .or_else(|| {
                    branch_key
                        .as_ref()
                        .and_then(|k| self.leases.holders_of(k).into_iter().next())
                });
            if let Some(lease) = held {
                let holder = self
                    .registry
                    .get(&lease.holder)
                    .map(|r| r.spec.name.clone())
                    .unwrap_or_else(|| lease.holder.short().to_owned());
                busy.insert(
                    wt.clone(),
                    format!("{holder} holds lease {}", lease.resource),
                );
                continue;
            }
            if reserve {
                self.removing.insert(wt.clone(), branch.clone());
                reserved.push(wt.clone());
            }
        }

        let mut container_transport_live = false;
        let project_agents: Vec<AgentId> = self
            .registry
            .all()
            .filter(|r| agent_belongs_to_project(r, project_root))
            .map(|r| r.id.clone())
            .collect();
        for id in &project_agents {
            if self.container_busy.contains(id)
                || self
                    .transports
                    .get_mut(id)
                    .is_some_and(transport::Transport::alive)
            {
                container_transport_live = true;
                break;
            }
        }

        (busy, reserved, container_transport_live)
    }
}

impl Daemon {
    fn repo_clean_wait_duration(&self) -> StdDuration {
        #[cfg(test)]
        if let Some(limit) = *lock(&self.repo_clean_wait_limit) {
            return limit;
        }
        REPO_CLEAN_WAIT
    }

    pub(super) async fn repo_clean(
        &self,
        from: &str,
        path: PathBuf,
        preview: bool,
        plan_id: Option<String>,
    ) -> Response {
        // Person-only check: agents may never clean a repository.
        let actor = {
            let mut state = lock(&self.state);
            match state.actor(from) {
                Ok(actor) => actor,
                Err(response) => return *response,
            }
        };
        if !actor.human {
            return Response::error(
                ErrorCode::Forbidden,
                "only the person may clean a repository",
            );
        }

        let (project_root, common_git) =
            match tokio::task::spawn_blocking(move || repo::resolve_repo(&path)).await {
                Ok(Ok(pair)) => pair,
                Ok(Err(why)) => return Response::invalid(why),
                Err(e) => return Response::internal(e),
            };

        if preview {
            let extra_witnessed = {
                let mut state = lock(&self.state);
                match state.store_read("witnessed worktrees", |store| {
                    store.witnessed_worktree_paths()
                }) {
                    Some(paths) => paths,
                    None => {
                        return state.storage_failure().unwrap_or_else(|| {
                            Response::error(
                                ErrorCode::StorageUnavailable,
                                "witnessed worktrees could not be read",
                            )
                        });
                    }
                }
            };
            let home_for_cand = self.home.clone();
            let pr_for_cand = project_root.clone();
            let cg_for_cand = common_git.clone();
            let ew_for_cand = extra_witnessed.clone();
            let candidates = match tokio::task::spawn_blocking(move || {
                repo::candidate_live_worktrees(
                    &home_for_cand,
                    &pr_for_cand,
                    &cg_for_cand,
                    &ew_for_cand,
                )
            })
            .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(why)) => return Response::error(ErrorCode::Invalid, why),
                Err(e) => return Response::internal(e),
            };

            let (busy_worktrees, _, container_transport_live) = {
                let mut state = lock(&self.state);
                state.inspect_and_reserve_clean_candidates(&project_root, &candidates, false)
            };

            let home = self.home.clone();
            let result = tokio::task::spawn_blocking(move || {
                repo::execute_clean(
                    &home,
                    &project_root,
                    &common_git,
                    CleanMode::Online {
                        busy_worktrees,
                        extra_witnessed,
                        container_transport_live,
                    },
                    true,
                    plan_id,
                    None,
                )
            })
            .await;

            return match result {
                Ok(Ok(execution)) => Response::RepoClean {
                    report: execution.receipt.report(),
                },
                Ok(Err(why)) => Response::error(ErrorCode::Conflict, why),
                Err(e) => Response::internal(e),
            };
        }

        // Apply path: enter the single-mutex repo clean fence first so new
        // worktree creations on this repository are refused immediately.
        let _cleaning = match CleaningRepo::enter(self, common_git.clone()) {
            Ok(guard) => guard,
            Err(response) => return *response,
        };

        // Drain already-in-flight worktree creations on this repository with a
        // bounded timeout, registering Notify interest before reading state.
        let deadline = tokio::time::Instant::now() + self.repo_clean_wait_duration();
        loop {
            let notified = self.repo_clean_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let in_flight = {
                let state = lock(&self.state);
                state
                    .creating_worktrees
                    .get(&common_git)
                    .copied()
                    .unwrap_or(0)
            };
            if in_flight == 0 {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Response::error(
                    ErrorCode::Conflict,
                    "worktree creation in this repository did not finish in time; try `agentdocker repo clean` again",
                );
            }
        }

        #[cfg(test)]
        {
            let hold = lock(&self.repo_clean_hold).take();
            if let Some(hold) = hold {
                hold.wait().await;
                hold.wait().await;
            }
        }

        // Acquire the advisory ledger lock off the state lock so we also
        // serialize cleanly against any concurrent offline inspection/clean.
        let home_for_lock = self.home.clone();
        let cg_for_lock = common_git.clone();
        let ledger_lock = match tokio::task::spawn_blocking(move || {
            repo::acquire_lock(&home_for_lock, &cg_for_lock, repo::LEDGER_LOCK_WAIT)
        })
        .await
        {
            Ok(Ok(lock)) => Arc::new(lock),
            Ok(Err(why)) => return Response::error(ErrorCode::Conflict, why),
            Err(e) => return Response::internal(e),
        };

        let extra_witnessed = {
            let mut state = lock(&self.state);
            match state.store_read("witnessed worktrees", |store| {
                store.witnessed_worktree_paths()
            }) {
                Some(paths) => paths,
                None => {
                    return state.storage_failure().unwrap_or_else(|| {
                        Response::error(
                            ErrorCode::StorageUnavailable,
                            "witnessed worktrees could not be read",
                        )
                    });
                }
            }
        };

        let home_for_cand = self.home.clone();
        let pr_for_cand = project_root.clone();
        let cg_for_cand = common_git.clone();
        let ew_for_cand = extra_witnessed.clone();
        let candidates = match tokio::task::spawn_blocking(move || {
            repo::candidate_live_worktrees(&home_for_cand, &pr_for_cand, &cg_for_cand, &ew_for_cand)
        })
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(why)) => return Response::error(ErrorCode::Invalid, why),
            Err(e) => return Response::internal(e),
        };

        let (busy_worktrees, removing_batch, container_transport_live) = {
            let mut state = lock(&self.state);
            let (busy, reserved, transport_live) =
                state.inspect_and_reserve_clean_candidates(&project_root, &candidates, true);
            (
                busy,
                RemovingBatch {
                    daemon: self,
                    paths: reserved,
                },
                transport_live,
            )
        };

        let home = self.home.clone();
        let pr_for_clean = project_root.clone();
        let cg_for_clean = common_git.clone();
        let lock_for_clean = ledger_lock.clone();
        let execution = match tokio::task::spawn_blocking(move || {
            repo::execute_clean(
                &home,
                &pr_for_clean,
                &cg_for_clean,
                CleanMode::Online {
                    busy_worktrees,
                    extra_witnessed,
                    container_transport_live,
                },
                false,
                plan_id,
                Some(&lock_for_clean),
            )
        })
        .await
        {
            Ok(Ok(exec)) => exec,
            Ok(Err(why)) => {
                drop(removing_batch);
                return Response::error(ErrorCode::Conflict, why);
            }
            Err(e) => {
                drop(removing_batch);
                return Response::internal(e);
            }
        };

        // Release `State::removing` reservations before taking the state lock
        // for the final SQLite transaction.
        drop(removing_batch);

        let report = execution.receipt.report();
        let mut worktrees_removed = execution.receipt.removed.worktrees.clone();
        worktrees_removed.extend(execution.receipt.removed.pruned_worktrees.iter().cloned());
        let event = Event::new(
            EventKind::RepoCleaned {
                by: AgentId::from(actor.id.as_str()),
                project_root: execution.receipt.project_root.clone(),
                common_git: execution.receipt.common_git.clone(),
                receipt_id: execution.receipt.id.clone(),
                worktrees_removed,
                branches_deleted: execution.receipt.removed.branches.clone(),
                exclude_cleaned: !execution.receipt.removed.exclude_rules.is_empty()
                    || execution.receipt.removed.exclude_comment
                    || execution.receipt.removed.exclude_deleted,
                hook_cleaned: execution.receipt.removed.hook_removed
                    || execution.receipt.removed.hook_restored_from_chained
                    || execution.receipt.removed.hook_lock_removed
                    || !execution.receipt.removed.hook_temps.is_empty(),
                probes_removed: execution.receipt.removed.probes.len(),
                kept: execution.receipt.kept.clone(),
            },
            Utc::now(),
        );
        let write_failure = {
            let mut state = lock(&self.state);
            for wt in &execution.cleaned_worktree_paths {
                state.worktree_creators.remove(wt);
            }
            let _ = state.transition(
                "repo cleaned",
                event,
                |store, event| store.repo_cleaned(&execution.cleaned_worktree_paths, event),
                |_| {},
            );
            state.write_failure()
        };
        if let Some(err) = write_failure {
            return err;
        }
        Response::RepoClean { report }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::HUMAN;
    use agentdocker_core::repo::{WITNESS_HOOK_CHAINED, WITNESS_HOOK_LOCK, WITNESS_HOOK_MARK};
    use std::collections::BTreeMap;

    async fn git_ok(dir: &Path, args: &[&str]) -> String {
        let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let dir = dir.to_path_buf();
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(&owned)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", null_cfg)
                .env("GIT_CONFIG_SYSTEM", null_cfg)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    async fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q", "-b", "main"]).await;
        git_ok(dir, &["config", "user.email", "test@example.invalid"]).await;
        git_ok(dir, &["config", "user.name", "Tester"]).await;
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git_ok(dir, &["add", "README.md"]).await;
        // Detached maintenance can remove objects/maintenance.lock while
        // the first snapshot walks .git, even after the commit has returned.
        git_ok(
            dir,
            &["-c", "maintenance.auto=false", "commit", "-qm", "initial"],
        )
        .await;
    }

    /// Snapshot of a tree: relative path -> (kind, mode, bytes or symlink target).
    /// For `.git/index`, compares `git ls-files --stage` instead of raw binary
    /// stat-cache bytes so mtime/stat-cache differences do not cause false diffs.
    #[derive(Debug, PartialEq, Eq)]
    enum EntryKind {
        Dir,
        File(Vec<u8>),
        Symlink(PathBuf),
    }

    fn snapshot_tree(root: &Path, skip_index: bool) -> BTreeMap<PathBuf, (u32, EntryKind)> {
        fn walk(
            base: &Path,
            dir: &Path,
            skip_index: bool,
            out: &mut BTreeMap<PathBuf, (u32, EntryKind)>,
        ) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for path in entries {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                if skip_index && rel == Path::new("index") {
                    continue;
                }
                let meta = std::fs::symlink_metadata(&path).unwrap();
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = 0u32;
                if meta.file_type().is_symlink() {
                    out.insert(
                        rel,
                        (mode, EntryKind::Symlink(std::fs::read_link(&path).unwrap())),
                    );
                } else if meta.is_dir() {
                    out.insert(rel, (mode, EntryKind::Dir));
                    walk(base, &path, skip_index, out);
                } else {
                    out.insert(rel, (mode, EntryKind::File(std::fs::read(&path).unwrap())));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, skip_index, &mut out);
        out
    }

    fn daemon_with_fake_cli(tmp: &Path) -> Arc<Daemon> {
        let daemon = Arc::new(Daemon::open(tmp.join("state"), tmp.join("agentd.sock")).unwrap());
        let cli = tmp.join("agentdocker-fake");
        std::fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        *lock(&daemon.witness_cli) = Some(cli);
        daemon
    }

    async fn register_worker(daemon: &Arc<Daemon>, name: &str, workdir: &Path) -> AgentId {
        match daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: name.into(),
                    workdir: Some(workdir.to_path_buf()),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await
        {
            Response::Agent { agent } => agent.id,
            other => panic!("register failed: {other:?}"),
        }
    }

    /// Real-git round trip: fresh repo AND repo with custom post-commit
    /// (including symlink variant) and custom info/exclude without trailing `\n`,
    /// worktree-create, hand-deleted worktree, crash probe -> repo clean
    /// restores `.git` (byte-for-byte + mode, `.git/index` via `ls-files --stage`)
    /// and the working tree identically.
    #[tokio::test]
    async fn real_git_round_trip_restores_git_and_working_tree_byte_for_byte() {
        for variant in ["fresh", "custom_file_hook", "custom_symlink_hook"] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            init_repo(&repo).await;
            let common = repo.join(".git");

            // Remove default sample hooks so our snapshot compares exact state.
            if variant == "fresh" {
                let _ = std::fs::remove_dir_all(common.join("hooks"));
                let _ = std::fs::remove_dir_all(common.join("info"));
            } else {
                // Custom info/exclude WITHOUT a trailing newline.
                std::fs::create_dir_all(common.join("info")).unwrap();
                std::fs::write(common.join("info/exclude"), "*.scratch").unwrap();
                std::fs::create_dir_all(common.join("hooks")).unwrap();
                if variant == "custom_file_hook" {
                    let hook = common.join("hooks/post-commit");
                    std::fs::write(&hook, "#!/bin/sh\necho custom-hook\n").unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o751))
                            .unwrap();
                    }
                } else {
                    #[cfg(unix)]
                    {
                        let target = tmp.path().join("external-hook.sh");
                        std::fs::write(&target, "#!/bin/sh\necho symlinked\n").unwrap();
                        std::os::unix::fs::symlink(&target, common.join("hooks/post-commit"))
                            .unwrap();
                    }
                }
            }

            let git_before = snapshot_tree(&common, true);
            let index_before = git_ok(&repo, &["ls-files", "--stage"]).await;

            let daemon = daemon_with_fake_cli(tmp.path());
            let worker = register_worker(&daemon, "worker", &repo).await;

            // Create two worktrees: one kept clean, one hand-deleted (dangling).
            let wt1 = match daemon
                .handle(Request::WorktreeCreate {
                    agent: worker.to_string(),
                    path: None,
                    branch: "agent/one".into(),
                    from: None,
                    seed_build: Vec::new(),
                })
                .await
            {
                Response::Worktree { path, .. } => path,
                other => panic!("worktree_create 1 failed: {other:?}"),
            };
            let wt2 = match daemon
                .handle(Request::WorktreeCreate {
                    agent: worker.to_string(),
                    path: None,
                    branch: "agent/two".into(),
                    from: None,
                    seed_build: Vec::new(),
                })
                .await
            {
                Response::Worktree { path, .. } => path,
                other => panic!("worktree_create 2 failed: {other:?}"),
            };

            // Hand-delete wt2 so it becomes dangling before clean.
            std::fs::remove_dir_all(&wt2).unwrap();
            // Drop a crash probe in the repo root.
            std::fs::write(repo.join(".agentdocker-mount-crash"), b"probe").unwrap();

            assert!(wt1.exists());
            assert!(common.join("hooks/post-commit").exists());

            // Run daemon-fenced RepoClean as the person.
            let report = match daemon
                .handle(Request::RepoClean {
                    from: HUMAN.into(),
                    path: repo.clone(),
                    preview: false,
                    plan_id: None,
                })
                .await
            {
                Response::RepoClean { report } => report,
                other => panic!("repo_clean failed ({variant}): {other:?}"),
            };

            assert!(
                report.kept.is_empty(),
                "{variant}: unexpected kept: {:?}",
                report.kept
            );
            assert_eq!(report.removed.worktrees.len(), 1, "{variant}");
            assert_eq!(report.removed.pruned_worktrees.len(), 1, "{variant}");
            assert_eq!(report.removed.branches.len(), 2, "{variant}");
            assert_eq!(report.removed.probes.len(), 1, "{variant}");
            assert!(report.removed.hook_removed, "{variant}");
            assert!(!repo.join(".agentdocker").exists(), "{variant}");

            let git_after = snapshot_tree(&common, true);
            let index_after = git_ok(&repo, &["ls-files", "--stage"]).await;
            assert_eq!(index_after, index_before, "{variant}: index differs");
            // Remove git's own packed-refs/logs/refs/heads/agent/* only if git created reflogs;
            // compare exact entries excluding `.git/logs` (git appends branch create/delete reflogs).
            let strip_reflogs = |map: BTreeMap<PathBuf, (u32, EntryKind)>| {
                map.into_iter()
                    .filter(|(k, _)| !k.starts_with("logs"))
                    .collect::<BTreeMap<_, _>>()
            };
            assert_eq!(
                strip_reflogs(git_after),
                strip_reflogs(git_before),
                "{variant}: .git differs after clean"
            );

            // Witnessed worktrees were deleted from SQLite and RepoCleaned event emitted.
            let remaining_witnessed = lock(&daemon.state)
                .store
                .witnessed_worktree_paths()
                .unwrap();
            assert!(
                remaining_witnessed.is_empty(),
                "{variant}: witnessed rows left"
            );
            assert!(
                daemon
                    .recent_events(10)
                    .iter()
                    .any(|e| matches!(&e.kind, EventKind::RepoCleaned { receipt_id, .. } if receipt_id == &report.id)),
                "{variant}: RepoCleaned event missing"
            );
        }
    }

    /// Pre-AD-162 unrecorded repository (no ledger file, older hook script body
    /// carrying HOOK_MARK): still recognized and cleaned; ambiguous newline in
    /// info/exclude is kept and noted in `kept`.
    #[tokio::test]
    async fn unrecorded_pre_ad162_repo_is_recognized_and_cleaned() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let common = repo.join(".git");

        let wt = repo.join(".agentdocker/worktrees/legacy");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "agent/legacy",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        )
        .await;
        std::fs::write(
            common.join("info/exclude"),
            "*.tmp\n# Checkouts AgentDocker makes for this project's agents.\n/.agentdocker/worktrees/\n",
        )
        .unwrap();
        // Older script body (differs from current hook_script, still carries HOOK_MARK).
        let hooks = common.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(
            hooks.join("post-commit"),
            format!("#!/bin/sh\n{WITNESS_HOOK_MARK}\n# older version\nexit 0\n"),
        )
        .unwrap();
        std::fs::write(hooks.join(WITNESS_HOOK_LOCK), b"").unwrap();
        // Put a witness file inside the worktree's admin dir.
        let wt_git = git_ok(&wt, &["rev-parse", "--absolute-git-dir"]).await;
        std::fs::write(
            Path::new(&wt_git).join(agentdocker_core::gate::WITNESS_FILE),
            b"{}",
        )
        .unwrap();

        let daemon = daemon_with_fake_cli(tmp.path());
        // Verify NO ledger file exists.
        assert!(repo::read_ledger(&daemon.home, &common).unwrap().is_none());

        let report = match daemon
            .handle(Request::RepoClean {
                from: HUMAN.into(),
                path: repo.clone(),
                preview: false,
                plan_id: None,
            })
            .await
        {
            Response::RepoClean { report } => report,
            other => panic!("unrecorded clean failed: {other:?}"),
        };

        assert_eq!(report.removed.worktrees.len(), 1);
        assert!(report.removed.hook_removed);
        assert!(!hooks.join("post-commit").exists());
        assert!(!hooks.join(WITNESS_HOOK_LOCK).exists());
        assert!(!repo.join(".agentdocker").exists());
        assert_eq!(
            std::fs::read_to_string(common.join("info/exclude")).unwrap(),
            "*.tmp\n"
        );
        assert!(
            report.kept.iter().any(|k| k.contains("trailing newline")),
            "expected ambiguous newline note in kept: {:?}",
            report.kept
        );
    }

    /// Dirty worktree stays -> `.agentdocker/worktrees/`, its `info/exclude`
    /// rule, and the shared `post-commit` witness hook ALL stay.
    #[tokio::test]
    async fn dirty_worktree_keeps_folder_exclude_and_witness_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let common = repo.join(".git");
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        let wt = match daemon
            .handle(Request::WorktreeCreate {
                agent: worker.to_string(),
                path: None,
                branch: "agent/dirty".into(),
                from: None,
                seed_build: Vec::new(),
            })
            .await
        {
            Response::Worktree { path, .. } => path,
            other => panic!("{other:?}"),
        };
        std::fs::write(wt.join("untracked.txt"), "keep me\n").unwrap();

        let report = match daemon
            .handle(Request::RepoClean {
                from: HUMAN.into(),
                path: repo.clone(),
                preview: false,
                plan_id: None,
            })
            .await
        {
            Response::RepoClean { report } => report,
            other => panic!("{other:?}"),
        };

        assert!(wt.exists(), "dirty worktree must stay");
        assert!(repo.join(".agentdocker/worktrees").exists());
        assert!(
            std::fs::read_to_string(common.join("info/exclude"))
                .unwrap()
                .contains("/.agentdocker/worktrees/"),
            "exclude rule must stay while folder still exists"
        );
        assert!(
            common.join("hooks/post-commit").exists(),
            "witness hook must stay while witnessed worktree still exists"
        );
        assert!(!report.removed.hook_removed);
        assert!(
            report
                .kept
                .iter()
                .any(|k| k.contains("uncommitted or untracked"))
                && report.kept.iter().any(|k| k.contains("info/exclude"))
                && report.kept.iter().any(|k| k.contains("witness hook")),
            "expected worktree, exclude, and hook kept reasons: {:?}",
            report.kept
        );
    }

    /// Clean worktree with an unmerged commit: worktree goes, unmerged branch
    /// stays and is reported in `kept`.
    #[tokio::test]
    async fn unmerged_branch_stays_while_clean_worktree_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        let wt = match daemon
            .handle(Request::WorktreeCreate {
                agent: worker.to_string(),
                path: None,
                branch: "agent/unmerged".into(),
                from: None,
                seed_build: Vec::new(),
            })
            .await
        {
            Response::Worktree { path, .. } => path,
            other => panic!("{other:?}"),
        };
        std::fs::write(wt.join("feature.txt"), "work\n").unwrap();
        git_ok(&wt, &["add", "feature.txt"]).await;
        git_ok(&wt, &["commit", "-qm", "unmerged work"]).await;

        let report = match daemon
            .handle(Request::RepoClean {
                from: HUMAN.into(),
                path: repo.clone(),
                preview: false,
                plan_id: None,
            })
            .await
        {
            Response::RepoClean { report } => report,
            other => panic!("{other:?}"),
        };

        assert!(!wt.exists(), "clean worktree should be removed");
        assert!(report.removed.branches.is_empty());
        assert!(
            report.kept.iter().any(|k| k.contains("agent/unmerged")),
            "unmerged branch must be reported in kept: {:?}",
            report.kept
        );
        let branches = git_ok(&repo, &["branch", "--list", "agent/unmerged"]).await;
        assert!(
            branches.contains("agent/unmerged"),
            "unmerged branch must still exist in git"
        );
    }

    /// Agent caller is refused `ErrorCode::Forbidden` on RepoClean.
    #[tokio::test]
    async fn agent_caller_is_refused_repo_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        let resp = daemon
            .handle(Request::RepoClean {
                from: worker.to_string(),
                path: repo,
                preview: false,
                plan_id: None,
            })
            .await;
        assert!(matches!(
            resp,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
    }

    /// Mid-clean `worktree-create` fence: while `RepoClean` holds `cleaning_repos`,
    /// a concurrent `worktree-create` is refused `Conflict` and leaves neither an
    /// `info/exclude` line nor a `post-commit` hook.
    #[tokio::test]
    async fn concurrent_worktree_create_during_repo_clean_is_refused_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let common = repo.join(".git");
        let _ = std::fs::remove_dir_all(common.join("hooks"));
        let _ = std::fs::remove_dir_all(common.join("info"));

        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        *lock(&daemon.repo_clean_hold) = Some(barrier.clone());

        let d1 = daemon.clone();
        let r1 = repo.clone();
        let clean_task = tokio::spawn(async move {
            d1.handle(Request::RepoClean {
                from: HUMAN.into(),
                path: r1,
                preview: false,
                plan_id: None,
            })
            .await
        });

        // Wait until RepoClean has entered `cleaning_repos`.
        barrier.wait().await;

        let create_resp = daemon
            .handle(Request::WorktreeCreate {
                agent: worker.to_string(),
                path: None,
                branch: "agent/racer".into(),
                from: None,
                seed_build: Vec::new(),
            })
            .await;
        assert!(
            matches!(
                create_resp,
                Response::Error {
                    code: ErrorCode::Conflict,
                    ..
                }
            ),
            "expected Conflict, got {create_resp:?}"
        );
        assert!(!common.join("info/exclude").exists());
        assert!(!common.join("hooks/post-commit").exists());
        assert!(!repo.join(".agentdocker").exists());

        // Release RepoClean to finish cleanly.
        barrier.wait().await;
        assert!(matches!(
            clean_task.await.unwrap(),
            Response::RepoClean { .. }
        ));
    }

    /// Bounded wait timeout: if an in-flight `worktree_create` outlives
    /// `RepoClean`'s wait bound, `RepoClean` returns `Conflict` AND clears
    /// `cleaning_repos` so a subsequent clean succeeds.
    #[tokio::test]
    async fn repo_clean_wait_timeout_returns_conflict_and_clears_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        *lock(&daemon.repo_clean_wait_limit) = Some(StdDuration::from_millis(80));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        *lock(&daemon.worktree_create_hold) = Some(barrier.clone());

        let d1 = daemon.clone();
        let w1 = worker.to_string();
        let create_task = tokio::spawn(async move {
            d1.handle(Request::WorktreeCreate {
                agent: w1,
                path: None,
                branch: "agent/slow".into(),
                from: None,
                seed_build: Vec::new(),
            })
            .await
        });

        // Wait until `worktree_create` holds `CreatingWorktree`.
        barrier.wait().await;

        let timed_out = daemon
            .handle(Request::RepoClean {
                from: HUMAN.into(),
                path: repo.clone(),
                preview: false,
                plan_id: None,
            })
            .await;
        assert!(
            matches!(
                timed_out,
                Response::Error {
                    code: ErrorCode::Conflict,
                    ..
                }
            ),
            "expected Conflict on wait timeout, got {timed_out:?}"
        );
        // Fence must have been cleared on timeout.
        assert!(lock(&daemon.state).cleaning_repos.is_empty());

        // Release worktree_create and verify a follow-up RepoClean succeeds.
        barrier.wait().await;
        assert!(matches!(
            create_task.await.unwrap(),
            Response::Worktree { .. }
        ));
        let cleaned = daemon
            .handle(Request::RepoClean {
                from: HUMAN.into(),
                path: repo,
                preview: false,
                plan_id: None,
            })
            .await;
        assert!(matches!(cleaned, Response::RepoClean { .. }), "{cleaned:?}");
    }

    /// Daemon `worktree_create` waits behind an offline clean's ledger lock
    /// instead of racing it and writing files back.
    #[tokio::test]
    async fn daemon_worktree_create_waits_behind_offline_ledger_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        let (_, common) = repo::resolve_repo(&repo).unwrap();
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        // Simulate an offline clean holding `<home>/repos/<sha256>.lock`.
        let offline_lock = repo::acquire_lock(&daemon.home, &common, StdDuration::from_secs(2))
            .expect("offline lock acquired");

        let d1 = daemon.clone();
        let w1 = worker.to_string();
        let started = std::time::Instant::now();
        let create_task = tokio::spawn(async move {
            d1.handle(Request::WorktreeCreate {
                agent: w1,
                path: None,
                branch: "agent/after-offline".into(),
                from: None,
                seed_build: Vec::new(),
            })
            .await
        });

        // Hold lock for 150ms while worktree_create waits behind it; verify no
        // `.agentdocker` dir or hook appears while the offline lock is held.
        tokio::time::sleep(StdDuration::from_millis(150)).await;
        assert!(!repo.join(".agentdocker").exists());
        assert!(!common.join("hooks/post-commit").exists());
        assert!(!create_task.is_finished());

        drop(offline_lock);

        let resp = create_task.await.unwrap();
        assert!(started.elapsed() >= StdDuration::from_millis(140));
        assert!(matches!(resp, Response::Worktree { .. }), "{resp:?}");
        assert!(repo.join(".agentdocker/worktrees").exists());
        assert!(!common.join("hooks").join(WITNESS_HOOK_CHAINED).exists());
    }

    /// Releasing the repository ledger lock and `CreatingWorktree` fence before
    /// `seed_build_dirs` lets a second `worktree_create` on the same repository
    /// proceed while the first is still seeding build directories.
    #[tokio::test]
    async fn concurrent_worktree_create_succeeds_while_another_is_seeding() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo).await;
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(repo.join("target/artifact.bin"), b"ok").unwrap();
        let (_, common) = repo::resolve_repo(&repo).unwrap();
        let daemon = daemon_with_fake_cli(tmp.path());
        let worker = register_worker(&daemon, "worker", &repo).await;

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        *lock(&daemon.seed_build_hold) = Some(barrier.clone());

        let d1 = daemon.clone();
        let w1 = worker.to_string();
        let create1 = tokio::spawn(async move {
            d1.handle(Request::WorktreeCreate {
                agent: w1,
                path: None,
                branch: "agent/first".into(),
                from: None,
                seed_build: vec!["target".into()],
            })
            .await
        });

        // Wait until `create1` has recorded and witnessed its worktree,
        // dropped `ledger_lock` and `CreatingWorktree`, and reached seeding.
        barrier.wait().await;
        assert!(
            lock(&daemon.state).creating_worktrees.is_empty(),
            "CreatingWorktree fence must be released before seed_build_dirs"
        );

        // A second worktree_create on the same repo must succeed immediately
        // instead of waiting on `ledger_lock` and hitting `Conflict`.
        let create2_resp = tokio::time::timeout(
            StdDuration::from_secs(5),
            daemon.handle(Request::WorktreeCreate {
                agent: worker.to_string(),
                path: None,
                branch: "agent/second".into(),
                from: None,
                seed_build: Vec::new(),
            }),
        )
        .await
        .expect("second worktree_create must not block behind first create's seeding");
        assert!(
            matches!(create2_resp, Response::Worktree { .. }),
            "expected second worktree_create to succeed while first seeds, got {create2_resp:?}"
        );

        // Let the first worktree finish seeding.
        barrier.wait().await;
        let create1_resp = create1.await.unwrap();
        let first_path = match create1_resp {
            Response::Worktree { path, seeded, .. } => {
                assert!(
                    seeded.iter().any(|s| s.dir == "target"),
                    "expected target to be seeded, got {seeded:?}"
                );
                path
            }
            other => panic!("expected first worktree_create to succeed, got {other:?}"),
        };
        assert!(first_path.join("target/artifact.bin").exists());

        let ledger = repo::read_ledger(&daemon.home, &common)
            .unwrap()
            .expect("ledger written");
        assert_eq!(ledger.worktrees.len(), 2);
    }
}
