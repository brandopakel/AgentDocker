//! Who made which commits, as the daemon itself made or saw them, kept
//! apart from the journal (which pruning and retention may empty) so that
//! no agent's word is taken on a branch it wrote, wherever its checkout
//! stands later (`code_verdict`).
//!
//! Two witnesses, and nothing reconstructed afterwards: a commit the daemon
//! makes for an agent (`commit`), and a commit made in a worktree the
//! daemon created, reported by the post-commit hook it installed for it.
//! A report carries the worktree's witness token and names HEAD and the
//! full ref HEAD is on, both checked against git; it is recorded as the
//! commit of whichever of the worktree's owners — a live agent holding an
//! exclusive `path:` lease over the whole worktree, else the live agent it
//! was created for — is the session it was sent from. A detached HEAD
//! names no branch and records nothing; a checkout or a fast-forward runs
//! no post-commit hook and records nothing. Commits made any other way
//! (git in a checkout the daemon did not create, a merge commit, which git
//! makes without running post-commit) are not witnessed: only the
//! verdict's current-checkout refusal covers them.
use super::*;
use crate::store::authorship::WitnessedWorktree;
use agentdocker_core::gate::{
    self, AuthorSnapshot, Authorship, Basis, WITNESS_FILE, Witness, WitnessFile,
};
use agentdocker_core::secret::SecretText;
use sha2::{Digest, Sha256};

/// The line that marks a post-commit hook as AgentDocker's.
const HOOK_MARK: &str = "# agentdocker: witness hook";
/// How long the look for a ref's witnessed commits without a receipt may
/// run; past it, how many there are is unknown.
const UNRECEIPTED_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);
/// How many such commits the look counts before it says "at least".
const UNRECEIPTED_LOOK: u64 = 1_000;

/// What a post-commit hook that was already there is renamed to; ours runs
/// it after reporting.
pub(super) const CHAINED: &str = "post-commit.agentdocker-chained";
/// A hook already there is read whole, up to this, to tell whether it is
/// ours; a larger one is left alone.
const HOOK_BYTES: u64 = 1024 * 1024;
/// The file in the hooks folder installers lock in turn, across threads
/// and processes, for the whole look, move and write.
const HOOK_LOCK: &str = "post-commit.agentdocker-lock";
/// How long an installer waits for another to finish with the folder.
const HOOK_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// `text` as one word for `sh`.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The post-commit hook: in a worktree whose own git directory holds a
/// witness file it reports the commit just made, with the `agentdocker`
/// command at `cli` (or on the PATH once that is gone), never starting a
/// daemon and never failing the commit; then, anywhere, it runs the
/// post-commit hook that was there before it, if there was one.
pub(super) fn hook_script(cli: &Path) -> String {
    let cli = cli.to_string_lossy();
    // Git for Windows runs hooks with its own sh, which takes `/`.
    let cli = if cfg!(windows) {
        cli.replace('\\', "/")
    } else {
        cli.into_owned()
    };
    format!(
        "#!/bin/sh\n\
         {HOOK_MARK}\n\
         # AgentDocker installed this. In a worktree it created it reports the\n\
         # commit just made, so the daemon knows which agent made it; then it\n\
         # runs the post-commit hook that was here before it, if there was one.\n\
         witness=\"$(git rev-parse --absolute-git-dir 2>/dev/null)/{WITNESS_FILE}\"\n\
         if [ -f \"$witness\" ]; then\n\
         \tcli={cli}\n\
         \t[ -x \"$cli\" ] || cli=agentdocker\n\
         \tAGENTDOCKER_NO_AUTOSTART=1 \"$cli\" report-commit --witness \"$witness\" </dev/null >/dev/null 2>&1 || :\n\
         fi\n\
         chained=\"${{0%/*}}/{CHAINED}\"\n\
         # Never one of ours under that name: it would run itself for ever.\n\
         if [ -x \"$chained\" ] && ! grep -qF '{HOOK_MARK}' \"$chained\" 2>/dev/null; then\n\
         \texec \"$chained\" \"$@\"\n\
         fi\n\
         exit 0\n",
        cli = sh_quote(&cli),
    )
}

/// Write `text` to `path` as a new executable file, fsynced. The path
/// must name nothing yet: an existing file or symlink there is never
/// opened, let alone followed (`O_EXCL`, and `O_NOFOLLOW` where there is
/// one). What was created is removed again when the write fails.
fn write_executable(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o755).custom_flags(nix::libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    written
}

