//! Repository footprint ledger, locking, inspection, and cleanup shared by
//! `agentd` (online, fenced) and `agentdocker` (inspection and positively
//! offline cleanup).
//!
//! All state lives under `<home>/repos/` (never inside `.git/`):
//! - `<home>/repos/<sha256(canonical_common_git)>.json` (`0600`, format 1):
//!   what AgentDocker put in the repository.
//! - `<home>/repos/<sha256(canonical_common_git)>.lock` (`0600`, never
//!   unlinked): advisory lock acquired by offline `repo clean` (for its whole
//!   run) and by `agentd`'s worktree-creation / `prepare_home` /
//!   `witness_worktree` paths so an autostarted daemon waits for an in-flight
//!   offline clean instead of writing files back.
//! - `<home>/repos/receipts/<id>.json` (`0600`, format 1): private clean
//!   receipts carrying before/after snapshots and what was removed or kept.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use agentdocker_core::gate::WITNESS_FILE;
use agentdocker_core::repo::{
    ExcludeEdit, ExcludeFootprint, FileSnapshot, LEDGER_FORMAT, MOUNT_PROBE_PREFIX, RECEIPT_FORMAT,
    RELAY_PROBE_PREFIX, RepoCleanPhase, RepoCleanReceipt, RepoCleanRemoved, RepoCleanReport,
    RepoFootprint, RepoLedger, WITNESS_HOOK_CHAINED, WITNESS_HOOK_LOCK, WITNESS_HOOK_MARK,
    WITNESS_HOOK_NEW_PREFIX, WitnessHookFootprint, WorktreeFootprint, extract_exclude_rules,
    remove_exclude_rules, unescape_exclude_rule,
};
use chrono::Utc;
use sha2::{Digest, Sha256};

use crate::{command, dirs, lock, procinfo, project, vcs};

/// Maximum size of a ledger, receipt, exclude file, or hook read into memory.
const MAX_LEDGER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_HOOK_BYTES: u64 = 1024 * 1024;
const HOOK_LOCK_WAIT: Duration = Duration::from_secs(10);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default minimum age of crash probe files removed during an offline clean.
pub const OFFLINE_PROBE_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// Default wait when acquiring a repository ledger lock.
pub const LEDGER_LOCK_WAIT: Duration = Duration::from_secs(15);

pub fn repos_dir(home: &Path) -> PathBuf {
    home.join(agentdocker_core::paths::REPOS_DIR)
}

pub fn receipts_dir(home: &Path) -> PathBuf {
    repos_dir(home).join("receipts")
}

/// Stable key for a repository: SHA-256 of its canonical common git directory.
pub fn repo_key(common_git: &Path) -> String {
    let canonical = project::canonical(common_git);
    format!(
        "{:x}",
        Sha256::digest(canonical.as_os_str().as_encoded_bytes())
    )
}

pub fn ledger_path(home: &Path, common_git: &Path) -> PathBuf {
    repos_dir(home).join(format!("{}.json", repo_key(common_git)))
}

pub fn lock_path(home: &Path, common_git: &Path) -> PathBuf {
    repos_dir(home).join(format!("{}.lock", repo_key(common_git)))
}

fn valid_receipt_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn receipt_path(home: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_receipt_id(id) {
        return Err(format!("invalid receipt id `{id}`"));
    }
    Ok(receipts_dir(home).join(format!("{id}.json")))
}

/// Acquire the per-repository exclusive ledger lock, waiting up to `wait`.
/// The lock file is never unlinked so concurrent callers always contend on the
/// same inode.
pub fn acquire_lock(home: &Path, common_git: &Path, wait: Duration) -> Result<lock::Lock, String> {
    let dir = repos_dir(home);
    dirs::ensure_private_dir(&dir).map_err(|e| format!("cannot prepare {}: {e}", dir.display()))?;
    let path = lock_path(home, common_git);
    dirs::private_file(&path, true, false)
        .map_err(|e| format!("cannot prepare repository lock {}: {e}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match lock::try_exclusive_existing(&path) {
            Ok(Some(held)) => return Ok(held),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(None) => {
                return Err(format!(
                    "another AgentDocker operation holds this repository's lock ({}); try again after it finishes",
                    path.display()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "cannot lock repository ledger {}: {e}",
                    path.display()
                ));
            }
        }
    }
}

fn read_private_text(path: &Path, max_bytes: u64) -> Result<Option<String>, String> {
    let file = match dirs::open_private_snapshot(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{} exceeds maximum size", path.display()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| format!("{} is not valid UTF-8: {e}", path.display()))
}

fn write_private_atomic(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    dirs::ensure_private_dir(parent)
        .map_err(|e| format!("cannot prepare {}: {e}", parent.display()))?;
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ledger");
    let tmp = parent.join(format!(".{stem}.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut file = dirs::create_private_file(&tmp)
        .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace {}: {e}", path.display()));
    }
    Ok(())
}

/// Read the repository ledger if one exists. Refuses any format newer than
/// [`LEDGER_FORMAT`].
pub fn read_ledger(home: &Path, common_git: &Path) -> Result<Option<RepoLedger>, String> {
    let path = ledger_path(home, common_git);
    let Some(text) = read_private_text(&path, MAX_LEDGER_BYTES)? else {
        return Ok(None);
    };
    RepoLedger::parse(&text).map(Some)
}

/// Read every repository ledger stored under `<home>/repos/*.json`.
/// Skips `receipts/` and `.lock` files; fails closed if a ledger file cannot
/// be read or parsed so callers never silently overlook tracked repositories.
pub fn list_ledgers(home: &Path) -> Result<Vec<RepoLedger>, String> {
    let dir = repos_dir(home);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot list {}: {e}", dir.display())),
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    let mut ledgers = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(text) = read_private_text(&path, MAX_LEDGER_BYTES)? else {
            continue;
        };
        let ledger = RepoLedger::parse(&text)
            .map_err(|e| format!("unreadable repository ledger {}: {e}", path.display()))?;
        ledgers.push(ledger);
    }
    Ok(ledgers)
}

/// Write (or remove, when empty) the repository ledger while holding its lock.
pub fn write_ledger_locked(
    home: &Path,
    common_git: &Path,
    ledger: &RepoLedger,
    _lock: &lock::Lock,
) -> Result<(), String> {
    let path = ledger_path(home, common_git);
    if ledger.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
        }
    } else {
        let text = serde_json::to_string_pretty(ledger)
            .map_err(|e| format!("cannot serialize repository ledger: {e}"))?;
        write_private_atomic(&path, &text)
    }
}

/// Update the repository ledger under an already-held repository ledger lock.
pub fn update_ledger_locked(
    home: &Path,
    common_git: &Path,
    project_root: &Path,
    lock: &lock::Lock,
    mutate: impl FnOnce(&mut RepoLedger),
) -> Result<(), String> {
    let common_git = project::canonical(common_git);
    let project_root = project::canonical(project_root);
    let mut ledger = read_ledger(home, &common_git)?
        .unwrap_or_else(|| RepoLedger::new(common_git.clone(), project_root.clone()));
    ledger.format = LEDGER_FORMAT;
    ledger.common_git = common_git.clone();
    ledger.project_root = project_root;
    mutate(&mut ledger);
    write_ledger_locked(home, &common_git, &ledger, lock)
}

/// Save a repository clean receipt (`0600`) under `<home>/repos/receipts/<id>.json`.
pub fn save_receipt(home: &Path, receipt: &RepoCleanReceipt) -> Result<PathBuf, String> {
    let path = receipt_path(home, &receipt.id)?;
    let text = serde_json::to_string_pretty(receipt)
        .map_err(|e| format!("cannot serialize repo clean receipt: {e}"))?;
    write_private_atomic(&path, &text)?;
    Ok(path)
}

