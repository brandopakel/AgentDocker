//! Bounded, read-only metadata reader for `<home>/setup/` receipts.
//!
//! Setup receipts contain private before/after configuration snapshots. This
//! reader deserializes only the public lifecycle metadata needed by `agentd`
//! (`runtimes`) and `agentdocker setup --health`, skips private snapshot fields
//! without allocating them, never follows symlinks, and never creates
//! `<home>/setup/`.

use std::cmp::Reverse;
use std::io::{self, Read};
use std::path::Path;
use std::time::SystemTime;

use agentdocker_core::runtime::RuntimeInfo;
use agentdocker_core::setup::{Phase, ReceiptSummary, is_auxiliary, latest_unfinished};
use serde::Deserialize;
use serde::de::IgnoredAny;

const MAX_DIR_ENTRIES: usize = 4096;
const MAX_RECEIPTS: usize = 100;
const MAX_RECEIPT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct RawReceipt {
    format: u32,
    id: String,
    phase: Phase,
    #[serde(default)]
    executable: Option<IgnoredAny>,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    changes: Vec<RawStep>,
    #[serde(default)]
    delegated: Vec<RawStep>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    next_command: Option<String>,
}

#[derive(Deserialize)]
struct RawStep {
    runtime: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    removal: bool,
}

fn check_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::dirs::check_private_dir(dir)
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::other("setup receipt directory is invalid"));
        }
        Ok(())
    }
}

fn open_receipt(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        crate::dirs::open_private_snapshot(path)
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::other("setup receipt must be a regular file"));
        }
        std::fs::OpenOptions::new().read(true).open(path)
    }
}