/// Replace `hook` whole with `text`: written to a new file under a name
/// nobody can have put anything at beforehand, then renamed over it, so a
/// commit running the hook meanwhile reads one or the other. The new file
/// is removed again when anything fails.
fn replace_executable(hooks: &Path, hook: &Path, text: &str) -> std::io::Result<()> {
    let fresh = hooks.join(format!(
        "post-commit.agentdocker-new.{}",
        uuid::Uuid::new_v4().simple()
    ));
    write_executable(&fresh, text)?;
    std::fs::rename(&fresh, hook).inspect_err(|_| {
        let _ = std::fs::remove_file(&fresh);
    })
}

/// Take the hooks folder's installer lock, waiting a while for another
/// installer, in this process or another, to finish.
fn hook_lock(hooks: &Path) -> Result<agentdocker_host::lock::Lock, String> {
    let path = hooks.join(HOOK_LOCK);
    // The lock opens its file by name; a link there would have it create
    // or open a file elsewhere.
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} is not a plain file", path.display()));
    }
    let deadline = std::time::Instant::now() + HOOK_LOCK_WAIT;
    loop {
        match agentdocker_host::lock::try_exclusive(&path) {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                return Err("another installer held the hooks folder too long".to_owned());
            }
            Err(error) => return Err(format!("the hooks folder's lock: {error}")),
        }
    }
}

/// A hook's contents, read through any link: `None` when it is larger than
/// [`HOOK_BYTES`].
fn read_hook(hook: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(hook)?
        .take(HOOK_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= HOOK_BYTES).then_some(bytes))
}

/// What [`install_hook_recorded`] created or found when putting our witness
/// hook in place, for the repository ledger.
#[derive(Clone, Copy, Debug)]
pub(super) struct InstallOutcome {
    pub hooks_dir_made: bool,
    pub chained_existed: bool,
}

/// Put our post-commit hook in `hooks`, under the folder's installer lock
/// so that installers one after another each see what the last one left.
/// A hook there that is ours (it carries [`HOOK_MARK`]) is brought up to
/// date and never chained; any other is kept, moved to [`CHAINED`] by a
/// link that never replaces a file there, and run by ours after it
/// reports. A hook that cannot be read whole, or another hook beside one
/// already chained, is left as it is, and the reason said.
#[cfg(test)]
pub(super) fn install_hook(hooks: &Path, script: &str) -> Result<(), String> {
    install_hook_recorded(hooks, script).map(|_| ())
}

pub(super) fn install_hook_recorded(hooks: &Path, script: &str) -> Result<InstallOutcome, String> {
    use std::io::ErrorKind;
    let failed = |what: &str, error: std::io::Error| format!("{what}: {error}");
    let hooks_dir_made = !hooks.exists();
    std::fs::create_dir_all(hooks).map_err(|e| failed("the hooks folder", e))?;
    let _lock = hook_lock(hooks)?;
    let hook = hooks.join("post-commit");
    let chained = hooks.join(CHAINED);
    let outcome = || InstallOutcome {
        hooks_dir_made,
        chained_existed: std::fs::symlink_metadata(&chained).is_ok(),
    };
    // Twice at most: a hook written meanwhile by something that takes no
    // lock is looked at again rather than written over.
    for _ in 0..2 {
        match std::fs::symlink_metadata(&hook) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match write_executable(&hook, script) {
                    Ok(()) => return Ok(outcome()),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(failed("the hook", error)),
                }
            }
            Err(error) => return Err(failed("the post-commit hook", error)),
        }
        let Some(bytes) = read_hook(&hook).map_err(|e| failed("the post-commit hook", e))? else {
            return Err(format!(
                "{} is too large to tell whether it is AgentDocker's; nothing was changed",
                hook.display()
            ));
        };
        let mark = HOOK_MARK.as_bytes();
        if bytes.windows(mark.len()).any(|w| w == mark) {
            if bytes == script.as_bytes() {
                return Ok(outcome());
            }
            // Ours, from another build: replaced whole.
            replace_executable(hooks, &hook, script).map_err(|e| failed("the hook", e))?;
            return Ok(outcome());
        }
        // Theirs: linked under the chained name, which fails rather than
        // replace a file already there, and only then unlinked here.
        match std::fs::hard_link(&hook, &chained) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(format!(
                    "{} is not AgentDocker's and {CHAINED} is there too; neither was changed",
                    hook.display()
                ));
            }
            Err(error) => return Err(failed("the existing hook", error)),
        }
        if let Err(error) = std::fs::remove_file(&hook) {
            let _ = std::fs::remove_file(&chained);
            return Err(failed("the existing hook", error));
        }
        match write_executable(&hook, script) {
            Ok(()) => return Ok(outcome()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                // Theirs goes back where it was, so it still runs.
                if std::fs::hard_link(&chained, &hook).is_ok() {
                    let _ = std::fs::remove_file(&chained);
                }
                return Err(failed("the hook", error));
            }
        }
    }
    Err(format!(
        "{} kept changing while the hook was installed; it was left as it is",
        hook.display()
    ))
}