/// Load a repository clean receipt by id.
pub fn load_receipt(home: &Path, id: &str) -> Result<RepoCleanReceipt, String> {
    let path = receipt_path(home, id)?;
    let text = read_private_text(&path, MAX_LEDGER_BYTES)?
        .ok_or_else(|| format!("no repository clean receipt `{id}`"))?;
    RepoCleanReceipt::parse(&text)
}

/// List saved repository clean receipts, newest first (redacted public views).
pub fn list_receipts(home: &Path) -> Result<Vec<RepoCleanReport>, String> {
    let dir = receipts_dir(home);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    let mut receipts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(receipt) = load_receipt(home, stem) {
            receipts.push(receipt);
        }
    }
    receipts.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(receipts.into_iter().map(|r| r.report()).collect())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<command::Output, String> {
    let argv: Vec<String> = std::iter::once("git")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    command::run(dir, &argv, GIT_TIMEOUT).map_err(|e| format!("git {}: {e}", args.join(" ")))
}

/// Resolve the canonical `(main_project_root, common_git_dir)` for any path
/// inside a git repository (main checkout or linked worktree).
pub fn resolve_repo(path: &Path) -> Result<(PathBuf, PathBuf), String> {
    let target = if path.exists() {
        project::canonical(path)
    } else {
        return Err(format!("{} does not exist", path.display()));
    };
    let search_dir = if target.is_file() {
        target
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", target.display()))?
    } else {
        target.as_path()
    };

    let common = match run_git(search_dir, &["rev-parse", "--git-common-dir"]) {
        Ok(out) if out.success && !out.stdout.trim().is_empty() => {
            let raw = PathBuf::from(out.stdout.trim());
            let abs = if raw.is_absolute() {
                raw
            } else {
                search_dir.join(raw)
            };
            project::canonical(&abs)
        }
        _ => match vcs::git_dirs(search_dir) {
            Some((_, common)) => project::canonical(&common),
            None => {
                return Err(format!("{} is not inside a git repository", path.display()));
            }
        },
    };

    // Prefer `git worktree list --porcelain -z` so the first entry is always
    // the repository's main working tree even if invoked from a linked worktree.
    let main_root = match run_git(search_dir, &["worktree", "list", "--porcelain", "-z"]) {
        Ok(out) if out.success => parse_worktree_list(&out.stdout)
            .into_iter()
            .next()
            .map(|entry| entry.path),
        _ => None,
    };
    let project_root = match main_root {
        Some(root) => root,
        None => match run_git(search_dir, &["rev-parse", "--show-toplevel"]) {
            Ok(out) if out.success && !out.stdout.trim().is_empty() => {
                project::canonical(Path::new(out.stdout.trim()))
            }
            _ => common.parent().map(project::canonical).ok_or_else(|| {
                format!("cannot determine repository root for {}", path.display())
            })?,
        },
    };

    Ok((project_root, common))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitWorktreeEntry {
    path: PathBuf,
    branch: Option<String>,
    prunable: bool,
}

fn parse_worktree_list(porcelain: &str) -> Vec<GitWorktreeEntry> {
    let mut all = Vec::new();
    for line in porcelain.split('\0') {
        if let Some(path) = line.strip_prefix("worktree ") {
            all.push(GitWorktreeEntry {
                path: project::canonical(Path::new(path)),
                branch: None,
                prunable: false,
            });
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && let Some(last) = all.last_mut()
        {
            last.branch = Some(branch.to_owned());
        } else if (line == "prunable" || line.starts_with("prunable "))
            && let Some(last) = all.last_mut()
        {
            last.prunable = true;
        }
    }
    all
}

#[derive(Clone, Debug)]
struct AdminWorktree {
    checkout: Option<PathBuf>,
    branch: Option<String>,
    witnessed: bool,
}

/// Inspect `<common_git>/worktrees/*` BEFORE `git worktree prune` so hand-deleted
/// worktrees retain their path, branch, and witness-file evidence.
fn scan_admin_worktrees(common_git: &Path) -> Vec<AdminWorktree> {
    let root = common_git.join("worktrees");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let admin_dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&admin_dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let witnessed =
            std::fs::symlink_metadata(admin_dir.join(WITNESS_FILE)).is_ok_and(|m| m.is_file());
        let checkout = std::fs::read_to_string(admin_dir.join("gitdir"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .and_then(|gitdir| {
                let raw = PathBuf::from(&gitdir);
                let abs = if raw.is_absolute() {
                    raw
                } else {
                    admin_dir.join(raw)
                };
                abs.parent().map(project::canonical)
            });
        let branch = std::fs::read_to_string(admin_dir.join("HEAD"))
            .ok()
            .and_then(|head| {
                head.trim()
                    .strip_prefix("ref:")
                    .map(str::trim)
                    .and_then(|r| r.strip_prefix("refs/heads/"))
                    .map(str::to_owned)
            });
        found.push(AdminWorktree {
            checkout,
            branch,
            witnessed,
        });
    }
    found
}

#[derive(Clone, Debug)]
struct CandidateWorktree {
    path: PathBuf,
    branch: Option<String>,
    dangling: bool,
    witnessed: bool,
    in_ledger: bool,
}

/// Discover every AgentDocker worktree (live and dangling) from the union of:
/// ledger entries, `<common_git>/worktrees/*/agentdocker-witness`, extra
/// witnessed paths (from `agentd`'s `witnessed_worktrees`), and git worktrees
/// sitting under `.agentdocker/worktrees/` or any ledger `made_dirs`.
fn discover_worktrees(
    project_root: &Path,
    common_git: &Path,
    ledger: Option<&RepoLedger>,
    extra_witnessed: &[PathBuf],
) -> Vec<CandidateWorktree> {
    let git_entries = match run_git(project_root, &["worktree", "list", "--porcelain", "-z"]) {
        Ok(out) if out.success => parse_worktree_list(&out.stdout),
        _ => Vec::new(),
    };
    let admin_entries = scan_admin_worktrees(common_git);

    let default_wt_home = project::canonical(&project_root.join(".agentdocker").join("worktrees"));
    let mut managed_homes: Vec<PathBuf> = vec![default_wt_home];
    if let Some(ledger) = ledger {
        for dir in &ledger.made_dirs {
            let canon = project::canonical(dir);
            if !canon.starts_with(common_git) && canon != project_root {
                managed_homes.push(canon);
            }
        }
    }

    let extra_set: BTreeSet<PathBuf> = extra_witnessed
        .iter()
        .map(|p| project::canonical(p))
        .collect();

    let mut by_path: BTreeMap<PathBuf, CandidateWorktree> = BTreeMap::new();

    // 1. Admin worktrees carrying `agentdocker-witness` (live AND dangling).
    for admin in &admin_entries {
        let Some(checkout) = &admin.checkout else {
            continue;
        };
        if *checkout == project_root {
            continue;
        }
        let in_extra = extra_set.contains(checkout);
        let in_home = managed_homes
            .iter()
            .any(|h| checkout != h && checkout.starts_with(h));
        if admin.witnessed || in_extra || in_home {
            let dangling = !checkout.exists();
            by_path.insert(
                checkout.clone(),
                CandidateWorktree {
                    path: checkout.clone(),
                    branch: admin.branch.clone(),
                    dangling,
                    witnessed: admin.witnessed,
                    in_ledger: false,
                },
            );
        }
    }

    // 2. Ledger worktrees (covers `core.hooksPath` repos where witnessing is skipped).
    if let Some(ledger) = ledger {
        for wt in &ledger.worktrees {
            let canon = project::canonical(&wt.path);
            if canon == project_root {
                continue;
            }
            // Only treat a ledger worktree as present if it still exists on disk
            // or still has a git admin/porcelain entry (otherwise it was already
            // removed outside AgentDocker).
            let has_admin = admin_entries
                .iter()
                .any(|a| a.checkout.as_deref() == Some(canon.as_path()));
            let has_porcelain = git_entries.iter().skip(1).any(|g| g.path == canon);
            if !canon.exists() && !has_admin && !has_porcelain {
                continue;
            }
            let entry = by_path.entry(canon.clone()).or_insert(CandidateWorktree {
                path: canon.clone(),
                branch: wt.branch.clone(),
                dangling: !canon.exists(),
                witnessed: false,
                in_ledger: true,
            });
            entry.in_ledger = true;
            if entry.branch.is_none() {
                entry.branch = wt.branch.clone();
            }
        }
    }

    // 3. Git worktree list entries (skipping index 0, the main checkout) for
    //    anything inside managed homes or extra_witnessed.
    for ge in git_entries.iter().skip(1) {
        if ge.path == project_root {
            continue;
        }
        let in_home = managed_homes
            .iter()
            .any(|h| ge.path != *h && ge.path.starts_with(h));
        let in_extra = extra_set.contains(&ge.path);
        if in_home || in_extra || by_path.contains_key(&ge.path) {
            let entry = by_path.entry(ge.path.clone()).or_insert(CandidateWorktree {
                path: ge.path.clone(),
                branch: ge.branch.clone(),
                dangling: ge.prunable || !ge.path.exists(),
                witnessed: false,
                in_ledger: false,
            });
            if entry.branch.is_none() {
                entry.branch = ge.branch.clone();
            }
            if ge.prunable || !ge.path.exists() {
                entry.dangling = true;
            }
        }
    }

    by_path.into_values().collect()
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn contains_hook_mark(bytes: &[u8]) -> bool {
    let mark = WITNESS_HOOK_MARK.as_bytes();
    bytes.windows(mark.len()).any(|w| w == mark)
}

fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .ok()
            .map(|m| m.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn snapshot_file(path: &Path) -> Option<FileSnapshot> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mode = file_mode(path);
    let content = if meta.file_type().is_symlink() {
        std::fs::read_link(path)
            .ok()
            .map(|target| format!("symlink:{}", target.display()))
    } else {
        read_bounded_bytes(path, MAX_HOOK_BYTES)
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
    };
    Some(FileSnapshot {
        path: path.to_path_buf(),
        content,
        mode,
    })
}

fn inspect_witness_hook(common_git: &Path) -> Result<Option<WitnessHookFootprint>, String> {
    let hooks_dir = common_git.join("hooks");
    if !hooks_dir.exists() {
        return Ok(None);
    }
    let hook = hooks_dir.join("post-commit");
    let chained = hooks_dir.join(WITNESS_HOOK_CHAINED);
    let lock_file = hooks_dir.join(WITNESS_HOOK_LOCK);

    let hook_meta = std::fs::symlink_metadata(&hook).ok();
    let hook_present = hook_meta.is_some();
    let hook_is_ours = match hook_meta {
        Some(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            read_bounded_bytes(&hook, MAX_HOOK_BYTES)?
                .is_some_and(|bytes| contains_hook_mark(&bytes))
        }
        _ => false,
    };
    let chained_present = std::fs::symlink_metadata(&chained).is_ok();
    let lock_present = std::fs::symlink_metadata(&lock_file).is_ok();
    let mut stale_temps = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&hooks_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|n| n.starts_with(WITNESS_HOOK_NEW_PREFIX))
                && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file())
            {
                stale_temps.push(entry.path());
            }
        }
    }
    stale_temps.sort();

    let fp = WitnessHookFootprint {
        hooks_dir,
        hook_present,
        hook_is_ours,
        chained_present,
        lock_present,
        stale_temps,
    };
    Ok(fp.has_footprint().then_some(fp))
}