fn read_summary(path: &Path, stem: &str) -> Option<ReceiptSummary> {
    let file = open_receipt(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RECEIPT_BYTES {
        return None;
    }
    let raw: RawReceipt = serde_json::from_reader(file.take(MAX_RECEIPT_BYTES)).ok()?;
    if raw.id != stem {
        return None;
    }
    let any_removal =
        raw.changes.iter().any(|c| c.removal) || raw.delegated.iter().any(|d| d.removal);
    if !(raw.format == 2 || (raw.format == 1 && !any_removal)) {
        return None;
    }
    if raw.phase == Phase::Refused
        && !(raw.format == 2 && raw.changes.is_empty() && raw.delegated.is_empty())
    {
        return None;
    }
    if raw.phase != Phase::Refused && raw.executable.is_none() {
        return None;
    }

    let mut change_runtimes = Vec::new();
    for step in raw.changes.iter().chain(raw.delegated.iter()) {
        if !change_runtimes
            .iter()
            .any(|existing| existing == &step.runtime)
        {
            change_runtimes.push(step.runtime.clone());
        }
    }
    let total_steps = raw.changes.len() + raw.delegated.len();
    let removal = total_steps > 0
        && raw.changes.iter().all(|c| c.removal)
        && raw.delegated.iter().all(|d| d.removal);
    let auxiliary = is_auxiliary(
        raw.changes
            .iter()
            .map(|c| (c.runtime.as_str(), c.channel.as_str())),
        !raw.delegated.is_empty(),
        raw.notes.iter().map(String::as_str),
    );

    Some(ReceiptSummary {
        id: raw.id,
        phase: raw.phase,
        targets: raw.targets,
        change_runtimes,
        removal,
        auxiliary,
        reason: raw.reason,
        next_command: raw.next_command,
    })
}

/// Read up to 100 valid setup receipt summaries from `setup_dir`, newest first.
///
/// Missing, unreadable, symlinked, oversized, or corrupt entries are skipped;
/// `setup_dir` is never created.
pub fn read_summaries(setup_dir: &Path) -> Vec<ReceiptSummary> {
    if check_dir(setup_dir).is_err() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(setup_dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(Option<SystemTime>, String, std::path::PathBuf)> = Vec::new();
    for entry in entries.take(MAX_DIR_ENTRIES).flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if !uuid::Uuid::parse_str(stem).is_ok_and(|u| u.to_string() == stem) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_RECEIPT_BYTES {
            continue;
        }
        candidates.push((meta.modified().ok(), stem.to_owned(), path));
    }
    candidates.sort_by(|a, b| {
        Reverse(&a.0)
            .cmp(&Reverse(&b.0))
            .then_with(|| b.1.cmp(&a.1))
    });

    let mut summaries = Vec::new();
    for (_, stem, path) in candidates {
        if let Some(summary) = read_summary(&path, &stem) {
            summaries.push(summary);
            if summaries.len() == MAX_RECEIPTS {
                break;
            }
        }
    }
    summaries
}

/// Populate `unfinished_setup` on each runtime in `runtimes` from `setup_dir`.
pub fn attach_unfinished_setup(runtimes: &mut [RuntimeInfo], setup_dir: &Path) {
    let summaries = read_summaries(setup_dir);
    for runtime in runtimes {
        runtime.unfinished_setup = latest_unfinished(&summaries, runtime);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::runtime::{Wiring, support_of};
    use agentdocker_core::setup::WriteState;
    use serde_json::json;
    use std::time::Duration;

    fn write_private_json(dir: &Path, id: &str, value: &serde_json::Value) -> std::path::PathBuf {
        let path = dir.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn make_setup_dir(tmp: &Path) -> std::path::PathBuf {
        let dir = tmp.join("setup");
        crate::dirs::secure_state_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_directory_returns_empty_without_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("setup");
        assert!(read_summaries(&missing).is_empty());
        assert!(!missing.exists(), "reader must stay strictly read-only");
    }

    #[test]
    fn skips_symlinks_corrupt_json_mismatched_ids_and_invalid_refusals() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_setup_dir(tmp.path());

        let good_id = uuid::Uuid::new_v4().to_string();
        write_private_json(
            &dir,
            &good_id,
            &json!({
                "format": 2,
                "id": good_id,
                "phase": "refused",
                "targets": ["claude-code"],
                "changes": [],
                "delegated": [],
                "notes": [],
                "reason": "Claude Code CLI is needed",
                "next_command": "agentdocker setup claude-code --preview"
            }),
        );

        // Corrupt JSON
        let corrupt_id = uuid::Uuid::new_v4().to_string();
        std::fs::write(dir.join(format!("{corrupt_id}.json")), "{not json").unwrap();

        // Mismatched id
        let wrong_id = uuid::Uuid::new_v4().to_string();
        write_private_json(
            &dir,
            &wrong_id,
            &json!({
                "format": 2,
                "id": uuid::Uuid::new_v4().to_string(),
                "phase": "refused",
                "changes": [],
                "delegated": [],
                "notes": []
            }),
        );

        // Refused receipt with non-empty changes is invalid
        let bad_refused = uuid::Uuid::new_v4().to_string();
        write_private_json(
            &dir,
            &bad_refused,
            &json!({
                "format": 2,
                "id": bad_refused,
                "phase": "refused",
                "changes": [{"runtime": "codex", "channel": "mcp"}],
                "delegated": [],
                "notes": []
            }),
        );

        // Non-UUID filename is ignored
        write_private_json(
            &dir,
            "not-a-uuid",
            &json!({
                "format": 2,
                "id": "not-a-uuid",
                "phase": "refused",
                "changes": [],
                "delegated": [],
                "notes": []
            }),
        );

        // Symlink to an external valid JSON file must never be followed
        #[cfg(unix)]
        {
            let outside_id = uuid::Uuid::new_v4().to_string();
            let outside = tmp.path().join("outside.json");
            std::fs::write(
                &outside,
                serde_json::to_vec(&json!({
                    "format": 2,
                    "id": outside_id,
                    "phase": "refused",
                    "changes": [],
                    "delegated": [],
                    "notes": []
                }))
                .unwrap(),
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside, dir.join(format!("{outside_id}.json"))).unwrap();
        }

        let summaries = read_summaries(&dir);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, good_id);
        assert_eq!(summaries[0].phase, Phase::Refused);
    }

    #[test]
    fn attach_unfinished_setup_orders_newest_first_and_ignores_auxiliary_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_setup_dir(tmp.path());

        let old_refused = uuid::Uuid::new_v4().to_string();
        let p1 = write_private_json(
            &dir,
            &old_refused,
            &json!({
                "format": 2,
                "id": old_refused,
                "phase": "refused",
                "changes": [],
                "delegated": [],
                "notes": [],
                "reason": "Claude Code MCP configuration needs review",
                "next_command": "agentdocker setup claude-code --health"
            }),
        );

        let applying_codex = uuid::Uuid::new_v4().to_string();
        let p2 = write_private_json(
            &dir,
            &applying_codex,
            &json!({
                "format": 1,
                "id": applying_codex,
                "phase": "applying",
                "executable": "/usr/local/bin/agentdocker",
                "targets": ["codex"],
                "changes": [{
                    "runtime": "codex",
                    "channel": "mcp",
                    "path": "/tmp/config.toml",
                    "target": "/tmp/config.toml",
                    "before": "secret_token = \"do-not-leak\"",
                    "after": "secret_token = \"do-not-leak\"\n[mcp_servers.agentdocker]"
                }],
                "delegated": [],
                "notes": [],
                "reason": "write failed mid-apply"
            }),
        );

        let aux_shell = uuid::Uuid::new_v4().to_string();
        let p3 = write_private_json(
            &dir,
            &aux_shell,
            &json!({
                "format": 1,
                "id": aux_shell,
                "phase": "applying",
                "executable": "/usr/local/bin/agentdocker",
                "changes": [{"runtime": "claude-code", "channel": "shell"}],
                "delegated": [],
                "notes": [],
                "reason": "shell failed"
            }),
        );

        let now = SystemTime::now();
        filetime::set_file_mtime(
            &p1,
            filetime::FileTime::from_system_time(now - Duration::from_secs(60)),
        )
        .unwrap();
        filetime::set_file_mtime(
            &p2,
            filetime::FileTime::from_system_time(now - Duration::from_secs(30)),
        )
        .unwrap();
        filetime::set_file_mtime(&p3, filetime::FileTime::from_system_time(now)).unwrap();

        let (claude_tier, claude_missing) = support_of("claude-code");
        let (codex_tier, codex_missing) = support_of("codex");
        let mut runtimes = vec![
            RuntimeInfo {
                name: "claude-code".into(),
                vendor: "Anthropic".into(),
                label: "Claude Code".into(),
                cli: Some("/usr/local/bin/claude".into()),
                mcp: Wiring::Unverified,
                hooks: Wiring::Missing,
                support_tier: claude_tier,
                missing_capabilities: claude_missing,
                ..Default::default()
            },
            RuntimeInfo {
                name: "codex".into(),
                vendor: "OpenAI".into(),
                label: "Codex".into(),
                cli: Some("/usr/local/bin/codex".into()),
                mcp: Wiring::Missing,
                hooks: Wiring::Missing,
                support_tier: codex_tier,
                missing_capabilities: codex_missing,
                ..Default::default()
            },
        ];

        attach_unfinished_setup(&mut runtimes, &dir);

        let claude = runtimes[0]
            .unfinished_setup
            .as_ref()
            .expect("claude refusal");
        assert_eq!(claude.id, old_refused);
        assert_eq!(claude.write_state, WriteState::NeverWritten);

        let codex = runtimes[1]
            .unfinished_setup
            .as_ref()
            .expect("codex applying");
        assert_eq!(codex.id, applying_codex);
        assert_eq!(codex.write_state, WriteState::PartlyWritten);
        assert!(!codex.summary_line().contains("do-not-leak"));
    }

    #[test]
    fn bounds_summaries_to_newest_100_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_setup_dir(tmp.path());
        let base = SystemTime::now() - Duration::from_secs(500);
        let mut newest_id = String::new();
        for index in 0..105u64 {
            let id = uuid::Uuid::new_v4().to_string();
            let path = write_private_json(
                &dir,
                &id,
                &json!({
                    "format": 2,
                    "id": id,
                    "phase": "refused",
                    "changes": [],
                    "delegated": [],
                    "notes": [],
                    "reason": format!("reason {index}")
                }),
            );
            filetime::set_file_mtime(
                &path,
                filetime::FileTime::from_system_time(base + Duration::from_secs(index)),
            )
            .unwrap();
            newest_id = id;
        }
        let summaries = read_summaries(&dir);
        assert_eq!(summaries.len(), MAX_RECEIPTS);
        assert_eq!(summaries[0].id, newest_id);
    }

    #[test]
    fn applied_no_change_shell_plan_is_auxiliary_and_does_not_hide_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_setup_dir(tmp.path());

        let refused_id = uuid::Uuid::new_v4().to_string();
        let p_refused = write_private_json(
            &dir,
            &refused_id,
            &json!({
                "format": 2,
                "id": refused_id,
                "phase": "refused",
                "changes": [],
                "delegated": [],
                "notes": ["Next: `agentdocker setup claude-code --health`"],
                "reason": "Claude Code MCP configuration needs review",
                "next_command": "agentdocker setup claude-code --health"
            }),
        );

        let no_change_shell_id = uuid::Uuid::new_v4().to_string();
        let p_shell = write_private_json(
            &dir,
            &no_change_shell_id,
            &json!({
                "format": 1,
                "id": no_change_shell_id,
                "phase": "applied",
                "executable": "/usr/local/bin/agentdocker",
                "changes": [],
                "delegated": [],
                "notes": ["shell: ~/.zshrc already starts every `claude` with the channel flag; open a new terminal for it to apply"]
            }),
        );

        let now = SystemTime::now();
        filetime::set_file_mtime(
            &p_refused,
            filetime::FileTime::from_system_time(now - Duration::from_secs(60)),
        )
        .unwrap();
        filetime::set_file_mtime(&p_shell, filetime::FileTime::from_system_time(now)).unwrap();

        let summaries = read_summaries(&dir);
        assert_eq!(summaries.len(), 2);
        assert!(
            summaries[0].auxiliary,
            "no-change shell plan must be classified as auxiliary"
        );

        let (tier, missing) = support_of("claude-code");
        let mut runtimes = vec![RuntimeInfo {
            name: "claude-code".into(),
            vendor: "Anthropic".into(),
            label: "Claude Code".into(),
            cli: Some("/usr/local/bin/claude".into()),
            mcp: Wiring::Unverified,
            hooks: Wiring::Missing,
            support_tier: tier,
            missing_capabilities: missing,
            ..Default::default()
        }];
        attach_unfinished_setup(&mut runtimes, &dir);
        assert_eq!(
            runtimes[0].unfinished_setup.as_ref().map(|u| u.id.as_str()),
            Some(refused_id.as_str()),
            "applied no-change --shell plan must not hide an active refusal"
        );
    }
}