/// Write the witness file into a worktree's own git directory, readable by
/// this user alone, replacing one a removed worktree of the same name left.
fn write_witness(git_dir: &Path, witness: &WitnessFile) -> Result<(), String> {
    use std::io::Write as _;
    let path = git_dir.join(WITNESS_FILE);
    let text = serde_json::to_string(witness).map_err(|e| e.to_string())?;
    let file = match agentdocker_host::dirs::create_private_file(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            agentdocker_host::dirs::create_private_file(&path)
        }
        other => other,
    };
    let mut file = file.map_err(|e| format!("the witness file: {e}"))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("the witness file: {e}"))
}

/// Run git in `dir`: its standard output, trimmed, when it succeeds.
fn git_out(dir: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let argv: Vec<String> = std::iter::once("git")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let output = agentdocker_host::command::run(dir, &argv, std::time::Duration::from_secs(10))
        .map_err(|error| error.kind().to_string())?;
    Ok(output.success.then(|| output.stdout.trim().to_owned()))
}

/// The full ref a checkout's HEAD names, from git: `None` when HEAD is
/// detached, an error when git cannot say. Never `--short`: git lengthens
/// a short name it finds ambiguous (`heads/feature/mine` once a tag
/// `feature/mine` exists).
pub(super) fn head_ref(checkout: &Path) -> Result<Option<String>, String> {
    let argv: Vec<String> = ["git", "symbolic-ref", "--quiet", "HEAD"]
        .map(str::to_owned)
        .to_vec();
    let output =
        agentdocker_host::command::run(checkout, &argv, std::time::Duration::from_secs(10))
            .map_err(|error| error.kind().to_string())?;
    if output.success {
        return Ok(Some(output.stdout.trim().to_owned()));
    }
    // `--quiet` makes a detached HEAD a plain failure with nothing said.
    if output.text.trim().is_empty() {
        return Ok(None);
    }
    Err(output
        .text
        .trim()
        .lines()
        .next()
        .unwrap_or("git failed")
        .to_owned())
}

/// The commit a checkout's HEAD is at.
fn head_commit(checkout: &Path) -> Result<String, String> {
    git_out(
        checkout,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )?
    .ok_or_else(|| "HEAD names no commit".to_owned())
}

/// The answer to a report that records nothing, and why.
fn not_recorded(note: &str) -> Response {
    Response::CommitWitnessed {
        recorded: false,
        agent: None,
        branch: None,
        note: Some(note.to_owned()),
    }
}

impl State {
    /// The witnessed worktree at `checkout` whose token `token` is: not
    /// found when the daemon witnesses no worktree there, forbidden when
    /// the token is another's.
    fn witnessed(
        &mut self,
        checkout: &Path,
        token: &SecretText,
    ) -> Result<WitnessedWorktree, Box<Response>> {
        let kept = self
            .store_read("witnessed worktree", |store| {
                store.witnessed_worktree(checkout)
            })
            .ok_or_else(|| {
                Box::new(self.storage_failure().unwrap_or_else(|| {
                    Response::error(
                        ErrorCode::StorageUnavailable,
                        "the witnessed worktree could not be read",
                    )
                }))
            })?;
        let Some(worktree) = kept else {
            return Err(Box::new(Response::error(
                ErrorCode::NotFound,
                format!(
                    "{} is not a worktree the daemon witnesses",
                    checkout.display()
                ),
            )));
        };
        if hash(token.expose()) != worktree.token_hash {
            return Err(Box::new(Response::error(
                ErrorCode::Forbidden,
                "that is not this worktree's witness token",
            )));
        }
        Ok(worktree)
    }

