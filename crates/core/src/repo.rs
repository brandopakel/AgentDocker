//! What AgentDocker puts in a git repository, recorded so it can be listed
//! and taken back.
//!
//! Pure data and pure text rules only: no I/O, no clocks, no git subprocesses.
//! The repository ledger (`<home>/repos/<sha256>.json`) and clean receipts
//! (`<home>/repos/receipts/<id>.json`) are receipt files kept in AgentDocker's
//! own home, never inside `.git/`, so recording itself adds nothing to the
//! repository.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Format version of `<home>/repos/<sha256>.json`. A build refuses any newer
/// format rather than dropping fields it does not understand.
pub const LEDGER_FORMAT: u32 = 1;

/// Format version of `<home>/repos/receipts/<id>.json`.
pub const RECEIPT_FORMAT: u32 = 1;

/// The line that marks `<common .git>/hooks/post-commit` as AgentDocker's
/// witness hook across builds.
pub const WITNESS_HOOK_MARK: &str = "# agentdocker: witness hook";

/// The name a pre-existing `post-commit` hook is moved to before our witness
/// hook is installed.
pub const WITNESS_HOOK_CHAINED: &str = "post-commit.agentdocker-chained";

/// The lock file installers take in `<common .git>/hooks`.
pub const WITNESS_HOOK_LOCK: &str = "post-commit.agentdocker-lock";

/// Prefix of temporary files left only if an atomic hook swap crashes.
pub const WITNESS_HOOK_NEW_PREFIX: &str = "post-commit.agentdocker-new.";

/// Comment line written above AgentDocker's worktrees-dir rule in
/// `<common .git>/info/exclude`.
pub const EXCLUDE_COMMENT: &str = "# Checkouts AgentDocker makes for this project's agents.";

/// Prefix of temporary mount-probe files created by container transport checks.
pub const MOUNT_PROBE_PREFIX: &str = ".agentdocker-mount-";

/// Prefix of temporary probe files created by relay checks.
pub const RELAY_PROBE_PREFIX: &str = ".agentdocker-probe-";

/// Exact message shown beside repo-local setup files listed by `agentdocker repo`.
pub const SETUP_REMOVE_HINT: &str = "agentdocker setup --remove takes these out";

/// What AgentDocker recorded putting in one git repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLedger {
    pub format: u32,
    pub common_git: PathBuf,
    pub project_root: PathBuf,
    /// Directories that did not exist before AgentDocker created them (deepest
    /// or arbitrary order; cleaned deepest-first with `remove_dir` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub made_dirs: Vec<PathBuf>,
    /// State of `<common .git>/info/exclude` captured before AgentDocker's
    /// first edit since it was last clean, plus every rule AgentDocker added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<ExcludeRecord>,
    /// Shared witness hook installation state in `<common .git>/hooks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_hook: Option<WitnessHookRecord>,
    /// Linked worktrees AgentDocker created for this repository, including
    /// repositories with `core.hooksPath` where witnessing is skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<WorktreeRecord>,
}

/// Captured state of `<common .git>/info/exclude` when AgentDocker edited it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludeRecord {
    pub existed_before: bool,
    pub had_trailing_newline: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
}

/// Captured state of the shared witness hook installation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitnessHookRecord {
    pub installed: bool,
    pub chained_existed: bool,
}