fn inspect_exclude(
    common_git: &Path,
    ledger: Option<&RepoLedger>,
) -> Result<Option<ExcludeFootprint>, String> {
    let path = common_git.join("info").join("exclude");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let recorded = ledger
        .and_then(|l| l.exclude.as_ref())
        .map(|e| e.rules.as_slice())
        .unwrap_or(&[]);
    let (comment_present, rules) = extract_exclude_rules(&text, recorded);
    let fp = ExcludeFootprint {
        path,
        comment_present,
        rules,
    };
    Ok(fp.has_footprint().then_some(fp))
}

fn discover_probes(project_root: &Path, common_git: &Path) -> Vec<PathBuf> {
    let mut dirs_to_scan = vec![project_root.to_path_buf()];
    if common_git != project_root {
        dirs_to_scan.push(common_git.to_path_buf());
    }
    let mut found = BTreeSet::new();
    for dir in dirs_to_scan {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            if (s.starts_with(MOUNT_PROBE_PREFIX) || s.starts_with(RELAY_PROBE_PREFIX))
                && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file())
            {
                found.insert(entry.path());
            }
        }
    }
    found.into_iter().collect()
}

fn existing_made_dirs(
    project_root: &Path,
    common_git: &Path,
    ledger: Option<&RepoLedger>,
) -> Vec<PathBuf> {
    let mut candidates = BTreeSet::new();
    if let Some(ledger) = ledger {
        for dir in &ledger.made_dirs {
            if dir.exists() && dir.is_dir() {
                candidates.insert(dir.clone());
            }
        }
    }
    // Always recognize default `.agentdocker/worktrees` and `.agentdocker` even
    // in unrecorded repositories.
    for default_dir in [
        project_root.join(".agentdocker").join("worktrees"),
        project_root.join(".agentdocker"),
    ] {
        if default_dir.exists() && default_dir.is_dir() {
            candidates.insert(default_dir);
        }
    }
    // Never include project_root or common_git itself.
    candidates.remove(project_root);
    candidates.remove(common_git);
    let mut dirs: Vec<PathBuf> = candidates.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs
}

fn is_worktree_dirty(wt: &Path) -> Result<bool, String> {
    let out = run_git(wt, &["status", "--porcelain", "--untracked-files=all"])?;
    if !out.success {
        return Err(format!(
            "git status failed in {}: {}",
            wt.display(),
            out.text.trim()
        ));
    }
    Ok(!out.stdout.trim().is_empty())
}

fn is_branch_merged(project_root: &Path, branch: &str) -> bool {
    run_git(
        project_root,
        &["merge-base", "--is-ancestor", branch, "HEAD"],
    )
    .is_ok_and(|out| out.success)
}

/// Inspect everything AgentDocker has put in a repository without modifying
/// anything or starting a daemon.
pub fn inspect_repo(
    home: &Path,
    path: &Path,
    extra_witnessed: &[PathBuf],
    busy_worktrees: &HashMap<PathBuf, String>,
) -> Result<RepoFootprint, String> {
    let (project_root, common_git) = resolve_repo(path)?;
    let ledger = read_ledger(home, &common_git)?;
    let witness_hook = inspect_witness_hook(&common_git)?;
    let exclude = inspect_exclude(&common_git, ledger.as_ref())?;
    let candidates =
        discover_worktrees(&project_root, &common_git, ledger.as_ref(), extra_witnessed);
    let probes = discover_probes(&project_root, &common_git);
    let made_dirs = existing_made_dirs(&project_root, &common_git, ledger.as_ref());

    let mut would_stay = Vec::new();
    let mut worktrees = Vec::new();
    for cand in candidates {
        let mut keep_reason = busy_worktrees.get(&cand.path).cloned();
        if keep_reason.is_none() && !cand.dangling {
            match is_worktree_dirty(&cand.path) {
                Ok(true) => {
                    keep_reason = Some("uncommitted or untracked files".to_owned());
                }
                Ok(false) => {}
                Err(why) => {
                    keep_reason = Some(why);
                }
            }
        }
        if let Some(reason) = &keep_reason {
            would_stay.push(format!("worktree {}: {reason}", cand.path.display()));
        } else if let Some(branch) = &cand.branch
            && !is_branch_merged(&project_root, branch)
        {
            would_stay.push(format!("branch {branch}: has unmerged commits"));
        }
        worktrees.push(WorktreeFootprint {
            path: cand.path,
            branch: cand.branch,
            dangling: cand.dangling,
            witnessed: cand.witnessed,
            in_ledger: cand.in_ledger,
            would_keep: keep_reason,
        });
    }

    Ok(RepoFootprint {
        project_root,
        common_git,
        ledger_present: ledger.is_some(),
        witness_hook,
        exclude,
        worktrees,
        made_dirs,
        probes,
        repo_setup: Vec::new(),
        would_stay,
    })
}