    /// Who may have made a commit in a witnessed worktree, in this order:
    /// the live agents holding an exclusive `path:` lease over the whole of
    /// it, then the live agent it was created for, by its current id. Never
    /// the person.
    fn worktree_owners(&self, worktree: &WitnessedWorktree) -> Vec<AgentId> {
        let key = ResourceKey::new(format!("path:{}", worktree.path.display()));
        let now = Utc::now();
        let live = |id: &AgentId| {
            let id = self.registry.canonical_id(id);
            self.registry
                .get(id)
                .filter(|r| r.status.is_live() && !humans::is_human(r))
                .map(|r| r.id.clone())
        };
        let mut owners: Vec<AgentId> = self
            .leases
            .all()
            .into_iter()
            .filter(|l| {
                l.mode == LeaseMode::Exclusive
                    && !l.is_expired(now)
                    && l.resource.overlaps(&key)
                    && l.resource.value().len() <= key.value().len()
            })
            .filter_map(|l| live(&l.holder))
            .collect();
        owners.extend(live(&worktree.agent));
        let mut seen = HashSet::new();
        owners.retain(|id| seen.insert(id.clone()));
        owners
    }

    /// A report's commit, kept in the hold that writes it once what was
    /// found before git was read still holds: the daemon is not making the
    /// commit itself, the checkout's witness is the one checked (a worktree
    /// replaced at the same path since is another witness, with another
    /// token), and the agent is still one of its owners. The snapshot is
    /// that agent's record as it is in this hold.
    pub(super) fn record_report(
        &mut self,
        checkout: &Path,
        token: &SecretText,
        worktree: &WitnessedWorktree,
        mut authorship: Authorship,
    ) -> Response {
        if self.committing.contains(checkout) {
            return not_recorded("the daemon is making this commit, and records it itself");
        }
        match self.witnessed(checkout, token) {
            Ok(current) if current == *worktree => {}
            // The store could not be read: that refusal, never "changed".
            Err(refusal)
                if matches!(
                    *refusal,
                    Response::Error {
                        code: ErrorCode::StorageUnavailable,
                        ..
                    }
                ) =>
            {
                return *refusal;
            }
            // Gone, or another witness (its token another): it changed.
            Ok(_) | Err(_) => {
                return Response::error(
                    ErrorCode::Conflict,
                    "the worktree's witness changed while the report was checked; nothing was recorded",
                );
            }
        }
        let who = authorship.agent.clone();
        if !self.worktree_owners(worktree).contains(&who) {
            return Response::error(
                ErrorCode::Conflict,
                "who holds the worktree changed while the report was checked; nothing was recorded",
            );
        }
        authorship.author = self.registry.get(&who).map(AuthorSnapshot::of);
        if let Some(error) = self.write_failure() {
            return error;
        }
        let branch = authorship.branch.clone();
        match self.record_authorship(&authorship) {
            Ok(added) => Response::CommitWitnessed {
                recorded: true,
                agent: Some(who),
                branch: Some(branch),
                note: (!added).then(|| "already recorded".to_owned()),
            },
            Err(response) => *response,
        }
    }

    /// Keep `authorship`, with its event when it is new: whether it was.
    pub(super) fn record_authorship(
        &mut self,
        authorship: &Authorship,
    ) -> Result<bool, Box<Response>> {
        let mut added = false;
        let committed = self.commit_produced(
            "authorship",
            |store, first| store.record_authorship(authorship, first),
            |_, _, was| added = was,
        );
        if committed != Persisted::Committed {
            return Err(Box::new(self.write_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "the commit's author was not recorded",
                )
            })));
        }
        Ok(added)
    }

    /// Record that the daemon made `commit` for `agent` on `branch` (the
    /// full ref HEAD named), as soon as git has made it. The person, a
    /// detached HEAD, or an agent in no project records nothing. A refusal
    /// when it could not be kept.
    pub(super) fn record_daemon_commit(
        &mut self,
        agent: &AgentId,
        branch: Option<&str>,
        commit: &str,
    ) -> Option<Response> {
        let branch = branch?;
        let record = self.registry.get(agent).filter(|r| !humans::is_human(r))?;
        let authorship = Authorship {
            project: record.project.as_ref()?.id(),
            agent: agent.clone(),
            branch: branch.to_owned(),
            commit: commit.to_owned(),
            witness: Witness::Commit,
            basis: Basis::DaemonCommit,
            author: Some(AuthorSnapshot::of(record)),
            at: Utc::now(),
        };
        authorship.check().ok()?;
        self.record_authorship(&authorship)
            .err()
            .map(|response| *response)
    }

    /// Whether `agent`, or a record folded into it, made a commit the
    /// daemon witnessed on `branch` in `project`, read by the branch's full
    /// ref.
    pub(super) fn has_authored(
        &mut self,
        project: &ProjectId,
        agent: &AgentId,
        branch: &str,
    ) -> Result<bool, Box<Response>> {
        let ids = self.registry.identity_ids(agent);
        let branch = gate::branch_ref(branch);
        self.store_read("authorship", |store| store.authored(project, &branch, &ids))
            .ok_or_else(|| {
                Box::new(self.storage_failure().unwrap_or_else(|| {
                    Response::error(
                        ErrorCode::StorageUnavailable,
                        "what the reviewer has committed could not be read",
                    )
                }))
            })
    }
}