/// One linked worktree AgentDocker created for a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_head: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl RepoLedger {
    pub fn new(common_git: PathBuf, project_root: PathBuf) -> Self {
        Self {
            format: LEDGER_FORMAT,
            common_git,
            project_root,
            made_dirs: Vec::new(),
            exclude: None,
            witness_hook: None,
            worktrees: Vec::new(),
        }
    }

    /// Parse a ledger JSON document, refusing unknown or newer formats.
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("invalid repository ledger: {e}"))?;
        let format = value
            .get("format")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "repository ledger is missing its format version".to_owned())?;
        if format == 0 || format > u64::from(LEDGER_FORMAT) {
            return Err(format!(
                "repository ledger format {format} is newer than this build supports (format {LEDGER_FORMAT})"
            ));
        }
        serde_json::from_value(value).map_err(|e| format!("invalid repository ledger: {e}"))
    }

    pub fn is_empty(&self) -> bool {
        self.made_dirs.is_empty()
            && self.exclude.is_none()
            && self.witness_hook.is_none()
            && self.worktrees.is_empty()
    }

    pub fn record_dir(&mut self, dir: PathBuf) {
        if !self.made_dirs.contains(&dir) {
            self.made_dirs.push(dir);
        }
    }

    pub fn record_exclude(
        &mut self,
        existed_before: bool,
        had_trailing_newline: bool,
        rule: String,
    ) {
        let entry = self.exclude.get_or_insert_with(|| ExcludeRecord {
            existed_before,
            had_trailing_newline,
            rules: Vec::new(),
        });
        if !entry.rules.contains(&rule) {
            entry.rules.push(rule);
        }
    }

    pub fn record_witness_hook(&mut self, chained_existed: bool) {
        match &mut self.witness_hook {
            Some(existing) => {
                existing.installed = true;
                existing.chained_existed |= chained_existed;
            }
            None => {
                self.witness_hook = Some(WitnessHookRecord {
                    installed: true,
                    chained_existed,
                });
            }
        }
    }

    pub fn record_worktree(&mut self, entry: WorktreeRecord) {
        self.worktrees.retain(|w| w.path != entry.path);
        self.worktrees.push(entry);
    }

    pub fn remove_worktree(&mut self, path: &Path) {
        self.worktrees.retain(|w| w.path != path);
    }
}

/// Turn an escaped anchored directory rule (`/<escaped>/`, as written by
/// `worktrees::exclude_line`) back into a repository-relative path.
/// Returns `None` for anything that is not a rooted single-folder rule or
/// attempts parent traversal.
pub fn unescape_exclude_rule(rule: &str) -> Option<PathBuf> {
    let trimmed = rule.trim();
    let inner = trimmed.strip_prefix('/')?.strip_suffix('/')?;
    if inner.is_empty() {
        return None;
    }
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let next = chars.next()?;
            unescaped.push(next);
        } else {
            unescaped.push(ch);
        }
    }
    let rel = PathBuf::from(&unescaped);
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return None;
    }
    Some(rel)
}

/// Find whether `EXCLUDE_COMMENT` is present in `text` and every AgentDocker
/// exclude rule currently present in `text` (combining ledger `recorded` rules
/// with any `/.../` rule lines directly under `EXCLUDE_COMMENT`).
pub fn extract_exclude_rules(text: &str, recorded: &[String]) -> (bool, Vec<String>) {
    let mut comment_present = false;
    let mut rules = Vec::new();
    let mut after_comment = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed == EXCLUDE_COMMENT {
            comment_present = true;
            after_comment = true;
            continue;
        }
        if after_comment {
            if trimmed.starts_with('/') && trimmed.ends_with('/') && trimmed.len() > 2 {
                if !rules.iter().any(|r| r == trimmed) {
                    rules.push(trimmed.to_owned());
                }
                continue;
            }
            after_comment = false;
        }
        if recorded.iter().any(|r| r.trim() == trimmed) && !rules.iter().any(|r| r == trimmed) {
            rules.push(trimmed.to_owned());
        }
    }
    (comment_present, rules)
}

/// Planned edit to `<common .git>/info/exclude`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExcludeEdit {
    Unchanged,
    Write(String),
    DeleteFile,
}

/// Result of computing AgentDocker's removal from `<common .git>/info/exclude`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludeEditResult {
    pub edit: ExcludeEdit,
    pub removed_rules: Vec<String>,
    pub comment_removed: bool,
    /// True when the repository had no ledger recording `had_trailing_newline`
    /// and a `\n` preceded the removed block at EOF: left intact because it
    /// cannot be distinguished from a trailing newline the person wrote.
    pub ambiguous_newline_kept: bool,
}