/// Execution mode for [`execute_clean`].
pub enum CleanMode {
    Online {
        /// Worktrees the daemon found busy (live/restarting agent, held lease,
        /// committing, or already being removed), keyed by canonical path.
        busy_worktrees: HashMap<PathBuf, String>,
        /// Extra witnessed worktree paths from `agentd`'s `witnessed_worktrees`.
        extra_witnessed: Vec<PathBuf>,
        /// Whether any container transport is currently live for this project.
        container_transport_live: bool,
    },
    Offline {
        /// Minimum age a probe file must have before an offline clean deletes it.
        probe_min_age: Duration,
    },
}

/// Result of running [`execute_clean`].
pub struct CleanExecution {
    pub receipt: RepoCleanReceipt,
    /// Worktree paths removed or pruned (for `agentd` to delete from
    /// `witnessed_worktrees` in its SQLite transaction).
    pub cleaned_worktree_paths: Vec<PathBuf>,
}

enum OfflineCwdScan {
    Available(Vec<(u32, PathBuf)>),
    Unavailable(String),
}

fn scan_offline_process_cwds() -> OfflineCwdScan {
    // Verify cwd inspection actually works on this host by checking ourselves.
    if procinfo::cwd(std::process::id()).is_none() {
        return OfflineCwdScan::Unavailable(
            "process working directories cannot be inspected on this host".to_owned(),
        );
    }
    let procs = match procinfo::processes() {
        Ok(list) => list,
        Err(e) => {
            return OfflineCwdScan::Unavailable(format!(
                "process table could not be scanned ({e})"
            ));
        }
    };
    let mut cwds = Vec::new();
    for p in procs {
        if let Some(dir) = procinfo::cwd(p.pid) {
            cwds.push((p.pid, project::canonical(&dir)));
        }
    }
    OfflineCwdScan::Available(cwds)
}

fn hook_lock(hooks: &Path) -> Result<lock::Lock, String> {
    let path = hooks.join(WITNESS_HOOK_LOCK);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} is not a plain file", path.display()));
    }
    let deadline = Instant::now() + HOOK_LOCK_WAIT;
    loop {
        match lock::try_exclusive(&path) {
            Ok(Some(held)) => return Ok(held),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                return Err("another installer held the hooks folder too long".to_owned());
            }
            Err(error) => return Err(format!("the hooks folder's lock: {error}")),
        }
    }
}

fn write_preserving_mode(path: &Path, text: &str, mode: Option<u32>) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("exclude");
    let tmp = parent.join(format!(
        ".{stem}.agentdocker-tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(m & 0o7777));
    }
    #[cfg(not(unix))]
    let _ = mode;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace {}: {e}", path.display()));
    }
    Ok(())
}

/// Candidate worktrees for an online daemon clean (used by `agentd` to reserve
/// eligible live worktrees in `State::removing` before calling [`execute_clean`]).
pub fn candidate_live_worktrees(
    home: &Path,
    project_root: &Path,
    common_git: &Path,
    extra_witnessed: &[PathBuf],
) -> Result<Vec<(PathBuf, Option<String>)>, String> {
    let ledger = read_ledger(home, common_git)?;
    let candidates = discover_worktrees(project_root, common_git, ledger.as_ref(), extra_witnessed);
    Ok(candidates
        .into_iter()
        .filter(|c| !c.dangling)
        .map(|c| (c.path, c.branch))
        .collect())
}