impl Daemon {
    /// The `agentdocker` command a witness hook reports with.
    fn witness_cli(&self) -> Option<PathBuf> {
        lock(&self.witness_cli).clone()
    }

    /// Give the worktree at `path`, just created for `agent`, the hook that
    /// reports the commits made there, and keep it as witnessed. Why not,
    /// when it was not: commits made there with git alone are then not
    /// witnessed. Nothing here fails the worktree.
    pub(super) async fn witness_worktree_locked(
        &self,
        path: &Path,
        agent: &AgentId,
        held_lock: Option<Arc<agentdocker_host::lock::Lock>>,
    ) -> Option<String> {
        let Some(cli) = self.witness_cli() else {
            return Some(
                "there is no agentdocker command beside the daemon for a hook to report with"
                    .to_owned(),
            );
        };
        let Some(project) = self
            .project_for(Some(path.to_path_buf()), true)
            .await
            .map(|p| p.id())
        else {
            return Some("its project could not be told".to_owned());
        };
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let witness = WitnessFile {
            token: SecretText::new(token.clone()).expect("a token is short text"),
            socket: self.socket.clone(),
            checkout: path.to_path_buf(),
        };
        let script = hook_script(&cli);
        let dir = path.to_path_buf();
        let home = self.home.clone();
        // If the caller did not already enter `CreatingWorktree` and acquire the
        // repository ledger lock, do both here so `witness_worktree` never races
        // a concurrent `RepoClean` or offline clean.
        let (_creating, repo_lock, resolved_repo) = if let Some(lock) = held_lock {
            (None, Some(lock), None)
        } else {
            let dir_for_resolve = dir.clone();
            let resolved = tokio::task::spawn_blocking(move || {
                agentdocker_host::repo::resolve_repo(&dir_for_resolve)
            })
            .await
            .ok()
            .and_then(Result::ok);
            if let Some((ref project_root, ref common_git)) = resolved {
                let guard = match worktrees::CreatingWorktree::enter(self, common_git.clone()) {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Some(
                            "repository is currently being cleaned; witness hook was not installed"
                                .to_owned(),
                        );
                    }
                };
                let h = home.clone();
                let cg = common_git.clone();
                let lock = match tokio::task::spawn_blocking(move || {
                    agentdocker_host::repo::acquire_lock(
                        &h,
                        &cg,
                        agentdocker_host::repo::LEDGER_LOCK_WAIT,
                    )
                })
                .await
                {
                    Ok(Ok(l)) => Arc::new(l),
                    Ok(Err(why)) => return Some(why),
                    Err(_) => return Some("could not acquire repository lock".to_owned()),
                };
                (
                    Some(guard),
                    Some(lock),
                    Some((project_root.clone(), common_git.clone())),
                )
            } else {
                (None, None, None)
            }
        };
        let installed = tokio::task::spawn_blocking(move || {
            let git_dir = git_out(&dir, &["rev-parse", "--absolute-git-dir"])?
                .ok_or("git could not say where the worktree's git directory is")?;
            let common = git_out(&dir, &["rev-parse", "--git-common-dir"])?
                .ok_or("git could not say where the repository's hooks are")?;
            // A hooks path the person or a tool set (core.hooksPath) is
            // theirs: AgentDocker installs nothing there.
            if git_out(&dir, &["config", "--get", "core.hooksPath"])?.is_some_and(|p| !p.is_empty())
            {
                return Err("core.hooksPath is set, and AgentDocker installs no hook there".into());
            }
            let common_git = project::canonical(&dir.join(common));
            let hooks_dir = common_git.join("hooks");
            let outcome = install_hook_recorded(&hooks_dir, &script)?;
            write_witness(Path::new(&git_dir), &witness)?;
            if let Some(lock) = repo_lock.as_deref() {
                let project_root = resolved_repo
                    .map(|(root, _)| root)
                    .or_else(|| {
                        agentdocker_host::repo::resolve_repo(&dir)
                            .ok()
                            .map(|(root, _)| root)
                    })
                    .unwrap_or_else(|| {
                        common_git
                            .parent()
                            .map(project::canonical)
                            .unwrap_or_else(|| common_git.clone())
                    });
                if let Err(err) = agentdocker_host::repo::update_ledger_locked(
                    &home,
                    &common_git,
                    &project_root,
                    lock,
                    |ledger| {
                        if outcome.hooks_dir_made {
                            ledger.record_dir(hooks_dir.clone());
                        }
                        ledger.record_witness_hook(outcome.chained_existed);
                    },
                ) {
                    warn!(%err, "could not record witness hook in repository ledger");
                }
            }
            Ok::<(), String>(())
        })
        .await
        .unwrap_or_else(|_| Err("the hook's installation did not complete".to_owned()));
        if let Err(why) = installed {
            warn!(path = %path.display(), %why, "commits in a new worktree are not witnessed");
            return Some(why);
        }
        let worktree = WitnessedWorktree {
            path: path.to_path_buf(),
            project,
            agent: agent.clone(),
            token_hash: hash(&token),
            created_at: Utc::now(),
        };
        let mut state = lock(&self.state);
        let event = Event::new(
            EventKind::WorktreeWitnessed {
                agent: agent.clone(),
                path: path.to_path_buf(),
            },
            worktree.created_at,
        );
        let _ = state.transition(
            "witnessed worktree",
            event,
            |store, event| store.witness_worktree(&worktree, event),
            |_| {},
        );
        state
            .write_failure()
            .map(|_| "the worktree's witness could not be kept".to_owned())
    }

    /// A commit a witnessed worktree's hook reported: the token must be the
    /// worktree's, HEAD and the ref it is on must be what git says now, and
    /// it is recorded as `session`'s — whom the socket's authentication
    /// found the sender's session to be — else as `agent`'s, an owner of
    /// the worktree a caller of the daemon's own names, checked as one,
    /// else as its first owner's. A detached HEAD, or a commit the daemon is making
    /// itself (its `commit` records that), records nothing.
    pub(super) async fn report_commit(
        &self,
        checkout: PathBuf,
        token: SecretText,
        head: String,
        branch: Option<String>,
        agent: Option<String>,
        session: Option<AgentId>,
    ) -> Response {
        let checkout = project::canonical(&checkout);
        let head = head.trim().to_owned();
        let branch = branch
            .map(|b| b.trim().to_owned())
            .filter(|b| !b.is_empty());
        if !gate::full_commit(&head) {
            return Response::error(
                ErrorCode::Invalid,
                "a report names the full commit id HEAD is at",
            );
        }
        // Named by its session only when the socket authenticated the report
        // as sent from inside that owner's session; never from the request.
        let session_named = session.is_some();
        let (worktree, who) = {
            let mut state = lock(&self.state);
            if state.committing.contains(&checkout) {
                return not_recorded("the daemon is making this commit, and records it itself");
            }
            let worktree = match state.witnessed(&checkout, &token) {
                Ok(worktree) => worktree,
                Err(response) => return *response,
            };
            let owners = state.worktree_owners(&worktree);
            // The owner the socket authenticated, else one a caller of the
            // daemon's own names in the request (the socket clears it),
            // else the first owner: each must be an owner.
            let named = match (session, agent) {
                (Some(owner), _) => Some(owner),
                (None, Some(named)) => match state.resolve(&named) {
                    Ok(id) => Some(id),
                    Err(response) => return *response,
                },
                (None, None) => None,
            };
            let who = match named {
                Some(named) => {
                    if !owners.contains(&named) {
                        return Response::error(
                            ErrorCode::Forbidden,
                            "a commit there is recorded only for an agent the worktree was made for or that holds it",
                        );
                    }
                    named
                }
                None => match owners.into_iter().next() {
                    Some(owner) => owner,
                    None => {
                        return not_recorded(
                            "no live agent is the worktree's: neither the one it was made for nor a holder of it",
                        );
                    }
                },
            };
            (worktree, who)
        };
        // What git says now, off the lock. The hook reports from inside the
        // commit, so HEAD is still where the commit put it.
        let dir = checkout.clone();
        let read = tokio::task::spawn_blocking(move || {
            Ok::<_, String>((head_commit(&dir)?, head_ref(&dir)?))
        })
        .await
        .unwrap_or_else(|_| Err("the read did not complete".to_owned()));
        let (now_head, now_ref) = match read {
            Ok(read) => read,
            Err(reason) => {
                return Response::error(
                    ErrorCode::Unavailable,
                    format!("the worktree's HEAD could not be read: {reason}"),
                );
            }
        };
        if now_head != head || now_ref != branch {
            return Response::error(
                ErrorCode::Conflict,
                "the worktree's HEAD is not where the report says; nothing was recorded",
            );
        }
        let Some(branch) = now_ref.filter(|r| r.starts_with("refs/heads/")) else {
            return not_recorded("HEAD is detached, on no branch");
        };
        let authorship = Authorship {
            project: worktree.project.clone(),
            agent: who.clone(),
            branch: branch.clone(),
            commit: head,
            witness: Witness::Hook,
            // Only an owner `authenticate_report` found the report sent
            // from inside the session of is named by its session; else the
            // worktree's owner was named, which says whose worktree it is.
            basis: if session_named {
                Basis::HookSession
            } else {
                Basis::HookOwner
            },
            author: None,
            at: Utc::now(),
        };
        if let Err(reason) = authorship.check() {
            return Response::error(ErrorCode::Invalid, reason);
        }
        lock(&self.state).record_report(&checkout, &token, &worktree, authorship)
    }

    /// The project a receipts read names: a path as any project selector
    /// is; an id, or a unique prefix of one, among the projects agents work
    /// in and those receipts are kept for, which outlive the records that
    /// named them; else the caller's own.
    async fn receipts_project(
        self: &Arc<Self>,
        agent: Option<&str>,
        project: Option<String>,
    ) -> Result<ProjectId, Box<Response>> {
        let Some(selector) = project else {
            return self.verdict_project(agent, None).await;
        };
        if Path::new(&selector).is_absolute() {
            return self.verdict_project(agent, Some(selector)).await;
        }
        let mut state = lock(&self.state);
        let mut known = state.registry.project_ids();
        let Some(kept) = state.store_read("receipt projects", |store| {
            store.receipt_projects(&selector)
        }) else {
            return Err(Box::new(state.storage_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "the projects receipts are kept for could not be read",
                )
            })));
        };
        known.extend(kept);
        agentdocker_core::registry::resolve_project_among(known, &selector)
            .map_err(|err| Box::new(registry_error(err)))
    }

    /// A branch's retained receipts in the caller's project (or the one
    /// named), a page at a time, with what they cannot establish: the
    /// project's bounds, when capture began, whether this page may miss
    /// pruned receipts, and how many of the ref's witnessed commits have
    /// none, as far as a bounded look can tell (unknown past its budget).
    pub(super) async fn authorship(
        self: &Arc<Self>,
        agent: Option<&str>,
        project: Option<String>,
        branch: &str,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Response {
        use agentdocker_core::gate::{AuthorshipCoverage, RECEIPTS_PER_PAGE, Unreceipted};
        let project = match self.receipts_project(agent, project).await {
            Ok(project) => project,
            Err(response) => return *response,
        };
        let branch = branch.trim();
        let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        if !gate::branch_name(name) {
            return Response::invalid("that is not a branch name");
        }
        let full = format!("refs/heads/{name}");
        let after = after.unwrap_or(0);
        let limit = limit
            .unwrap_or(RECEIPTS_PER_PAGE)
            .clamp(1, RECEIPTS_PER_PAGE);
        let mut state = lock(&self.state);
        let unreadable = |state: &State| {
            state.storage_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "the branch's receipts could not be read",
                )
            })
        };
        let Some(page) = state.store_read("authorship receipts", |store| {
            store.receipts(&project, &full, after, limit)
        }) else {
            return unreadable(&state);
        };
        let deadline = std::time::Instant::now() + UNRECEIPTED_BUDGET;
        let unreceipted = match state.store_read("authorship coverage", |store| {
            store.bounded_snapshot(deadline, |_| {
                store.unreceipted(&project, &full, UNRECEIPTED_LOOK)
            })
        }) {
            Some(Ok(count)) if count >= UNRECEIPTED_LOOK => Unreceipted::AtLeast { count },
            Some(Ok(count)) => Unreceipted::Counted { count },
            Some(Err(_)) => Unreceipted::Unknown,
            None => return unreadable(&state),
        };
        let retained = state.store.receipt_cap();
        Response::Authorship {
            project,
            branch: full,
            receipts: page.receipts,
            next: page.next,
            coverage: AuthorshipCoverage {
                retained,
                capture_since: page.capture_since,
                pruned_through: page.pruned_through,
                oldest_retained: page.oldest_retained,
                seed_skipped: page.seed_skipped,
                page_may_miss: AuthorshipCoverage::page_may_miss(page.pruned_through, after),
                unreceipted,
            },
        }
    }

    /// Authenticate a hook's report as sent from inside the session of one
    /// of the worktree's owners, so that no other agent can make a commit
    /// somebody else's: that owner, carried beside the request (never in
    /// it) to the write, which names it with basis `hook_session`. A
    /// refusal, or a final answer, when it is not to be handled. Who made
    /// the commit is never the client's to say: the request's own `agent`
    /// is cleared. With the person check off the handler names the
    /// worktree's first owner; a caller of the daemon's own may name one of
    /// its owners (checked as one), else the first. Either is `hook_owner`.
    pub(crate) async fn authenticate_report(
        self: &Arc<Self>,
        peer: Option<person::Peer>,
        request: &mut Request,
    ) -> Result<Option<acting::Authorized>, Box<Response>> {
        let Request::ReportCommit {
            checkout,
            token,
            agent,
            ..
        } = request
        else {
            return Ok(None);
        };
        *agent = None;
        if !self.person_check || peer.is_some_and(|(pid, _)| pid == std::process::id()) {
            return Ok(None);
        }
        let checkout = project::canonical(checkout);
        let (owners, agents) = {
            let mut state = lock(&self.state);
            if state.committing.contains(&checkout) {
                return Err(Box::new(not_recorded(
                    "the daemon is making this commit, and records it itself",
                )));
            }
            let worktree = match state.witnessed(&checkout, token) {
                Ok(worktree) => worktree,
                Err(response) => return Err(response),
            };
            let owners: Vec<AgentRecord> = state
                .worktree_owners(&worktree)
                .iter()
                .filter_map(|id| state.registry.get(id).cloned())
                .collect();
            if owners.is_empty() {
                return Err(Box::new(not_recorded(
                    "no live agent is the worktree's: neither the one it was made for nor a holder of it",
                )));
            }
            let agents: HashMap<u32, (DateTime<Utc>, AgentId)> = state
                .registry
                .live()
                .filter(|r| !humans::is_human(r))
                .filter_map(|r| Some((r.pid?, (r.process_started_at?, r.id.clone()))))
                .collect();
            (owners, agents)
        };
        let refuse = |why: &str| {
            Err(Box::new(Response::error(
                ErrorCode::Forbidden,
                format!(
                    "a commit is recorded only as reported from inside the session of the agent it names, and {why}"
                ),
            )))
        };
        let Some((sender, Some(sender_born))) = peer else {
            return refuse("the process that sent it cannot be identified");
        };
        if procinfo::start_time(sender) != Some(sender_born) {
            return refuse("the process that sent it has ended");
        }
        let Ok(Ok(table)) = tokio::task::spawn_blocking(procinfo::processes).await else {
            return refuse("its sender's parents could not be read");
        };
        let mut why = "it was sent from outside every owner's session";
        for owner in &owners {
            match tasks::verdicts::author(
                sender,
                owner,
                &agents,
                &table,
                procinfo::start_time,
                |pid| procinfo::executable_path_of(pid).ok(),
                person::own_cli,
            ) {
                tasks::verdicts::Author::Reviewer => {
                    return Ok(Some(acting::Authorized::ReportOwner(owner.id.clone())));
                }
                tasks::verdicts::Author::Other(reason) => why = reason,
            }
        }
        warn!(peer = sender, %why, "refused a commit report");
        refuse(why)
    }
}

#[cfg(test)]
mod tests;