/// Remove `removable_rules` (and `EXCLUDE_COMMENT` blocks left with no rules)
/// from `current` (`<common .git>/info/exclude`).
///
/// Rules in `kept_rules` (e.g. a worktrees folder that still holds a kept
/// worktree) stay intact along with the comment introducing them.
pub fn remove_exclude_rules(
    current: &str,
    removable_rules: &[String],
    kept_rules: &[String],
    record: Option<&ExcludeRecord>,
) -> ExcludeEditResult {
    let lines: Vec<&str> = current.split_inclusive('\n').collect();
    if lines.is_empty() {
        return ExcludeEditResult {
            edit: ExcludeEdit::Unchanged,
            removed_rules: Vec::new(),
            comment_removed: false,
            ambiguous_newline_kept: false,
        };
    }

    let mut remove_mask = vec![false; lines.len()];
    let mut removed_rules = Vec::new();
    let mut comment_removed = false;

    // Pass 1: mark every line matching a removable rule.
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if removable_rules.iter().any(|r| r.trim() == trimmed)
            && !kept_rules.iter().any(|k| k.trim() == trimmed)
        {
            remove_mask[idx] = true;
            if !removed_rules.iter().any(|r| r == trimmed) {
                removed_rules.push(trimmed.to_owned());
            }
        }
    }

    // Pass 2: remove any `EXCLUDE_COMMENT` line whose immediately following
    // block has no remaining rule lines (i.e. all rule lines under it were
    // removed, or none were there to begin with and no kept rule follows it).
    for idx in 0..lines.len() {
        if lines[idx].trim() != EXCLUDE_COMMENT {
            continue;
        }
        let mut cursor = idx + 1;
        let mut has_remaining_rule = false;
        while cursor < lines.len() {
            let trimmed = lines[cursor].trim();
            if trimmed.starts_with('/') && trimmed.ends_with('/') && trimmed.len() > 2 {
                if !remove_mask[cursor] {
                    has_remaining_rule = true;
                    break;
                }
                cursor += 1;
            } else {
                break;
            }
        }
        if !has_remaining_rule {
            remove_mask[idx] = true;
            comment_removed = true;
        }
    }

    if !remove_mask.iter().any(|&r| r) {
        return ExcludeEditResult {
            edit: ExcludeEdit::Unchanged,
            removed_rules: Vec::new(),
            comment_removed: false,
            ambiguous_newline_kept: false,
        };
    }

    let first_removed = remove_mask.iter().position(|&r| r).expect("any removed");
    let last_removed = remove_mask.iter().rposition(|&r| r).expect("any removed");
    let anything_before = remove_mask[..first_removed].iter().any(|&r| !r);
    let anything_after = remove_mask[last_removed + 1..].iter().any(|&r| !r);

    let mut out = String::with_capacity(current.len());
    for (idx, line) in lines.iter().enumerate() {
        if !remove_mask[idx] {
            out.push_str(line);
        }
    }

    if out.is_empty() {
        let edit = match record {
            Some(rec) if !rec.existed_before => ExcludeEdit::DeleteFile,
            _ => ExcludeEdit::Write(String::new()),
        };
        return ExcludeEditResult {
            edit,
            removed_rules,
            comment_removed,
            ambiguous_newline_kept: false,
        };
    }

    let mut ambiguous_newline_kept = false;
    if anything_before && !anything_after && out.ends_with('\n') {
        match record {
            Some(rec) if !rec.had_trailing_newline => {
                // Restore the pre-AgentDocker EOF state (`had_trailing_newline`
                // records the file before AgentDocker's first edit; if the user
                // added a trailing newline later, trimming it changes no git
                // semantics).
                out.pop();
            }
            Some(_) => {}
            None => {
                // Without a ledger, we cannot distinguish a `\n` we prepended
                // from one the person originally had at EOF.
                ambiguous_newline_kept = true;
            }
        }
    }

    let edit = if out == current {
        ExcludeEdit::Unchanged
    } else {
        ExcludeEdit::Write(out)
    };
    ExcludeEditResult {
        edit,
        removed_rules,
        comment_removed,
        ambiguous_newline_kept,
    }
}