/// Execute (or preview) cleaning AgentDocker's footprint from a git repository
/// in strict dependency order:
/// 1. Worktrees & dangling entries + merged branches + empty made dirs
/// 2. `.git/info/exclude` (only rules whose folder is gone)
/// 3. Shared witness hook (only once no witnessed worktree remains; unlinks
///    `post-commit.agentdocker-lock` last while still holding it)
/// 4. Crash probes (`.agentdocker-mount-*`, `.agentdocker-probe-*`)
///
/// The caller MUST hold the repository ledger lock (`_ledger_lock`) for the
/// entire non-preview run.
#[allow(clippy::too_many_arguments)]
pub fn execute_clean(
    home: &Path,
    project_root: &Path,
    common_git: &Path,
    mode: CleanMode,
    preview: bool,
    plan_id: Option<String>,
    ledger_lock: Option<&lock::Lock>,
) -> Result<CleanExecution, String> {
    let project_root = project::canonical(project_root);
    let common_git = project::canonical(common_git);
    let offline = matches!(mode, CleanMode::Offline { .. });

    // Load or start receipt.
    let (receipt_id, created_at) = if let Some(id) = plan_id {
        let existing = load_receipt(home, &id)?;
        if existing.phase != RepoCleanPhase::Prepared {
            return Err(format!(
                "receipt `{id}` is in phase {:?}, not prepared",
                existing.phase
            ));
        }
        if project::canonical(&existing.common_git) != common_git {
            return Err(format!(
                "receipt `{id}` is for {}, not {}",
                existing.project_root.display(),
                project_root.display()
            ));
        }
        (existing.id, existing.created_at)
    } else {
        (uuid::Uuid::new_v4().to_string(), Utc::now())
    };

    let mut ledger_opt = read_ledger(home, &common_git)?;
    let extra_witnessed: &[PathBuf] = match &mode {
        CleanMode::Online {
            extra_witnessed, ..
        } => extra_witnessed.as_slice(),
        CleanMode::Offline { .. } => &[],
    };

    let mut removed = RepoCleanRemoved::default();
    let mut kept = Vec::new();
    let mut notes = Vec::new();
    let mut cleaned_worktree_paths = Vec::new();

    if !preview {
        // Persist Applying phase before touching repository files.
        let applying = RepoCleanReceipt {
            format: RECEIPT_FORMAT,
            id: receipt_id.clone(),
            phase: RepoCleanPhase::Applying,
            project_root: project_root.clone(),
            common_git: common_git.clone(),
            created_at,
            applied_at: None,
            offline,
            removed: RepoCleanRemoved::default(),
            kept: Vec::new(),
            notes: Vec::new(),
            exclude_before: None,
            exclude_after: None,
            hook_before: None,
            chained_before: None,
            setup_plan_id: None,
        };
        save_receipt(home, &applying)?;
    }

    // -------------------------------------------------------------------------
    // Step 1: Worktrees & dangling entries first
    // -------------------------------------------------------------------------
    let candidates = discover_worktrees(
        &project_root,
        &common_git,
        ledger_opt.as_ref(),
        extra_witnessed,
    );

    let offline_cwds = match &mode {
        CleanMode::Offline { .. } => Some(scan_offline_process_cwds()),
        CleanMode::Online { .. } => None,
    };
    let mut offline_cwd_unavailable_noted = false;

    let mut kept_worktrees: BTreeSet<PathBuf> = BTreeSet::new();
    let mut branches_to_delete: Vec<String> = Vec::new();
    let mut dangling_paths: Vec<PathBuf> = Vec::new();
    let mut dangling_branches: Vec<String> = Vec::new();
    let caller_cwd = std::env::current_dir().ok().map(|p| project::canonical(&p));

    for cand in &candidates {
        if cand.dangling {
            dangling_paths.push(cand.path.clone());
            if let Some(branch) = &cand.branch {
                dangling_branches.push(branch.clone());
            }
            continue;
        }

        // Never remove a worktree the caller itself is standing in.
        if caller_cwd
            .as_ref()
            .is_some_and(|cwd| cwd.starts_with(&cand.path))
        {
            kept_worktrees.insert(cand.path.clone());
            kept.push(format!(
                "worktree {} kept: current command runs inside it",
                cand.path.display()
            ));
            continue;
        }

        match &mode {
            CleanMode::Online { busy_worktrees, .. } => {
                if let Some(reason) = busy_worktrees.get(&cand.path) {
                    kept_worktrees.insert(cand.path.clone());
                    kept.push(format!("worktree {} kept: {reason}", cand.path.display()));
                    continue;
                }
            }
            CleanMode::Offline { .. } => match offline_cwds.as_ref().expect("offline scan") {
                OfflineCwdScan::Unavailable(why) => {
                    kept_worktrees.insert(cand.path.clone());
                    if !offline_cwd_unavailable_noted {
                        kept.push(format!(
                            "live worktrees kept offline: {why}; only dangling entries are pruned offline"
                        ));
                        offline_cwd_unavailable_noted = true;
                    }
                    continue;
                }
                OfflineCwdScan::Available(cwds) => {
                    if let Some((pid, _)) = cwds.iter().find(|(_, cwd)| cwd.starts_with(&cand.path))
                    {
                        kept_worktrees.insert(cand.path.clone());
                        kept.push(format!(
                            "worktree {} kept: live process pid {pid} has its working directory inside it",
                            cand.path.display()
                        ));
                        continue;
                    }
                }
            },
        }

        match is_worktree_dirty(&cand.path) {
            Ok(true) => {
                kept_worktrees.insert(cand.path.clone());
                kept.push(format!(
                    "worktree {} kept: uncommitted or untracked files",
                    cand.path.display()
                ));
                continue;
            }
            Err(why) => {
                kept_worktrees.insert(cand.path.clone());
                kept.push(format!("worktree {} kept: {why}", cand.path.display()));
                continue;
            }
            Ok(false) => {}
        }

        if preview {
            removed.worktrees.push(cand.path.clone());
            if let Some(branch) = &cand.branch {
                branches_to_delete.push(branch.clone());
            }
        } else {
            match run_git(
                &project_root,
                &["worktree", "remove", "--", &cand.path.to_string_lossy()],
            ) {
                Ok(out) if out.success => {
                    removed.worktrees.push(cand.path.clone());
                    cleaned_worktree_paths.push(cand.path.clone());
                    if let Some(branch) = &cand.branch {
                        branches_to_delete.push(branch.clone());
                    }
                }
                Ok(out) => {
                    kept_worktrees.insert(cand.path.clone());
                    kept.push(format!(
                        "worktree {} kept: git refused removal ({})",
                        cand.path.display(),
                        out.text.trim()
                    ));
                }
                Err(why) => {
                    kept_worktrees.insert(cand.path.clone());
                    kept.push(format!("worktree {} kept: {why}", cand.path.display()));
                }
            }
        }
    }

    if !dangling_paths.is_empty() {
        if preview {
            removed.pruned_worktrees.extend(dangling_paths);
            branches_to_delete.extend(dangling_branches);
        } else {
            match run_git(&project_root, &["worktree", "prune"]) {
                Ok(out) if out.success => {
                    removed.pruned_worktrees.extend(dangling_paths.clone());
                    cleaned_worktree_paths.extend(dangling_paths);
                    branches_to_delete.extend(dangling_branches);
                }
                Ok(out) => {
                    kept.push(format!(
                        "dangling worktree entries could not be pruned: {}",
                        out.text.trim()
                    ));
                }
                Err(why) => {
                    kept.push(format!(
                        "dangling worktree entries could not be pruned: {why}"
                    ));
                }
            }
        }
    }

    // Delete branches for removed/pruned AgentDocker worktrees only when merged.
    branches_to_delete.sort();
    branches_to_delete.dedup();
    for branch in branches_to_delete {
        if preview {
            if is_branch_merged(&project_root, &branch) {
                removed.branches.push(branch);
            } else {
                kept.push(format!("branch {branch} kept: unmerged commits"));
            }
        } else {
            match run_git(&project_root, &["branch", "-d", "--", &branch]) {
                Ok(out) if out.success => removed.branches.push(branch),
                Ok(out) => {
                    // If the branch was already deleted, don't report as kept.
                    if !out.text.contains("not found") {
                        kept.push(format!("branch {branch} kept: {}", out.text.trim()));
                    }
                }
                Err(why) => kept.push(format!("branch {branch} kept: {why}")),
            }
        }
    }

    // Prune empty worktree directories AgentDocker made (never remove_dir_all).
    // Note: `<common_git>/worktrees` is removed ONLY if explicitly named in `made_dirs`
    // (`git worktree prune` handles it otherwise).
    let hooks_dir = common_git.join("hooks");
    let info_dir = common_git.join("info");
    let git_worktrees_dir = common_git.join("worktrees");
    let ledger_made_set: BTreeSet<PathBuf> = ledger_opt
        .as_ref()
        .map(|l| l.made_dirs.iter().map(|d| project::canonical(d)).collect())
        .unwrap_or_default();

    let mut dir_candidates: Vec<PathBuf> = Vec::new();
    for d in &ledger_made_set {
        if *d != hooks_dir && *d != info_dir && *d != project_root && *d != common_git {
            dir_candidates.push(d.clone());
        }
    }
    for default_dir in [
        project_root.join(".agentdocker").join("worktrees"),
        project_root.join(".agentdocker"),
    ] {
        let canon = project::canonical(&default_dir);
        if !dir_candidates.contains(&canon) {
            dir_candidates.push(canon);
        }
    }
    dir_candidates.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dir_candidates.dedup();

    let mut predicted_removed_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for dir in &dir_candidates {
        if *dir == git_worktrees_dir && !ledger_made_set.contains(&git_worktrees_dir) {
            continue;
        }
        if !dir.exists() || !dir.is_dir() {
            continue;
        }
        if preview {
            if *dir == git_worktrees_dir {
                let remaining_admins = scan_admin_worktrees(&common_git).into_iter().any(|a| {
                    a.checkout.as_ref().is_none_or(|c| {
                        !removed.worktrees.contains(c) && !removed.pruned_worktrees.contains(c)
                    })
                });
                let has_non_dir = std::fs::read_dir(dir)
                    .ok()
                    .map(|entries| {
                        entries.flatten().any(|entry| {
                            !std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir())
                        })
                    })
                    .unwrap_or(true);
                if !remaining_admins && !has_non_dir {
                    predicted_removed_dirs.insert(dir.clone());
                    removed.dirs.push(dir.clone());
                }
            } else {
                let has_kept_inside = kept_worktrees.iter().any(|wt| wt.starts_with(dir));
                let has_other_entries = std::fs::read_dir(dir)
                    .ok()
                    .map(|entries| {
                        entries.flatten().any(|entry| {
                            let p = project::canonical(&entry.path());
                            !removed.worktrees.contains(&p) && !predicted_removed_dirs.contains(&p)
                        })
                    })
                    .unwrap_or(true);
                if !has_kept_inside && !has_other_entries {
                    predicted_removed_dirs.insert(dir.clone());
                    removed.dirs.push(dir.clone());
                }
            }
        } else if std::fs::remove_dir(dir).is_ok() {
            removed.dirs.push(dir.clone());
        }
    }

    // -------------------------------------------------------------------------
    // Step 2: `.git/info/exclude` second (guarded by folder absence)
    // -------------------------------------------------------------------------
    let exclude_path = info_dir.join("exclude");
    let exclude_before = snapshot_file(&exclude_path);
    let mut exclude_after = None;
    let mut remaining_exclude_rules: Vec<String> = Vec::new();

    if let Ok(current_exclude) = std::fs::read_to_string(&exclude_path) {
        let recorded_rules = ledger_opt
            .as_ref()
            .and_then(|l| l.exclude.as_ref())
            .map(|e| e.rules.as_slice())
            .unwrap_or(&[]);
        let (comment_present, found_rules) =
            extract_exclude_rules(&current_exclude, recorded_rules);
        if comment_present || !found_rules.is_empty() {
            let mut removable_rules = Vec::new();
            let mut kept_rules = Vec::new();
            for rule in &found_rules {
                let folder_exists = match unescape_exclude_rule(rule) {
                    Some(rel) => {
                        let folder = project::canonical(&project_root.join(&rel));
                        if preview {
                            std::fs::symlink_metadata(&folder).is_ok()
                                && !predicted_removed_dirs.contains(&folder)
                        } else {
                            std::fs::symlink_metadata(&folder).is_ok()
                        }
                    }
                    None => true,
                };
                if folder_exists {
                    kept_rules.push(rule.clone());
                    kept.push(format!(
                        "info/exclude rule {rule} kept: its folder still exists in the repository"
                    ));
                } else {
                    removable_rules.push(rule.clone());
                }
            }
            remaining_exclude_rules = kept_rules.clone();

            let edit_res = remove_exclude_rules(
                &current_exclude,
                &removable_rules,
                &kept_rules,
                ledger_opt.as_ref().and_then(|l| l.exclude.as_ref()),
            );
            if edit_res.ambiguous_newline_kept {
                kept.push(
                    "info/exclude: kept trailing newline before removed block (unrecorded repository; original newline unknown)"
                        .to_owned(),
                );
            }
            match edit_res.edit {
                ExcludeEdit::Unchanged => {}
                ExcludeEdit::DeleteFile => {
                    if !preview {
                        match std::fs::remove_file(&exclude_path) {
                            Ok(()) => {
                                removed.exclude_rules = edit_res.removed_rules;
                                removed.exclude_comment = edit_res.comment_removed;
                                removed.exclude_deleted = true;
                                if ledger_made_set.contains(&info_dir)
                                    && std::fs::remove_dir(&info_dir).is_ok()
                                {
                                    removed.dirs.push(info_dir.clone());
                                }
                            }
                            Err(e) => {
                                remaining_exclude_rules = found_rules.clone();
                                kept.push(format!(
                                    "info/exclude kept: cannot remove {}: {e}",
                                    exclude_path.display()
                                ));
                            }
                        }
                    } else {
                        removed.exclude_rules = edit_res.removed_rules;
                        removed.exclude_comment = edit_res.comment_removed;
                        removed.exclude_deleted = true;
                        if ledger_made_set.contains(&info_dir) {
                            let other_in_info = std::fs::read_dir(&info_dir)
                                .ok()
                                .map(|entries| {
                                    entries.flatten().any(|e| e.file_name() != "exclude")
                                })
                                .unwrap_or(true);
                            if !other_in_info {
                                removed.dirs.push(info_dir.clone());
                            }
                        }
                    }
                }
                ExcludeEdit::Write(new_text) => {
                    if !preview {
                        let mode_bits = file_mode(&exclude_path);
                        match write_preserving_mode(&exclude_path, &new_text, mode_bits) {
                            Ok(()) => {
                                removed.exclude_rules = edit_res.removed_rules;
                                removed.exclude_comment = edit_res.comment_removed;
                                exclude_after = snapshot_file(&exclude_path);
                            }
                            Err(e) => {
                                remaining_exclude_rules = found_rules.clone();
                                kept.push(format!("info/exclude kept: {e}"));
                            }
                        }
                    } else {
                        removed.exclude_rules = edit_res.removed_rules;
                        removed.exclude_comment = edit_res.comment_removed;
                    }
                }
            }
        }
    } else if !exclude_path.exists() && ledger_made_set.contains(&info_dir) && info_dir.is_dir() {
        if preview {
            let empty = std::fs::read_dir(&info_dir)
                .ok()
                .is_some_and(|mut entries| entries.next().is_none());
            if empty {
                removed.dirs.push(info_dir.clone());
            }
        } else if std::fs::remove_dir(&info_dir).is_ok() {
            removed.dirs.push(info_dir.clone());
        }
    }

    // -------------------------------------------------------------------------
    // Step 3: Shared witness hook third (guarded by no remaining witnessed worktrees)
    // -------------------------------------------------------------------------
    let hook_path = hooks_dir.join("post-commit");
    let chained_path = hooks_dir.join(WITNESS_HOOK_CHAINED);
    let lock_file = hooks_dir.join(WITNESS_HOOK_LOCK);

    let remaining_witnessed = if preview {
        scan_admin_worktrees(&common_git)
            .into_iter()
            .filter(|a| a.witnessed)
            .filter(|a| {
                a.checkout.as_ref().is_none_or(|c| {
                    !removed.worktrees.contains(c) && !removed.pruned_worktrees.contains(c)
                })
            })
            .count()
    } else {
        scan_admin_worktrees(&common_git)
            .into_iter()
            .filter(|a| a.witnessed)
            .count()
    };

    let hook_before = snapshot_file(&hook_path);
    let chained_before = snapshot_file(&chained_path);

    let mut hook_kept_in_ledger = false;
    let hook_footprint = match inspect_witness_hook(&common_git) {
        Ok(fp) => fp,
        Err(why) => {
            hook_kept_in_ledger = true;
            kept.push(format!("post-commit witness hook kept: {why}"));
            None
        }
    };
    if remaining_witnessed > 0 {
        if hook_footprint.is_some() {
            hook_kept_in_ledger = true;
            kept.push(format!(
                "post-commit witness hook kept: {remaining_witnessed} witnessed worktree(s) still present"
            ));
        }
    } else if let Some(fp) = hook_footprint {
        if preview {
            if fp.hook_present && fp.hook_is_ours {
                removed.hook_removed = true;
                if fp.chained_present {
                    match read_bounded_bytes(&chained_path, MAX_HOOK_BYTES) {
                        Ok(bytes) => {
                            let chained_is_ours = bytes.is_some_and(|b| contains_hook_mark(&b));
                            if chained_is_ours {
                                removed.hook_removed = false;
                                hook_kept_in_ledger = true;
                                kept.push(format!(
                                    "post-commit hook kept: {} also carries AgentDocker's mark",
                                    chained_path.display()
                                ));
                            } else {
                                removed.hook_restored_from_chained = true;
                            }
                        }
                        Err(why) => {
                            removed.hook_removed = false;
                            hook_kept_in_ledger = true;
                            kept.push(format!("post-commit hook kept: {why}"));
                        }
                    }
                }
            } else if fp.hook_present && !fp.hook_is_ours {
                hook_kept_in_ledger = true;
                kept.push(format!(
                    "post-commit hook kept: {} is not AgentDocker's witness hook",
                    hook_path.display()
                ));
            } else if !fp.hook_present && fp.chained_present {
                match read_bounded_bytes(&chained_path, MAX_HOOK_BYTES) {
                    Ok(bytes) => {
                        let chained_is_ours = bytes.is_some_and(|b| contains_hook_mark(&b));
                        if !chained_is_ours {
                            removed.hook_restored_from_chained = true;
                        } else {
                            hook_kept_in_ledger = true;
                            kept.push(format!(
                                "{} carries AgentDocker's mark; kept for inspection",
                                chained_path.display()
                            ));
                        }
                    }
                    Err(why) => {
                        hook_kept_in_ledger = true;
                        kept.push(format!("post-commit hook kept: {why}"));
                    }
                }
            }
            if !hook_kept_in_ledger {
                removed.hook_temps = fp.stale_temps;
                if fp.lock_present {
                    removed.hook_lock_removed = true;
                }
                if ledger_made_set.contains(&hooks_dir) && !removed.hook_restored_from_chained {
                    let other_in_hooks = std::fs::read_dir(&hooks_dir)
                        .ok()
                        .map(|entries| {
                            entries.flatten().any(|e| {
                                let name = e.file_name();
                                let s = name.to_string_lossy();
                                s != "post-commit"
                                    && s != WITNESS_HOOK_CHAINED
                                    && s != WITNESS_HOOK_LOCK
                                    && !s.starts_with(WITNESS_HOOK_NEW_PREFIX)
                            })
                        })
                        .unwrap_or(true);
                    if !other_in_hooks {
                        removed.dirs.push(hooks_dir.clone());
                    }
                }
            }
        } else {
            match hook_lock(&hooks_dir) {
                Err(why) => {
                    hook_kept_in_ledger = true;
                    kept.push(format!("post-commit witness hook kept: {why}"));
                }
                Ok(_hlock) => {
                    let hook_meta = std::fs::symlink_metadata(&hook_path).ok();
                    let hook_exists = hook_meta.is_some();
                    let chained_exists = std::fs::symlink_metadata(&chained_path).is_ok();
                    let hook_read = match hook_meta {
                        Some(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                            read_bounded_bytes(&hook_path, MAX_HOOK_BYTES)
                                .map(|b| b.is_some_and(|bytes| contains_hook_mark(&bytes)))
                        }
                        _ => Ok(false),
                    };
                    let chained_read = if chained_exists {
                        read_bounded_bytes(&chained_path, MAX_HOOK_BYTES)
                            .map(|b| b.is_some_and(|bytes| contains_hook_mark(&bytes)))
                    } else {
                        Ok(false)
                    };
                    match (hook_read, chained_read) {
                        (Err(why), _) | (_, Err(why)) => {
                            hook_kept_in_ledger = true;
                            kept.push(format!("post-commit witness hook kept: {why}"));
                        }
                        (Ok(hook_is_ours), Ok(chained_is_ours)) => {
                            if hook_exists && hook_is_ours {
                                if chained_exists {
                                    if chained_is_ours {
                                        hook_kept_in_ledger = true;
                                        kept.push(format!(
                                            "post-commit hook kept: {} also carries AgentDocker's mark",
                                            chained_path.display()
                                        ));
                                    } else {
                                        // Rename restores symlinks as symlinks and preserves original mode.
                                        match std::fs::rename(&chained_path, &hook_path) {
                                            Ok(()) => {
                                                removed.hook_removed = true;
                                                removed.hook_restored_from_chained = true;
                                            }
                                            Err(e) => {
                                                hook_kept_in_ledger = true;
                                                kept.push(format!(
                                                    "post-commit hook kept: cannot restore {} to {}: {e}",
                                                    chained_path.display(),
                                                    hook_path.display()
                                                ));
                                            }
                                        }
                                    }
                                } else {
                                    match std::fs::remove_file(&hook_path) {
                                        Ok(()) => removed.hook_removed = true,
                                        Err(e) => {
                                            hook_kept_in_ledger = true;
                                            kept.push(format!(
                                                "post-commit hook kept: cannot remove {}: {e}",
                                                hook_path.display()
                                            ));
                                        }
                                    }
                                }
                            } else if hook_exists && !hook_is_ours {
                                hook_kept_in_ledger = true;
                                kept.push(format!(
                                    "post-commit hook kept: {} was replaced and is not AgentDocker's",
                                    hook_path.display()
                                ));
                            } else if !hook_exists && chained_exists {
                                if chained_is_ours {
                                    hook_kept_in_ledger = true;
                                    kept.push(format!(
                                        "{} carries AgentDocker's mark; kept for inspection",
                                        chained_path.display()
                                    ));
                                } else {
                                    match std::fs::rename(&chained_path, &hook_path) {
                                        Ok(()) => removed.hook_restored_from_chained = true,
                                        Err(e) => {
                                            hook_kept_in_ledger = true;
                                            kept.push(format!(
                                                "post-commit hook kept: cannot restore {} to {}: {e}",
                                                chained_path.display(),
                                                hook_path.display()
                                            ));
                                        }
                                    }
                                }
                            }

                            if !hook_kept_in_ledger {
                                for temp in fp.stale_temps {
                                    if std::fs::symlink_metadata(&temp).is_ok_and(|m| m.is_file())
                                        && std::fs::remove_file(&temp).is_ok()
                                    {
                                        removed.hook_temps.push(temp);
                                    }
                                }
                                // Unlink `post-commit.agentdocker-lock` LAST while still holding `_hlock`,
                                // then drop `_hlock` (preventing races with any installer).
                                if std::fs::symlink_metadata(&lock_file).is_ok()
                                    && std::fs::remove_file(&lock_file).is_ok()
                                {
                                    removed.hook_lock_removed = true;
                                }
                            }
                        }
                    }
                    drop(_hlock);

                    if !hook_kept_in_ledger
                        && ledger_made_set.contains(&hooks_dir)
                        && std::fs::remove_dir(&hooks_dir).is_ok()
                    {
                        removed.dirs.push(hooks_dir.clone());
                    }
                }
            }
        }
    } else if !hook_kept_in_ledger && ledger_made_set.contains(&hooks_dir) && hooks_dir.is_dir() {
        if preview {
            let empty = std::fs::read_dir(&hooks_dir)
                .ok()
                .is_some_and(|mut entries| entries.next().is_none());
            if empty {
                removed.dirs.push(hooks_dir.clone());
            }
        } else if std::fs::remove_dir(&hooks_dir).is_ok() {
            removed.dirs.push(hooks_dir.clone());
        }
    }

    // -------------------------------------------------------------------------
    // Step 4: Crash probe files (`.agentdocker-mount-*`, `.agentdocker-probe-*`)
    // -------------------------------------------------------------------------
    let probes = discover_probes(&project_root, &common_git);
    let now = SystemTime::now();
    for probe in probes {
        match &mode {
            CleanMode::Online {
                container_transport_live: true,
                ..
            } => {
                kept.push(format!(
                    "probe {} kept: a container transport for this project is live",
                    probe.display()
                ));
            }
            CleanMode::Online {
                container_transport_live: false,
                ..
            } => {
                if preview || std::fs::remove_file(&probe).is_ok() {
                    removed.probes.push(probe);
                }
            }
            CleanMode::Offline { probe_min_age } => {
                let old_enough = std::fs::symlink_metadata(&probe)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .is_some_and(|age| age >= *probe_min_age);
                if !old_enough {
                    kept.push(format!(
                        "probe {} kept offline: newer than {}m (may be in use)",
                        probe.display(),
                        probe_min_age.as_secs() / 60
                    ));
                } else if preview || std::fs::remove_file(&probe).is_ok() {
                    removed.probes.push(probe);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Step 5: Update repository ledger (under held lock) & persist final receipt
    // -------------------------------------------------------------------------
    if !preview
        && let Some(ref mut ledger) = ledger_opt
        && let Some(lock) = ledger_lock
    {
        for p in &cleaned_worktree_paths {
            ledger.remove_worktree(p);
        }
        ledger.made_dirs.retain(|d| {
            let canon = project::canonical(d);
            !removed.dirs.contains(&canon) && canon.exists()
        });
        if remaining_exclude_rules.is_empty()
            && (removed.exclude_deleted || !exclude_path.exists() || removed.exclude_comment)
        {
            ledger.exclude = None;
        } else if let Some(exc) = &mut ledger.exclude {
            exc.rules = remaining_exclude_rules;
        }
        if !hook_kept_in_ledger
            && (removed.hook_removed || removed.hook_restored_from_chained || !hook_path.exists())
        {
            ledger.witness_hook = None;
        }
        if let Err(why) = write_ledger_locked(home, &common_git, ledger, lock) {
            kept.push(format!("repository ledger could not be updated: {why}"));
        }
    }

    if removed.is_empty() && kept.is_empty() {
        notes.push("Nothing of AgentDocker's was present in this repository.".to_owned());
    }

    let receipt = RepoCleanReceipt {
        format: RECEIPT_FORMAT,
        id: receipt_id,
        phase: if preview {
            RepoCleanPhase::Prepared
        } else {
            RepoCleanPhase::Applied
        },
        project_root,
        common_git,
        created_at,
        applied_at: (!preview).then(Utc::now),
        offline,
        removed,
        kept,
        notes,
        exclude_before,
        exclude_after,
        hook_before,
        chained_before,
        setup_plan_id: None,
    };
    save_receipt(home, &receipt)?;

    Ok(CleanExecution {
        receipt,
        cleaned_worktree_paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::repo::{LEDGER_FORMAT, WorktreeRecord};

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let out = std::process::Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", null_cfg)
            .env("GIT_CONFIG_SYSTEM", null_cfg)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q", "-b", "main"]);
        git_ok(dir, &["config", "user.email", "test@example.invalid"]);
        git_ok(dir, &["config", "user.name", "Tester"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git_ok(dir, &["add", "README.md"]);
        git_ok(dir, &["commit", "-qm", "initial"]);
    }

    #[test]
    fn ledger_round_trip_and_newer_format_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let (root, common) = resolve_repo(&repo).unwrap();

        let lock = acquire_lock(&home, &common, Duration::from_secs(2)).unwrap();
        update_ledger_locked(&home, &common, &root, &lock, |ledger| {
            ledger.record_dir(root.join(".agentdocker"));
            ledger.record_exclude(true, false, "/.agentdocker/worktrees/".to_owned());
            ledger.record_witness_hook(true);
            ledger.record_worktree(WorktreeRecord {
                path: root.join(".agentdocker/worktrees/a"),
                branch: Some("agent/a".to_owned()),
                start_head: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
                created_at: Utc::now(),
            });
        })
        .unwrap();
        drop(lock);

        let loaded = read_ledger(&home, &common).unwrap().expect("ledger exists");
        assert_eq!(loaded.format, LEDGER_FORMAT);
        assert_eq!(loaded.worktrees.len(), 1);
        assert!(!loaded.exclude.as_ref().unwrap().had_trailing_newline);
        assert!(loaded.witness_hook.as_ref().unwrap().chained_existed);

        // Newer format must be refused loudly rather than silently clobbered.
        let path = ledger_path(&home, &common);
        std::fs::write(
            &path,
            serde_json::json!({
                "format": LEDGER_FORMAT + 1,
                "common_git": common,
                "project_root": root
            })
            .to_string(),
        )
        .unwrap();
        assert!(read_ledger(&home, &common).is_err());
    }

    #[test]
    fn offline_probe_age_bound_keeps_fresh_and_removes_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let (root, common) = resolve_repo(&repo).unwrap();

        let fresh = root.join(".agentdocker-mount-fresh");
        let stale = root.join(".agentdocker-probe-stale");
        std::fs::write(&fresh, b"x").unwrap();
        std::fs::write(&stale, b"y").unwrap();
        let old_time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        filetime::set_file_mtime(&stale, old_time).unwrap();

        let lock = acquire_lock(&home, &common, Duration::from_secs(2)).unwrap();
        let res = execute_clean(
            &home,
            &root,
            &common,
            CleanMode::Offline {
                probe_min_age: OFFLINE_PROBE_MIN_AGE,
            },
            false,
            None,
            Some(&lock),
        )
        .unwrap();
        drop(lock);

        assert!(fresh.exists(), "fresh probe must stay offline");
        assert!(
            !stale.exists(),
            "stale probe (>10m) must be removed offline"
        );
        assert_eq!(res.receipt.removed.probes, vec![stale]);
        assert!(
            res.receipt
                .kept
                .iter()
                .any(|k| k.contains(".agentdocker-mount-fresh")),
            "kept should name fresh probe: {:?}",
            res.receipt.kept
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_chained_hook_is_restored_as_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let (root, common) = resolve_repo(&repo).unwrap();

        let target_script = tmp.path().join("real-post-commit");
        std::fs::write(&target_script, "#!/bin/sh\necho custom\n").unwrap();

        let hooks = common.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-commit");
        let chained = hooks.join(WITNESS_HOOK_CHAINED);
        symlink(&target_script, &chained).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\n{WITNESS_HOOK_MARK}\nexit 0\n")).unwrap();

        let lock = acquire_lock(&home, &common, Duration::from_secs(2)).unwrap();
        let res = execute_clean(
            &home,
            &root,
            &common,
            CleanMode::Offline {
                probe_min_age: OFFLINE_PROBE_MIN_AGE,
            },
            false,
            None,
            Some(&lock),
        )
        .unwrap();
        drop(lock);

        assert!(res.receipt.removed.hook_removed);
        assert!(res.receipt.removed.hook_restored_from_chained);
        assert!(!chained.exists());
        let meta = std::fs::symlink_metadata(&hook).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "restored chained hook must remain a symlink"
        );
        assert_eq!(std::fs::read_link(&hook).unwrap(), target_script);
        assert!(!hooks.join(WITNESS_HOOK_LOCK).exists());
    }

    /// An I/O failure in a later clean step (e.g. step 3 hook lock failure)
    /// must be recorded in `kept` rather than aborting before the final
    /// `Applied` receipt is saved, so earlier removals (step 1 worktrees and
    /// branches) are faithfully recorded in the receipt and ledger.
    #[test]
    fn step_io_error_preserves_earlier_removed_worktrees_in_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let (root, common) = resolve_repo(&repo).unwrap();

        let wt_dir = root.join(".agentdocker/worktrees");
        std::fs::create_dir_all(&wt_dir).unwrap();
        let wt = wt_dir.join("w1");
        git_ok(
            &root,
            &["worktree", "add", "-b", "agent/w1", &wt.to_string_lossy()],
        );
        let wt_canon = project::canonical(&wt);

        // Install an AgentDocker witness hook, and sabotage its lock path with
        // a directory so step 3's `hook_lock` fails with an I/O error.
        let hooks = common.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(
            hooks.join("post-commit"),
            format!("#!/bin/sh\n{WITNESS_HOOK_MARK}\nexit 0\n"),
        )
        .unwrap();
        std::fs::create_dir_all(hooks.join(WITNESS_HOOK_LOCK)).unwrap();

        let lock = acquire_lock(&home, &common, Duration::from_secs(2)).unwrap();
        update_ledger_locked(&home, &common, &root, &lock, |ledger| {
            ledger.record_dir(root.join(".agentdocker"));
            ledger.record_dir(wt_dir.clone());
            ledger.record_witness_hook(false);
            ledger.record_worktree(WorktreeRecord {
                path: wt_canon.clone(),
                branch: Some("agent/w1".to_owned()),
                start_head: None,
                created_at: Utc::now(),
            });
        })
        .unwrap();

        let res = execute_clean(
            &home,
            &root,
            &common,
            CleanMode::Online {
                busy_worktrees: std::collections::HashMap::new(),
                extra_witnessed: Vec::new(),
                container_transport_live: false,
            },
            false,
            None,
            Some(&lock),
        )
        .expect("clean must save partial progress instead of failing");
        drop(lock);

        assert_eq!(res.receipt.phase, RepoCleanPhase::Applied);
        assert_eq!(res.receipt.removed.worktrees, vec![wt_canon.clone()]);
        assert_eq!(res.receipt.removed.branches, vec!["agent/w1".to_owned()]);
        assert_eq!(res.cleaned_worktree_paths, vec![wt_canon]);
        assert!(!wt.exists(), "clean worktree must have been removed");
        assert!(
            res.receipt
                .kept
                .iter()
                .any(|k| k.contains("post-commit witness hook kept")),
            "step 3 error must be recorded in kept: {:?}",
            res.receipt.kept
        );

        let persisted = load_receipt(&home, &res.receipt.id).unwrap();
        assert_eq!(persisted.phase, RepoCleanPhase::Applied);
        assert_eq!(persisted.removed.worktrees.len(), 1);

        let ledger = read_ledger(&home, &common).unwrap().expect("ledger exists");
        assert!(
            ledger.worktrees.is_empty(),
            "removed worktree must be cleared from ledger"
        );
        assert!(
            ledger.witness_hook.is_some(),
            "kept witness hook must remain in ledger"
        );
    }
}