/// Phase of a repository clean receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoCleanPhase {
    Prepared,
    Applying,
    Applied,
}

/// Private before/after file snapshot stored inside a receipt (never printed
/// or returned in public views).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// Summary of what a clean removed (or would remove in preview).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCleanRemoved {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_worktrees: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_comment: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_deleted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hook_removed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hook_restored_from_chained: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hook_lock_removed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_temps: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<PathBuf>,
}

impl RepoCleanRemoved {
    pub fn is_empty(&self) -> bool {
        self.worktrees.is_empty()
            && self.pruned_worktrees.is_empty()
            && self.branches.is_empty()
            && self.dirs.is_empty()
            && self.exclude_rules.is_empty()
            && !self.exclude_comment
            && !self.exclude_deleted
            && !self.hook_removed
            && !self.hook_restored_from_chained
            && !self.hook_lock_removed
            && self.hook_temps.is_empty()
            && self.probes.is_empty()
    }
}

/// Redacted public report of a repository clean (wire-safe, no file bytes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCleanReport {
    pub id: String,
    pub phase: RepoCleanPhase,
    pub project_root: PathBuf,
    pub common_git: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
    pub removed: RepoCleanRemoved,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_plan_id: Option<String>,
}

/// Private receipt saved at `<home>/repos/receipts/<id>.json` (`0600`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCleanReceipt {
    pub format: u32,
    pub id: String,
    pub phase: RepoCleanPhase,
    pub project_root: PathBuf,
    pub common_git: PathBuf,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
    pub removed: RepoCleanRemoved,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_before: Option<FileSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_after: Option<FileSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_before: Option<FileSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chained_before: Option<FileSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_plan_id: Option<String>,
}

impl RepoCleanReceipt {
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("invalid repo clean receipt: {e}"))?;
        let format = value
            .get("format")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "repo clean receipt is missing its format version".to_owned())?;
        if format == 0 || format > u64::from(RECEIPT_FORMAT) {
            return Err(format!(
                "repo clean receipt format {format} is newer than this build supports (format {RECEIPT_FORMAT})"
            ));
        }
        serde_json::from_value(value).map_err(|e| format!("invalid repo clean receipt: {e}"))
    }

    /// Public redacted view (never exposes private file content snapshots).
    pub fn report(&self) -> RepoCleanReport {
        RepoCleanReport {
            id: self.id.clone(),
            phase: self.phase,
            project_root: self.project_root.clone(),
            common_git: self.common_git.clone(),
            offline: self.offline,
            removed: self.removed.clone(),
            kept: self.kept.clone(),
            notes: self.notes.clone(),
            setup_plan_id: self.setup_plan_id.clone(),
        }
    }
}

/// Witness hook footprint discovered in `<common .git>/hooks`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitnessHookFootprint {
    pub hooks_dir: PathBuf,
    pub hook_present: bool,
    pub hook_is_ours: bool,
    pub chained_present: bool,
    pub lock_present: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_temps: Vec<PathBuf>,
}

impl WitnessHookFootprint {
    pub fn has_footprint(&self) -> bool {
        (self.hook_present && self.hook_is_ours)
            || self.chained_present
            || self.lock_present
            || !self.stale_temps.is_empty()
    }
}

/// `.git/info/exclude` footprint discovered in `<common .git>/info/exclude`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludeFootprint {
    pub path: PathBuf,
    pub comment_present: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
}

impl ExcludeFootprint {
    pub fn has_footprint(&self) -> bool {
        self.comment_present || !self.rules.is_empty()
    }
}

/// One AgentDocker worktree (live or dangling) discovered in a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeFootprint {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub dangling: bool,
    pub witnessed: bool,
    pub in_ledger: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_keep: Option<String>,
}

/// One repo-local setup or `agentfile upgrade` entry found for a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSetupFootprint {
    pub runtime: String,
    pub channel: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    /// True for `agentfile upgrade` receipts: shown with its `--undo` id,
    /// never counted as removable AgentDocker footprint by `repo --leftovers`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_agentfile_upgrade: bool,
    pub hint: String,
}

/// Everything AgentDocker has put in one git repository (`agentdocker repo`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFootprint {
    pub project_root: PathBuf,
    pub common_git: PathBuf,
    pub ledger_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_hook: Option<WitnessHookFootprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<ExcludeFootprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<WorktreeFootprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub made_dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_setup: Vec<RepoSetupFootprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub would_stay: Vec<String>,
}

impl RepoFootprint {
    /// Whether anything removable of AgentDocker's is present in the
    /// repository (`agentdocker repo --leftovers`). An `agentfile upgrade`
    /// receipt is the person's own edit and is never counted here.
    pub fn has_leftovers(&self) -> bool {
        self.witness_hook
            .as_ref()
            .is_some_and(WitnessHookFootprint::has_footprint)
            || self
                .exclude
                .as_ref()
                .is_some_and(ExcludeFootprint::has_footprint)
            || !self.worktrees.is_empty()
            || !self.made_dirs.is_empty()
            || !self.probes.is_empty()
            || self
                .repo_setup
                .iter()
                .any(|entry| !entry.is_agentfile_upgrade)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_rejects_zero_and_newer_formats() {
        let mut ledger = RepoLedger::new(PathBuf::from("/r/.git"), PathBuf::from("/r"));
        ledger.record_dir(PathBuf::from("/r/.agentdocker"));
        let json = serde_json::to_string(&ledger).unwrap();
        assert_eq!(RepoLedger::parse(&json).unwrap(), ledger);

        let newer = json.replace("\"format\":1", "\"format\":2");
        let err = RepoLedger::parse(&newer).unwrap_err();
        assert!(err.contains("format 2"), "{err}");

        let zero = json.replace("\"format\":1", "\"format\":0");
        assert!(RepoLedger::parse(&zero).is_err());

        let missing = r#"{"common_git":"/r/.git","project_root":"/r"}"#;
        assert!(RepoLedger::parse(missing).is_err());
    }

    #[test]
    fn receipt_rejects_newer_format_and_redacts_snapshots_in_report() {
        let receipt = RepoCleanReceipt {
            format: RECEIPT_FORMAT,
            id: "rec-1".into(),
            phase: RepoCleanPhase::Applied,
            project_root: PathBuf::from("/r"),
            common_git: PathBuf::from("/r/.git"),
            created_at: Utc::now(),
            applied_at: Some(Utc::now()),
            offline: false,
            removed: RepoCleanRemoved {
                hook_removed: true,
                ..Default::default()
            },
            kept: Vec::new(),
            notes: Vec::new(),
            exclude_before: Some(FileSnapshot {
                path: PathBuf::from("/r/.git/info/exclude"),
                content: Some("SECRET_EXCLUDE_LINE".into()),
                mode: Some(0o644),
            }),
            exclude_after: None,
            hook_before: None,
            chained_before: None,
            setup_plan_id: None,
        };
        let text = serde_json::to_string(&receipt).unwrap();
        assert_eq!(RepoCleanReceipt::parse(&text).unwrap(), receipt);
        let newer = text.replace("\"format\":1", "\"format\":9");
        assert!(RepoCleanReceipt::parse(&newer).is_err());

        let view = serde_json::to_string(&receipt.report()).unwrap();
        assert!(!view.contains("SECRET_EXCLUDE_LINE"), "{view}");
    }

    #[test]
    fn unescape_exclude_rule_handles_escapes_and_rejects_traversal() {
        assert_eq!(
            unescape_exclude_rule("/.agentdocker/worktrees/"),
            Some(PathBuf::from(".agentdocker/worktrees"))
        );
        assert_eq!(
            unescape_exclude_rule(r"/dir\[1\]/a\*b/"),
            Some(PathBuf::from("dir[1]/a*b"))
        );
        assert_eq!(unescape_exclude_rule("/../escape/"), None);
        assert_eq!(unescape_exclude_rule("no-slashes"), None);
        assert_eq!(unescape_exclude_rule("//"), None);
    }

    #[test]
    fn exclude_removal_restores_exact_bytes_with_ledger_and_leaves_ambiguous_newline_without() {
        let rule = "/.agentdocker/worktrees/".to_owned();

        // 1. Created from scratch -> DeleteFile.
        let fresh = format!("{EXCLUDE_COMMENT}\n{rule}\n");
        let rec_new = ExcludeRecord {
            existed_before: false,
            had_trailing_newline: false,
            rules: vec![rule.clone()],
        };
        let r = remove_exclude_rules(&fresh, std::slice::from_ref(&rule), &[], Some(&rec_new));
        assert_eq!(r.edit, ExcludeEdit::DeleteFile);
        assert!(r.comment_removed);
        assert!(!r.ambiguous_newline_kept);

        // 2. Appended to custom file WITHOUT trailing newline -> exact bytes restored.
        let no_nl = format!("*.local\n{EXCLUDE_COMMENT}\n{rule}\n");
        let rec_no_nl = ExcludeRecord {
            existed_before: true,
            had_trailing_newline: false,
            rules: vec![rule.clone()],
        };
        let r = remove_exclude_rules(&no_nl, std::slice::from_ref(&rule), &[], Some(&rec_no_nl));
        assert_eq!(r.edit, ExcludeEdit::Write("*.local".into()));
        assert!(!r.ambiguous_newline_kept);

        // 3. Appended to custom file WITH trailing newline -> keeps newline.
        let rec_nl = ExcludeRecord {
            existed_before: true,
            had_trailing_newline: true,
            rules: vec![rule.clone()],
        };
        let r = remove_exclude_rules(&no_nl, std::slice::from_ref(&rule), &[], Some(&rec_nl));
        assert_eq!(r.edit, ExcludeEdit::Write("*.local\n".into()));
        assert!(!r.ambiguous_newline_kept);

        // 4. Unrecorded repo -> keeps trailing newline and flags ambiguity.
        let r = remove_exclude_rules(&no_nl, std::slice::from_ref(&rule), &[], None);
        assert_eq!(r.edit, ExcludeEdit::Write("*.local\n".into()));
        assert!(r.ambiguous_newline_kept);

        // 5. Two rules, one kept -> kept rule and comment stay.
        let rule2 = "/custom-wt/".to_owned();
        let two = format!("{EXCLUDE_COMMENT}\n{rule}\n{EXCLUDE_COMMENT}\n{rule2}\n");
        let r = remove_exclude_rules(
            &two,
            std::slice::from_ref(&rule),
            std::slice::from_ref(&rule2),
            None,
        );
        assert_eq!(
            r.edit,
            ExcludeEdit::Write(format!("{EXCLUDE_COMMENT}\n{rule2}\n"))
        );
    }

    #[test]
    fn leftovers_never_counts_agentfile_upgrade_receipts() {
        let mut fp = RepoFootprint {
            project_root: PathBuf::from("/r"),
            common_git: PathBuf::from("/r/.git"),
            ledger_present: false,
            witness_hook: None,
            exclude: None,
            worktrees: Vec::new(),
            made_dirs: Vec::new(),
            probes: Vec::new(),
            repo_setup: vec![RepoSetupFootprint {
                runtime: "agentfile".into(),
                channel: "agentfile".into(),
                path: PathBuf::from("/r/Agentfile.toml"),
                receipt_id: Some("plan-1".into()),
                is_agentfile_upgrade: true,
                hint: "agentdocker setup --undo plan-1".into(),
            }],
            would_stay: Vec::new(),
        };
        assert!(
            !fp.has_leftovers(),
            "agentfile upgrade alone must never trigger repo --leftovers"
        );
        fp.repo_setup.push(RepoSetupFootprint {
            runtime: "git".into(),
            channel: "pre-commit".into(),
            path: PathBuf::from("/r/.git/hooks/pre-commit"),
            receipt_id: None,
            is_agentfile_upgrade: false,
            hint: SETUP_REMOVE_HINT.into(),
        });
        assert!(fp.has_leftovers());
    }
}
