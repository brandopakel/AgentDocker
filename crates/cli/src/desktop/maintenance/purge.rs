//! `agentdocker desktop uninstall --purge`: preview-first full removal of the
//! desktop store, all owned links and user services, temporary files, and
//! verified AgentDocker state home, explicitly reporting everything left behind
//! and why.
#![cfg_attr(windows, allow(dead_code))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentdocker_core::paths;
use agentdocker_host::{dirs, installation, lock, procinfo};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;

use super::super::Layout;
use super::{Entry, Plan, checked_version, remove_owned, service_installed, services, sweep};
use crate::repo::RepoLeftoverSummary;
use crate::service::ownership;

/// An owned user service scheduled for removal during `--purge`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct PurgeService {
    pub(super) kind: &'static str,
    pub(super) label_or_unit: &'static str,
    pub(super) path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) funnel: Option<String>,
}

/// A live AgentDocker process blocking `--purge` (D1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct LiveProcess {
    pub(super) pid: u32,
    pub(super) role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) executable: Option<PathBuf>,
    pub(super) stop_hint: String,
}

const EXTERNAL_PRESERVED: &[&str] = &[
    "OS notification and Automation permissions (macOS TCC; reset in System Settings if desired)",
    "Provider tool transcripts, conversations and user-approved permissions inside Claude Code, Codex and Antigravity",
    "Homebrew-managed formula or cask packages (removed with `brew uninstall`)",
];

struct ServiceScan {
    owned: Vec<PurgeService>,
    retained: Vec<Entry>,
    /// PIDs belonging to owned services scheduled for removal in step 1 (E1).
    owned_service_pids: BTreeSet<u32>,
    /// True when an unrecognized/foreign service exists, so store versions it
    /// might reference must be checked conservatively.
    has_foreign_service: bool,
    /// True when the daemon or connector service is installed (for stop hints).
    daemon_service_installed: bool,
    connector_service_installed: bool,
}

fn scan_services(
    user_home: &Path,
    layout_prefix: &Path,
    state_home: &Path,
    is_default_prefix: bool,
    macos: bool,
    check_loaded_pids: bool,
) -> ServiceScan {
    let canon_prefix = agentdocker_host::project::canonical(layout_prefix);
    let canon_state_home = agentdocker_host::project::canonical(state_home);
    let belongs = |owned: &ownership::OwnedService| -> bool {
        is_default_prefix
            || owned.argv.first().is_some_and(|p| {
                agentdocker_host::project::canonical(Path::new(p)).starts_with(&canon_prefix)
            })
            || agentdocker_host::project::canonical(&owned.home) == canon_state_home
    };
    let mut scan = ServiceScan {
        owned: Vec::new(),
        retained: Vec::new(),
        owned_service_pids: BTreeSet::new(),
        has_foreign_service: false,
        daemon_service_installed: false,
        connector_service_installed: false,
    };

    let daemon_path = if macos {
        user_home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", crate::service::LABEL))
    } else {
        user_home
            .join(".config/systemd/user")
            .join(crate::service::UNIT)
    };
    let connector_path = if macos {
        user_home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", crate::connector::service::LABEL))
    } else {
        user_home
            .join(".config/systemd/user")
            .join(crate::connector::service::UNIT)
    };

    // Daemon service
    match ownership::verify_existing_file(&daemon_path, macos, false) {
        Ok(Some(owned)) if belongs(&owned) => {
            scan.daemon_service_installed = true;
            scan.owned.push(PurgeService {
                kind: "daemon",
                label_or_unit: if macos {
                    crate::service::LABEL
                } else {
                    crate::service::UNIT
                },
                path: daemon_path,
                funnel: None,
            });
            if check_loaded_pids && let Some(pid) = running_service_pid(macos, false) {
                scan.owned_service_pids.insert(pid);
            }
        }
        Ok(Some(_)) | Ok(None) => {}
        Err(_) => {
            if is_default_prefix {
                scan.daemon_service_installed = true;
                scan.has_foreign_service = true;
                scan.retained.push(Entry {
                    path: daemon_path,
                    reason: "unrecognized or edited daemon service definition; preserved",
                });
            }
        }
    }

    // Connector service
    let funnel_desc = agentdocker_host::connector::read_funnel(state_home).map(|r| {
        format!(
            "Tailscale Funnel port {} -> {} (checked before clearing)",
            r.https_port, r.target
        )
    });
    match ownership::verify_existing_file(&connector_path, macos, true) {
        Ok(Some(owned)) if belongs(&owned) => {
            scan.connector_service_installed = true;
            let svc_funnel = funnel_desc.clone().or_else(|| {
                agentdocker_host::connector::read_funnel(&owned.home).map(|r| {
                    format!(
                        "Tailscale Funnel port {} -> {} (checked before clearing)",
                        r.https_port, r.target
                    )
                })
            });
            scan.owned.push(PurgeService {
                kind: "connector",
                label_or_unit: if macos {
                    crate::connector::service::LABEL
                } else {
                    crate::connector::service::UNIT
                },
                path: connector_path,
                funnel: svc_funnel,
            });
            if check_loaded_pids {
                if let Some(pid) = running_service_pid(macos, true) {
                    scan.owned_service_pids.insert(pid);
                }
                for home in [state_home, owned.home.as_path()] {
                    if let Some(serving) = agentdocker_host::connector::serving(home) {
                        // Only exempt serving PID if connector service is actually loaded.
                        if scan.owned_service_pids.contains(&serving.pid)
                            && let Some(tpid) = serving.tunnel.as_ref().and_then(|t| t.pid)
                        {
                            scan.owned_service_pids.insert(tpid);
                        }
                    }
                }
            }
        }
        Ok(Some(_)) | Ok(None) => {
            // No matching connector service file, but check if a stale Funnel record exists.
            if let Some(record) = agentdocker_host::connector::read_funnel(state_home)
                && !record.alive()
            {
                scan.owned.push(PurgeService {
                    kind: "connector",
                    label_or_unit: if macos {
                        crate::connector::service::LABEL
                    } else {
                        crate::connector::service::UNIT
                    },
                    path: agentdocker_host::connector::funnel_path(state_home),
                    funnel: funnel_desc,
                });
            }
        }
        Err(_) => {
            if is_default_prefix {
                scan.connector_service_installed = true;
                scan.has_foreign_service = true;
                scan.retained.push(Entry {
                    path: connector_path,
                    reason: "unrecognized or edited connector service definition; preserved",
                });
            }
        }
    }

    // Homebrew formula service (macOS): owned by Homebrew, never removed here.
    if macos && is_default_prefix {
        let brew_plist = user_home.join("Library/LaunchAgents/homebrew.mxcl.agentdocker.plist");
        if brew_plist.symlink_metadata().is_ok() {
            scan.retained.push(Entry {
                path: brew_plist,
                reason: "managed by Homebrew (`brew services stop agentdocker`); preserved",
            });
        }
    }

    scan
}

/// Ask launchd or systemd for the currently running PID of our daemon or
/// connector service (best effort, bounded by a short timeout so a slow or
/// unavailable user service manager never stalls purge; returns None if not
/// loaded, stopped, or unreachable).
fn running_service_pid(macos: bool, connector: bool) -> Option<u32> {
    const SERVICE_PID_TIMEOUT: Duration = Duration::from_secs(5);
    if macos {
        let uid = crate::service::current_uid_for_service();
        let label = if connector {
            crate::connector::service::LABEL
        } else {
            crate::service::LABEL
        };
        let target = format!("gui/{uid}/{label}");
        let argv = ["launchctl".to_owned(), "print".to_owned(), target];
        let out =
            agentdocker_host::command::run(Path::new("/"), &argv, SERVICE_PID_TIMEOUT).ok()?;
        if !out.success {
            return None;
        }
        for line in out.stdout.lines() {
            if let Some(raw) = line.trim().strip_prefix("pid = ")
                && let Ok(pid) = raw.trim().parse::<u32>()
                && pid > 0
            {
                return Some(pid);
            }
        }
        None
    } else {
        let unit = if connector {
            crate::connector::service::UNIT
        } else {
            crate::service::UNIT
        };
        let argv = [
            "systemctl".to_owned(),
            "--user".to_owned(),
            "show".to_owned(),
            unit.to_owned(),
            "-p".to_owned(),
            "MainPID".to_owned(),
            "--value".to_owned(),
        ];
        let out =
            agentdocker_host::command::run(Path::new("/"), &argv, SERVICE_PID_TIMEOUT).ok()?;
        if !out.success {
            return None;
        }
        out.stdout.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
    }
}

/// Scan running processes for any live AgentDocker binary (other than this
/// purge process itself) that could auto-start `agentd` or write into the
/// store/home during purge (D1 + E1).
#[allow(clippy::too_many_arguments)]
pub(super) fn find_live_processes(
    layout: &Layout,
    state_home: &Path,
    socket: Option<&Path>,
    processes: &[procinfo::Process],
    resolve_exe: impl Fn(u32) -> Option<PathBuf>,
    owned_bin_links: &BTreeSet<PathBuf>,
    exempt_service_pids: &BTreeSet<u32>,
    daemon_service_installed: bool,
    connector_service_installed: bool,
    is_default_install: bool,
) -> Vec<LiveProcess> {
    let self_pid = std::process::id();
    let canon_root = agentdocker_host::project::canonical(&layout.root);
    let canon_app = agentdocker_host::project::canonical(&layout.application);
    let canon_home = agentdocker_host::project::canonical(state_home);
    let canon_socket = socket
        .map(agentdocker_host::project::canonical)
        .unwrap_or_else(|| agentdocker_host::project::canonical(&dirs::socket_path(state_home)));
    let canon_links: BTreeSet<PathBuf> = owned_bin_links
        .iter()
        .map(|p| agentdocker_host::project::canonical(p))
        .collect();

    // Check daemon lock owner & connector status for this specific state_home.
    let mut home_daemon_pids = BTreeSet::new();
    let lock_path = paths::daemon_lock(state_home, &canon_socket);
    if let Ok(text) = std::fs::read_to_string(&lock_path)
        && let Ok(owner) =
            serde_json::from_str::<agentdocker_host::presence::OwnerRecord>(text.trim())
        && procinfo::alive(owner.pid)
    {
        home_daemon_pids.insert(owner.pid);
    }

    let mut home_connector_pids = BTreeSet::new();
    if let Some(serving) = agentdocker_host::connector::serving(state_home) {
        home_connector_pids.insert(serving.pid);
        if let Some(tpid) = serving.tunnel.as_ref().and_then(|t| t.pid) {
            home_connector_pids.insert(tpid);
        }
    }
    if let Some(funnel) = agentdocker_host::connector::read_funnel(state_home)
        && funnel.alive()
    {
        home_connector_pids.insert(funnel.pid);
    }

    let mut found = Vec::new();
    for proc in processes {
        if proc.pid == self_pid || exempt_service_pids.contains(&proc.pid) {
            continue;
        }
        let exe_from_os = resolve_exe(proc.pid);
        let argv0_path = proc.argv.first().map(PathBuf::from);
        let canon_exe = exe_from_os
            .as_deref()
            .map(agentdocker_host::project::canonical);
        let canon_argv0 = argv0_path
            .as_deref()
            .filter(|p| p.is_absolute())
            .map(agentdocker_host::project::canonical);

        let in_store_or_links = [&canon_exe, &canon_argv0].into_iter().flatten().any(|p| {
            p.starts_with(&canon_root) || p.starts_with(&canon_app) || canon_links.contains(p)
        }) || argv0_path
            .as_ref()
            .is_some_and(|p| owned_bin_links.contains(p));

        let basename = exe_from_os
            .as_deref()
            .or(argv0_path.as_deref())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let is_ad_binary = matches!(basename, "agentdocker" | "agentd" | "agentdocker-ui");

        let explicit_home = flag_value(&proc.argv, "--home");
        let explicit_socket = flag_value(&proc.argv, "--socket");
        let targets_this_home = home_daemon_pids.contains(&proc.pid)
            || home_connector_pids.contains(&proc.pid)
            || explicit_home
                .as_deref()
                .is_some_and(|h| agentdocker_host::project::canonical(Path::new(h)) == canon_home)
            || explicit_socket.as_deref().is_some_and(|s| {
                agentdocker_host::project::canonical(Path::new(s)) == canon_socket
            });
        let targets_other_home = explicit_home
            .as_deref()
            .is_some_and(|h| agentdocker_host::project::canonical(Path::new(h)) != canon_home)
            || explicit_socket.as_deref().is_some_and(|s| {
                agentdocker_host::project::canonical(Path::new(s)) != canon_socket
            });

        let matches = in_store_or_links
            || targets_this_home
            || (is_default_install && is_ad_binary && !targets_other_home);

        if !matches {
            continue;
        }

        let (role, stop_hint) = classify_live_process(
            basename,
            &proc.argv,
            home_daemon_pids.contains(&proc.pid),
            home_connector_pids.contains(&proc.pid),
            daemon_service_installed,
            connector_service_installed,
        );
        found.push(LiveProcess {
            pid: proc.pid,
            role,
            executable: exe_from_os.or(argv0_path),
            stop_hint,
        });
    }
    found.sort_by_key(|p| p.pid);
    found
}

fn flag_value(argv: &[String], flag: &str) -> Option<String> {
    for (idx, word) in argv.iter().enumerate() {
        if word == flag {
            return argv.get(idx + 1).cloned();
        }
        if let Some(rest) = word.strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_owned());
        }
    }
    None
}

fn classify_live_process(
    basename: &str,
    argv: &[String],
    is_home_daemon: bool,
    is_home_connector: bool,
    daemon_service_installed: bool,
    connector_service_installed: bool,
) -> (String, String) {
    let sub = argv.get(1).map(String::as_str).unwrap_or("");
    let sub2 = argv.get(2).map(String::as_str).unwrap_or("");
    if basename == "agentd" || (sub == "daemon" && sub2 == "run") || is_home_daemon {
        let hint = if daemon_service_installed {
            "run `agentdocker daemon uninstall` (or `agentdocker daemon stop`)".to_owned()
        } else {
            "run `agentdocker daemon stop`".to_owned()
        };
        return ("agentd".to_owned(), hint);
    }
    if basename == "agentdocker-ui" {
        return (
            "agentdocker-ui".to_owned(),
            "quit the AgentDocker desktop app".to_owned(),
        );
    }
    if (sub == "connector" && sub2 == "serve") || is_home_connector {
        let hint = if connector_service_installed {
            "run `agentdocker connector uninstall` or stop the foreground connector".to_owned()
        } else {
            "stop the running `agentdocker connector serve` process".to_owned()
        };
        return ("agentdocker connector".to_owned(), hint);
    }
    if sub == "mcp" {
        return (
            "agentdocker mcp".to_owned(),
            "close the agent session hosting this MCP server".to_owned(),
        );
    }
    if sub == "hook" {
        return (
            "agentdocker hook".to_owned(),
            "wait for the active agent hook command to exit".to_owned(),
        );
    }
    let label = if sub.is_empty() {
        basename.to_owned()
    } else {
        format!("{basename} {sub}")
    };
    (
        label,
        "stop this AgentDocker process before purging".to_owned(),
    )
}

/// D3: verify that `home` is an AgentDocker state home (by valid `state.db`
/// schema, `.agentdocker-home` marker, or verified AgentDocker state files)
/// before deleting AgentDocker-owned directories like `logs/`, `setup/`, or
/// `hooks/`.
pub(super) fn is_verified_agentdocker_home(
    home: &Path,
    state_db: &Option<agentd::StateDbSummary>,
) -> bool {
    if state_db.is_some() || dirs::has_state_home_marker(home) {
        return true;
    }
    if agentdocker_host::repo::list_ledgers(home).is_ok_and(|l| !l.is_empty()) {
        return true;
    }
    if agentdocker_host::connector::read_status(home).is_some()
        || agentdocker_host::connector::read_funnel(home).is_some()
        || home
            .join(paths::CONNECTOR_DIR)
            .join("state.json")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return true;
    }
    // Check if `<home>/setup/` contains at least one valid AgentDocker setup receipt.
    let setup_dir = home.join(paths::SETUP_DIR);
    if let Ok(entries) = std::fs::read_dir(&setup_dir) {
        for entry in entries.take(64).flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json")
                && let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                && val["format"].as_u64().is_some_and(|f| f == 1 || f == 2)
                && val.get("operations").and_then(|v| v.as_array()).is_some()
            {
                return true;
            }
        }
    }
    false
}

/// Walk a legacy worktrees directory (`<home>/worktrees` or `<home>.worktrees`)
/// up to a small bounded depth without following symlinks and NEVER recursing
/// into a git checkout (any directory containing `.git`). Every discovered
/// checkout (or the folder itself if empty/non-checkout) is added to `retained`
/// with a `git worktree remove` hint so uncommitted work is never destroyed.
fn collect_legacy_worktrees(root: &Path, retained: &mut Vec<Entry>, sibling: bool) {
    let checkout_reason = if sibling {
        "legacy git worktree checkout under sibling worktrees folder; remove with `git worktree remove` or `agentdocker repo clean`"
    } else {
        "legacy git worktree checkout under state home; remove with `git worktree remove`"
    };
    let folder_reason = if sibling {
        "legacy sibling worktrees folder; remove any checkouts with `git worktree remove` or `agentdocker repo clean`"
    } else {
        "legacy worktrees folder under state home; inspect and remove any checkouts with `git worktree remove`"
    };
    let entry_reason = if sibling {
        "entry under legacy sibling worktrees folder; inspect and remove manually"
    } else {
        "entry under legacy worktrees folder; inspect and remove manually"
    };

    let Ok(meta) = root.symlink_metadata() else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        retained.push(Entry {
            path: root.to_path_buf(),
            reason: folder_reason,
        });
        return;
    }

    let before = retained.len();
    let mut visited = 0usize;
    fn walk(
        dir: &Path,
        depth: usize,
        visited: &mut usize,
        retained: &mut Vec<Entry>,
        checkout_reason: &'static str,
        entry_reason: &'static str,
    ) {
        if *visited >= 1000 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            retained.push(Entry {
                path: dir.to_path_buf(),
                reason: entry_reason,
            });
            return;
        };
        let mut children: Vec<PathBuf> = entries
            .take(1000usize.saturating_sub(*visited))
            .flatten()
            .map(|e| e.path())
            .collect();
        children.sort();
        for child in children {
            *visited += 1;
            let Ok(meta) = child.symlink_metadata() else {
                retained.push(Entry {
                    path: child,
                    reason: entry_reason,
                });
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                retained.push(Entry {
                    path: child,
                    reason: entry_reason,
                });
                continue;
            }
            if child.join(".git").symlink_metadata().is_ok() {
                retained.push(Entry {
                    path: child,
                    reason: checkout_reason,
                });
                // Never descend into a git checkout.
                continue;
            }
            if depth < 2 {
                walk(
                    &child,
                    depth + 1,
                    visited,
                    retained,
                    checkout_reason,
                    entry_reason,
                );
            } else {
                retained.push(Entry {
                    path: child,
                    reason: entry_reason,
                });
            }
        }
    }

    if root.join(".git").symlink_metadata().is_ok() {
        retained.push(Entry {
            path: root.to_path_buf(),
            reason: checkout_reason,
        });
        return;
    }
    walk(
        root,
        0,
        &mut visited,
        retained,
        checkout_reason,
        entry_reason,
    );
    if retained.len() == before {
        retained.push(Entry {
            path: root.to_path_buf(),
            reason: folder_reason,
        });
    }
}

/// Classify known entries inside `$AGENTDOCKER_HOME` for `--purge`, leaving
/// any unrecognized entry (and any git checkouts under `<home>/worktrees` or
/// sibling `<home>.worktrees`) in `retained` with reason, and leaving the
/// entire home untouched if not verified as an AgentDocker state directory.
fn plan_state_home(
    home: &Path,
    state_db: &Option<agentd::StateDbSummary>,
    socket: Option<&Path>,
) -> (Vec<PathBuf>, Vec<Entry>) {
    let (mut remove, mut retained) = plan_state_home_entries(home, state_db, socket);
    let sibling = paths::legacy_sibling_worktrees(home);
    if sibling.symlink_metadata().is_ok() {
        collect_legacy_worktrees(&sibling, &mut retained, true);
    }
    remove.sort();
    retained.sort_by(|a, b| a.path.cmp(&b.path));
    retained.dedup_by(|a, b| a.path == b.path);
    (remove, retained)
}

fn plan_state_home_entries(
    home: &Path,
    state_db: &Option<agentd::StateDbSummary>,
    socket: Option<&Path>,
) -> (Vec<PathBuf>, Vec<Entry>) {
    let mut remove = Vec::new();
    let mut retained = Vec::new();
    match home.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (remove, retained),
        Err(_) => {
            retained.push(Entry {
                path: home.to_path_buf(),
                reason: "state home cannot be read; preserved",
            });
            return (remove, retained);
        }
        Ok(meta) if !meta.is_dir() => {
            retained.push(Entry {
                path: home.to_path_buf(),
                reason: "state home is not a directory; preserved",
            });
            return (remove, retained);
        }
        Ok(_) => {}
    }

    if !is_verified_agentdocker_home(home, state_db) {
        retained.push(Entry {
            path: home.to_path_buf(),
            reason: "home is not verified as an AgentDocker state directory; preserved",
        });
        return (remove, retained);
    }

    let sock_path = socket
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs::socket_path(home));
    #[cfg(unix)]
    let restart_lock = paths::daemon_restart_lock(&sock_path);
    let daemon_lock_name = paths::daemon_lock(home, &sock_path)
        .file_name()
        .map(|n| n.to_os_string());

    let Ok(entries) = std::fs::read_dir(home) else {
        retained.push(Entry {
            path: home.to_path_buf(),
            reason: "state home cannot be listed; preserved",
        });
        return (remove, retained);
    };

    for entry in entries.take(1001).flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(meta) = path.symlink_metadata() else {
            retained.push(Entry {
                path,
                reason: "cannot be inspected; preserved",
            });
            continue;
        };
        if meta.file_type().is_symlink() {
            retained.push(Entry {
                path,
                reason: "symlink inside state home; preserved",
            });
            continue;
        }
        if meta.is_dir() && name_str == paths::LEGACY_HOME_WORKTREES_DIR {
            collect_legacy_worktrees(&path, &mut retained, false);
            continue;
        }
        let is_known_lock = daemon_lock_name.as_deref() == Some(name.as_os_str());
        #[cfg(unix)]
        let is_known_lock = is_known_lock || (path == restart_lock && meta.is_file());
        let is_known_dir = meta.is_dir() && paths::STATE_HOME_DIRS.contains(&name_str.as_ref());
        let is_known_file = !meta.is_dir()
            && (paths::STATE_HOME_FILES.contains(&name_str.as_ref()) || is_known_lock);
        if is_known_dir || is_known_file {
            remove.push(path);
        } else {
            retained.push(Entry {
                path,
                reason: "unrecognized entry in state home; preserved",
            });
        }
    }
    (remove, retained)
}

/// Collect owned temporary paths for `--purge`:
/// - `$TMPDIR/agentdocker-files/` (private, current-uid, no symlink follow),
/// - `/tmp/agentdocker-config-locks-{uid}` unlocked `.lock` files,
/// - home-specific `short_socket_dir` and `workspace_dir` (when distinct from
///   `home` and privately owned by current uid).
fn plan_temp_files(
    state_home: &Path,
    app_temp_dir: &Path,
    config_locks_dir: Option<&Path>,
) -> (Vec<PathBuf>, Vec<Entry>) {
    let mut remove = Vec::new();
    let mut retained = Vec::new();

    // 1. $TMPDIR/agentdocker-files
    let app_temp = dirs::list_app_temp_files(app_temp_dir, None);
    remove.extend(app_temp.removed);
    for (path, reason) in app_temp.kept {
        retained.push(Entry { path, reason });
    }

    // 2. /tmp/agentdocker-config-locks-{uid} (only for default-prefix purge)
    if let Some(locks_dir) = config_locks_dir {
        collect_owned_temp_dir(locks_dir, true, &mut remove, &mut retained);
    }

    // 3. Home-specific short_socket_dir and workspace_dir (if distinct from state_home)
    let canon_home = agentdocker_host::project::canonical(state_home);
    for dir in [
        paths::short_socket_dir(state_home),
        paths::workspace_dir(state_home),
    ] {
        if agentdocker_host::project::canonical(&dir) != canon_home
            && dir.symlink_metadata().is_ok()
        {
            collect_owned_temp_dir(&dir, false, &mut remove, &mut retained);
        }
    }

    remove.sort();
    remove.dedup();
    (remove, retained)
}

fn collect_owned_temp_dir(
    dir: &Path,
    locks_only: bool,
    remove: &mut Vec<PathBuf>,
    retained: &mut Vec<Entry>,
) {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            retained.push(Entry {
                path: dir.to_path_buf(),
                reason: "temporary directory cannot be read; preserved",
            });
            return;
        }
        Ok(meta) if !meta.is_dir() => {
            retained.push(Entry {
                path: dir.to_path_buf(),
                reason: "temporary path is not a directory; preserved",
            });
            return;
        }
        Ok(_) => {}
    }
    #[cfg(unix)]
    if dirs::check_private_dir(dir).is_err() {
        retained.push(Entry {
            path: dir.to_path_buf(),
            reason: "temporary directory is not privately owned by this user; preserved",
        });
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        retained.push(Entry {
            path: dir.to_path_buf(),
            reason: "temporary directory cannot be listed; preserved",
        });
        return;
    };
    for entry in entries.take(1000).flatten() {
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            retained.push(Entry {
                path,
                reason: "symlink inside temporary directory; preserved",
            });
            continue;
        }
        if locks_only {
            let is_lock = path.extension().and_then(|e| e.to_str()) == Some("lock");
            if !is_lock || !meta.is_file() {
                retained.push(Entry {
                    path,
                    reason: "unrecognized file in lock directory; preserved",
                });
                continue;
            }
            match lock::try_exclusive_existing(&path) {
                Ok(Some(_)) => remove.push(path),
                Ok(None) => retained.push(Entry {
                    path,
                    reason: "lock currently held by another process; preserved",
                }),
                Err(_) => retained.push(Entry {
                    path,
                    reason: "lock cannot be checked; preserved",
                }),
            }
        } else {
            remove.push(path);
        }
    }
}

/// Remove a directory only if empty; if anything remains (e.g. a non-default
/// `AGENTDOCKER_HOME` client wrote a file during purge — E3), report each
/// remaining entry by name in `retained` rather than failing the purge.
fn remove_dir_or_report_remaining(dir: &Path, retained: &mut Vec<Entry>) {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Ok(m) if !m.is_dir() => return,
        Err(_) => return,
        Ok(_) => {}
    }
    if std::fs::remove_dir(dir).is_ok() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut any = false;
        for entry in entries.take(1000).flatten() {
            any = true;
            let path = entry.path();
            if !retained.iter().any(|e| e.path == path) {
                retained.push(Entry {
                    path,
                    reason: "remained at final directory cleanup; preserved",
                });
            }
        }
        if !any {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Build the complete `--purge` plan (pure inspection when `applying == false`,
/// holding version reservations when `applying == true`).
#[allow(clippy::too_many_arguments)]
fn build_purge_plan(
    layout: &Layout,
    state_home: &Path,
    socket: Option<&Path>,
    user_home: &Path,
    app_temp_dir: &Path,
    config_locks_dir: Option<&Path>,
    macos: bool,
    applying: bool,
    check_loaded_pids: bool,
    is_default_prefix: bool,
    is_default_install: bool,
    repo_leftovers: Vec<RepoLeftoverSummary>,
    processes: &[procinfo::Process],
    resolve_exe: impl Fn(u32) -> Option<PathBuf>,
    inspect_services: impl FnOnce() -> Result<services::References>,
    own_pin: &mut Option<lock::Lock>,
) -> Result<(Plan, installation::VersionInventoryGuard, ServiceScan)> {
    layout.preflight_paths()?;
    let active = layout.active()?;

    let svc_scan = scan_services(
        user_home,
        &layout.prefix,
        state_home,
        is_default_prefix,
        macos,
        check_loaded_pids,
    );

    let bin_scan = layout.scan_bin_links()?;
    let owned_bin_set: BTreeSet<PathBuf> = bin_scan.owned.iter().cloned().collect();

    let live_processes = find_live_processes(
        layout,
        state_home,
        socket,
        processes,
        resolve_exe,
        &owned_bin_set,
        &svc_scan.owned_service_pids,
        svc_scan.daemon_service_installed,
        svc_scan.connector_service_installed,
        is_default_install,
    );

    let mut plan = Plan {
        operation: "purge",
        current: active.as_ref().map(|a| a.current.id.clone()),
        remove: Vec::new(),
        retained: Vec::new(),
        keep: None,
        sweep: Vec::new(),
        unswept: Vec::new(),
        services: svc_scan.owned.clone(),
        temp_files: Vec::new(),
        state_home: Vec::new(),
        state_db: None,
        repo_leftovers,
        live_processes,
        bin_scan_truncated: bin_scan.truncated.then_some(true),
        external_preserved: EXTERNAL_PRESERVED.to_vec(),
    };

    plan.retained.extend(svc_scan.retained.clone());

    // 1. Active pointer, bin links, launcher bundle / .desktop, legacy link, staging dirs.
    if active.is_some() {
        plan.remove.push(layout.root.join("current"));
    }
    plan.remove.extend(bin_scan.owned);
    for (path, reason) in bin_scan.preserved {
        plan.retained.push(Entry { path, reason });
    }
    if bin_scan.truncated {
        plan.retained.push(Entry {
            path: layout.bin.clone(),
            reason: "bin directory exceeded 1000-entry scan cap; check for remaining symlinks",
        });
    }
    match layout.classify_application()? {
        None => {}
        Some(true) => plan.remove.push(layout.application.clone()),
        Some(false) => plan.retained.push(Entry {
            path: layout.application.clone(),
            reason: if cfg!(target_os = "macos") {
                "edited or foreign application bundle; preserved"
            } else {
                "edited or foreign desktop entry; preserved"
            },
        }),
    }
    if let Some(legacy) = &layout.legacy_application
        && legacy.symlink_metadata().is_ok()
    {
        if layout.path_is_replaceable(legacy)? {
            plan.remove.push(legacy.clone());
        } else {
            plan.retained.push(Entry {
                path: legacy.clone(),
                reason: "edited or foreign legacy launcher; preserved",
            });
        }
    }
    for stage in layout.staging_bundles() {
        plan.remove.push(stage);
    }

    // 2. Store sweep: generations, retired, staging, and ALL recognized downloads.
    let swept = sweep::found_for_purge(layout);
    plan.sweep = swept.remove;
    plan.unswept = swept.kept;

    // 3. All versions in `layout.root/versions`: temporarily release ONLY this
    // process's own pin so running purge from the managed binary doesn't
    // falsely self-block while any *other* process's pin still retains it.
    let had_own_pin = own_pin.is_some();
    if had_own_pin {
        let _ = own_pin.take();
    }
    let versions_dir = layout.root.join("versions");
    let mut pins = installation::VersionInventoryGuard::default();
    let foreign_refs = if svc_scan.has_foreign_service {
        inspect_services()?
    } else {
        services::References::default()
    };
    if let Ok(entries) = std::fs::read_dir(&versions_dir) {
        let mut dirs_vec: Vec<_> = entries.take(1001).collect::<std::io::Result<Vec<_>>>()?;
        ensure!(
            dirs_vec.len() <= 1000,
            "retained version inventory exceeds 1000 entries"
        );
        dirs_vec.sort_by_key(|e| e.file_name());
        let candidates: Vec<String> = dirs_vec
            .iter()
            .filter_map(|e| {
                let id = e.file_name().to_str()?.to_owned();
                (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
            })
            .collect();
        pins = installation::reserve_versions_for_inventory(&layout.root, &candidates, applying)?;
        for entry in dirs_vec {
            let path = entry.path();
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                plan.retained.push(Entry {
                    path,
                    reason: "unrecognized directory in versions; preserved",
                });
            } else if foreign_refs.retains(&id) {
                plan.retained.push(Entry {
                    path,
                    reason: "unrecognized service may reference this version; preserved",
                });
            } else if checked_version(layout, &path).is_err() {
                plan.retained.push(Entry {
                    path,
                    reason: "changed or unreadable release; preserved",
                });
            } else if pins.is_busy(&id) {
                plan.retained.push(Entry {
                    path,
                    reason: "running process uses this version; stop it and re-run purge",
                });
            } else {
                plan.remove.push(path);
            }
        }
    }
    if !applying && had_own_pin {
        *own_pin = installation::pin_current_executable().ok().flatten();
    }

    // Store metadata files (`launcher.json`; lock files under `pins/` are
    // internal store locks swept at Step 4c after releasing reservations so
    // preview and apply produce identical plans).
    let launcher_json = layout.root.join("launcher.json");
    if launcher_json.symlink_metadata().is_ok_and(|m| m.is_file()) {
        plan.remove.push(launcher_json);
    }

    // 4. Temporary files
    let (temp_remove, temp_kept) = plan_temp_files(state_home, app_temp_dir, config_locks_dir);
    plan.temp_files = temp_remove;
    plan.retained.extend(temp_kept);

    // 5. State home (D3: read-only state.db inspection + verified home check)
    let state_db = match agentd::inspect_state_db(state_home) {
        Ok(summary) => summary,
        Err(_) => {
            if state_home.join("state.db").symlink_metadata().is_ok() {
                plan.retained.push(Entry {
                    path: state_home.join("state.db"),
                    reason: "state.db is unreadable or not an AgentDocker database; preserved",
                });
            }
            None
        }
    };
    plan.state_db = state_db.clone();
    let (home_remove, home_kept) = plan_state_home(state_home, &state_db, socket);
    plan.state_home = home_remove;
    plan.retained.extend(home_kept);

    plan.retained.sort_by(|a, b| a.path.cmp(&b.path));
    plan.retained.dedup_by(|a, b| a.path == b.path);

    Ok((plan, pins, svc_scan))
}

/// Entry point for `agentdocker desktop uninstall --purge`.
pub(in crate::desktop) async fn run_purge(
    layout: &Layout,
    state_home: &Path,
    socket: Option<&Path>,
    preview: bool,
    expected: Option<&str>,
    repo_leftovers: Vec<RepoLeftoverSummary>,
    own_pin: &mut Option<lock::Lock>,
) -> Result<()> {
    layout.preflight_paths()?;
    if !preview && expected.is_none() {
        bail!(
            "desktop uninstall --purge must be previewed first: run `agentdocker desktop uninstall --purge --preview` and pass `--expect-plan <plan_id>`"
        );
    }

    let macos = cfg!(target_os = "macos");
    let user_home = agentdocker_host::project::try_canonical(
        &std::env::home_dir().context("no home directory")?,
    )?;
    let is_default_prefix = agentdocker_host::project::canonical(&layout.prefix) == user_home;
    let is_default_install = is_default_prefix
        && agentdocker_host::project::canonical(state_home)
            == agentdocker_host::project::canonical(&user_home.join(paths::HOME_DIR_NAME));
    let app_temp_dir = dirs::app_temp_files_dir();
    let config_locks_dir = is_default_prefix.then(crate::setup::mutation::lock_directory);

    let mut install_lock = if !preview && layout.root.exists() {
        dirs::private_file(&layout.root.join("install.lock"), true, false)?;
        Some(
            lock::try_exclusive(&layout.root.join("install.lock"))?
                .context("another desktop installation is in progress")?,
        )
    } else {
        None
    };
    let mut services_lock = if !preview && layout.root.exists() {
        installation::service_inventory_guard(&layout.root, true)?
    } else {
        installation::service_inventory_guard(&layout.root, false)?
    };

    let processes = procinfo::processes()
        .context("cannot inspect running processes to check for live AgentDocker instances")?;
    let (mut plan, pins, svc_scan) = build_purge_plan(
        layout,
        state_home,
        socket,
        &user_home,
        &app_temp_dir,
        config_locks_dir.as_deref(),
        macos,
        !preview,
        true,
        is_default_prefix,
        is_default_install,
        repo_leftovers,
        &processes,
        |pid| procinfo::executable_path_of(pid).ok(),
        || service_installed(layout),
        own_pin,
    )?;

    let id = plan.id()?;

    if preview {
        if let Some(db) = &plan.state_db {
            eprintln!(
                "state.db contains {} card(s), {} memory(ies), and {} plan(s) (schema v{}). Back up before purging: cp \"{}/state.db\"* <backup-dir>/",
                db.cards,
                db.memories,
                db.plans,
                db.schema_version,
                state_home.display()
            );
        }
        if !plan.live_processes.is_empty() {
            eprintln!("Live AgentDocker processes block purge:");
            for p in &plan.live_processes {
                eprintln!("  pid {} ({}): {}", p.pid, p.role, p.stop_hint);
            }
        }
        let report = json!({
            "maintenance": plan,
            "plan_id": id,
            "preview": true,
            "blocked_by_live_processes": !plan.live_processes.is_empty(),
            "backup_hint": plan.state_db.as_ref().map(|_| format!("cp \"{}/state.db\"* <backup-dir>/", state_home.display())),
            "next_step": format!("agentdocker desktop uninstall --purge --expect-plan {id}"),
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    // D4: exact plan binding before touching anything.
    ensure!(
        expected == Some(id.as_str()),
        "purge plan changed since preview; run `agentdocker desktop uninstall --purge --preview` again"
    );

    // D1: refuse before step 1 while any non-service AgentDocker process is alive.
    if !plan.live_processes.is_empty() {
        let details: Vec<String> = plan
            .live_processes
            .iter()
            .map(|p| format!("pid {} ({}): {}", p.pid, p.role, p.stop_hint))
            .collect();
        bail!(
            "cannot purge while AgentDocker processes are running:\n  {}",
            details.join("\n  ")
        );
    }

    // Keep the existing restart lock until the instance lock is released.
    // Never unlink an active restart's lock or create one during preview.
    let sock_path = socket
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs::socket_path(state_home));
    #[cfg(unix)]
    let restart_path = paths::daemon_restart_lock(&sock_path);
    #[cfg(unix)]
    let _restart_guard = if restart_path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        Some(lock::try_exclusive_existing(&restart_path)?.context(
            "a daemon start or restart is in progress. Retry the purge when it finishes",
        )?)
    } else {
        None
    };

    let uid = crate::service::current_uid_for_service();
    let mut services_removed = false;

    // Step 1 (E1): uninstall owned services and clear any stale Funnel.
    for svc in &plan.services {
        match svc.kind {
            "daemon" => {
                crate::service::uninstall_for_purge(&user_home, uid, macos)?;
                services_removed = true;
            }
            "connector" => {
                if svc.path == agentdocker_host::connector::funnel_path(state_home) {
                    crate::connector::teardown_funnel_after_uninstall(state_home, None, false)
                        .await?;
                } else {
                    crate::connector::service::uninstall_for_purge(
                        &user_home, uid, state_home, macos,
                    )
                    .await?;
                    services_removed = true;
                }
            }
            _ => {}
        }
    }

    // Wait boundedly for any service-managed processes stopped in Step 1 to exit.
    if !svc_scan.owned_service_pids.is_empty() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while svc_scan
            .owned_service_pids
            .iter()
            .any(|&pid| procinfo::alive(pid))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // Step 2 (D1 + E1): hold the daemon instance lock exclusively through the
    // end of step 6, and re-check ALL live processes with zero exemptions.
    // On an unverified or absent home we never create a lock file inside it,
    // but if an existing lock file is already there we still acquire it (without
    // unlinking it afterward) so an active daemon is still detected and fenced.
    let daemon_lock_path = paths::daemon_lock(state_home, &sock_path);
    let lock_busy_err = || {
        let prefix = if services_removed {
            "owned user services were removed, and the purge stopped before changing the installation or state home; "
        } else {
            ""
        };
        anyhow::anyhow!(
            "{prefix}the daemon instance lock ({}) is held by a running agentd; stop it and re-run `agentdocker desktop uninstall --purge --preview` to finish",
            daemon_lock_path.display()
        )
    };
    let (mut daemon_lock_guard, unlink_daemon_lock) =
        if state_home.is_dir() && !plan.state_home.is_empty() {
            let lock_parent = daemon_lock_path.parent().unwrap_or(state_home);
            if lock_parent.is_dir() {
                dirs::private_file(&daemon_lock_path, true, false)?;
                match lock::try_exclusive(&daemon_lock_path)? {
                    Some(guard) => (Some(guard), true),
                    None => return Err(lock_busy_err()),
                }
            } else {
                (None, false)
            }
        } else if daemon_lock_path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
        {
            match lock::try_exclusive_existing(&daemon_lock_path)? {
                Some(guard) => (Some(guard), false),
                None => return Err(lock_busy_err()),
            }
        } else {
            (None, false)
        };
    let daemon_lock_held = daemon_lock_guard.is_some();
    if !daemon_lock_held {
        eprintln!(
            "note: daemon instance lock ({}) was not held because no verified state home or existing lock file is present",
            daemon_lock_path.display()
        );
    }

    // Post-lock live-process re-check (zero exemptions now that Step 1 finished).
    let bin_set: BTreeSet<PathBuf> = plan
        .remove
        .iter()
        .filter(|p| p.parent() == Some(layout.bin.as_path()))
        .cloned()
        .collect();
    let post_processes = procinfo::processes()
        .context("cannot inspect running processes to re-check for live AgentDocker instances")?;
    let remaining_live = find_live_processes(
        layout,
        state_home,
        socket,
        &post_processes,
        |pid| procinfo::executable_path_of(pid).ok(),
        &bin_set,
        &BTreeSet::new(),
        false,
        false,
        is_default_install,
    );
    if !remaining_live.is_empty() {
        let details: Vec<String> = remaining_live
            .iter()
            .map(|p| format!("pid {} ({}): {}", p.pid, p.role, p.stop_hint))
            .collect();
        let prefix = if services_removed {
            "owned user services were removed, and the purge stopped before changing the installation or state home because AgentDocker processes are still running:\n  "
        } else {
            "purge stopped before changing the installation or state home because AgentDocker processes started:\n  "
        };
        bail!(
            "{prefix}{}\nStop them and re-run `agentdocker desktop uninstall --purge --preview` to finish.",
            details.join("\n  ")
        );
    }

    // Steps 3–4: remove active pointer, owned links, launcher, staging dirs,
    // verified versions, launcher.json, unheld pins, and swept leftovers.
    let mut post_retained = plan.retained.clone();
    apply_purge_fs(
        layout,
        state_home,
        &app_temp_dir,
        config_locks_dir.as_deref(),
        &daemon_lock_path,
        unlink_daemon_lock,
        &plan,
        pins,
        &mut services_lock,
        &mut install_lock,
        &mut daemon_lock_guard,
        &mut post_retained,
    )?;

    plan.retained = post_retained;
    let report = json!({
        "maintenance": plan,
        "plan_id": id,
        "preview": false,
        "purged": true,
        "daemon_lock_held": daemon_lock_held,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Apply Steps 3–6 of a verified purge plan (links/launcher, desktop store,
/// temporary files, verified state home). Separated so unit tests can exercise
/// the complete filesystem removal without invoking launchd/systemd.
#[allow(clippy::too_many_arguments)]
fn apply_purge_fs(
    layout: &Layout,
    state_home: &Path,
    app_temp_dir: &Path,
    config_locks_dir: Option<&Path>,
    daemon_lock_path: &Path,
    unlink_daemon_lock: bool,
    plan: &Plan,
    pins: installation::VersionInventoryGuard,
    services_lock: &mut Option<lock::Lock>,
    install_lock: &mut Option<lock::Lock>,
    daemon_lock_guard: &mut Option<lock::Lock>,
    retained: &mut Vec<Entry>,
) -> Result<()> {
    let versions_dir = layout.root.join("versions");
    let pins_dir = layout.root.join("pins");

    // Step 3 & 4a: remove items in `plan.remove` in order (`current` first!).
    for path in &plan.remove {
        if path.symlink_metadata().is_err() {
            continue;
        }
        if path.parent() == Some(versions_dir.as_path()) {
            if checked_version(layout, path).is_err() {
                retained.push(Entry {
                    path: path.clone(),
                    reason: "changed since preview; preserved",
                });
                continue;
            }
            layout.forget_stored(&path.join("AgentDocker.app"));
            std::fs::remove_dir_all(path)?;
        } else if path.parent() == Some(pins_dir.as_path())
            || path == &layout.root.join("launcher.json")
        {
            let _ = std::fs::remove_file(path);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".AgentDocker.app."))
        {
            let bundle = path.join("AgentDocker.app");
            if bundle.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                layout.forget_stored(&bundle);
            }
            std::fs::remove_dir_all(path)?;
        } else if !remove_owned(layout, path)? {
            retained.push(Entry {
                path: path.clone(),
                reason: "changed since preview; preserved",
            });
        }
    }
    layout.settle_launch_services();

    // Step 4b: remove swept generations, retired stages, staging dirs, and downloads.
    for leftover in &plan.sweep {
        if leftover.path.symlink_metadata().is_ok() {
            sweep::remove(layout, leftover)?;
        }
    }

    // Step 4c: drop store locks last, unlink them, and remove empty store dirs (E3).
    drop(pins);
    drop(services_lock.take());
    drop(install_lock.take());
    if let Ok(entries) = std::fs::read_dir(&pins_dir) {
        for entry in entries.take(1000).flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".lock"))
                && p.symlink_metadata().is_ok_and(|m| m.is_file())
                && lock::try_exclusive_existing(&p).ok().flatten().is_some()
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    for lock_file in ["services.lock", "install.lock"] {
        let p = layout.root.join(lock_file);
        if p.symlink_metadata().is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(&p);
        }
    }
    for sub in ["versions", "generations", "downloads", "retired", "pins"] {
        remove_dir_or_report_remaining(&layout.root.join(sub), retained);
    }
    remove_dir_or_report_remaining(&layout.root, retained);
    if let Some(parent) = layout.root.parent() {
        let _ = std::fs::remove_dir(parent);
    }

    // Step 5: temporary files (app temp copies, unlocked config locks, short socket/workspace dirs).
    let app_clean = dirs::clean_app_temp_files(app_temp_dir, None);
    for (path, reason) in app_clean.kept {
        retained.push(Entry { path, reason });
    }
    for path in &plan.temp_files {
        if path.starts_with(app_temp_dir) {
            continue;
        }
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            retained.push(Entry {
                path: path.clone(),
                reason: "changed to symlink before removal; preserved",
            });
            continue;
        }
        if meta.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Some(locks_dir) = config_locks_dir
        && locks_dir.symlink_metadata().is_ok_and(|m| m.is_dir())
    {
        let _ = std::fs::remove_dir(locks_dir);
    }
    let canon_home = agentdocker_host::project::canonical(state_home);
    for dir in [
        paths::short_socket_dir(state_home),
        paths::workspace_dir(state_home),
    ] {
        if agentdocker_host::project::canonical(&dir) != canon_home
            && dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            remove_dir_or_report_remaining(&dir, retained);
        }
    }

    // Step 6: remove planned entries inside verified state_home while holding
    // `daemon_lock_guard`, then release & unlink `daemon.lock` last, and
    // `remove_dir(state_home)` reporting anything left by name (E3).
    for path in &plan.state_home {
        if path == daemon_lock_path {
            continue;
        }
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            retained.push(Entry {
                path: path.clone(),
                reason: "changed to symlink before removal; preserved",
            });
            continue;
        }
        if meta.is_dir() {
            std::fs::remove_dir_all(path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        } else {
            std::fs::remove_file(path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        }
    }

    // Release the daemon instance lock last and unlink the lock file only when
    // we created/owned it inside the verified state home being removed.
    drop(daemon_lock_guard.take());
    if unlink_daemon_lock
        && daemon_lock_path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        let _ = std::fs::remove_file(daemon_lock_path);
    }
    if !plan.state_home.is_empty() {
        remove_dir_or_report_remaining(state_home, retained);
    }

    retained.sort_by(|a, b| a.path.cmp(&b.path));
    retained.dedup_by(|a, b| a.path == b.path);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    use super::super::tests::{fixture, retained as make_retained};

    #[test]
    fn purge_plan_removes_store_dangling_links_temp_files_and_verified_home_and_reports_retained() {
        let (_temp, layout) = fixture();
        let release = make_retained(&layout, "current", 1);
        layout.activate(release.clone(), None).unwrap();

        // Add a dropped-binary dangling symlink in ~/.local/bin
        let dropped = layout.bin.join("agentdocker-dropped-bin");
        symlink(
            layout
                .root
                .join("current/payload/bin/agentdocker-dropped-bin"),
            &dropped,
        )
        .unwrap();

        // Add a newer download (normally skipped by prune sweep, must be removed by purge!)
        let dl_dir = layout.root.join("downloads/99.0.0");
        std::fs::create_dir_all(dl_dir.join("payload")).unwrap();
        let archive = crate::desktop::update::archive_name(crate::desktop::update::host_target());
        std::fs::write(dl_dir.join(&archive), b"zip").unwrap();

        // Create a verified AgentDocker state home seeded with EVERY entry a
        // real home writes, plus a user file, phantom names, and legacy worktrees.
        let state_tmp = tempfile::tempdir().unwrap();
        let state_home = state_tmp.path().join("ad-home");
        dirs::secure_state_dir(&state_home).unwrap();
        dirs::mark_state_home(&state_home);
        for dir_name in paths::STATE_HOME_DIRS {
            let d = state_home.join(dir_name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("sample"), b"data").unwrap();
        }
        for file_name in paths::STATE_HOME_FILES {
            if *file_name == paths::STATE_DB_FILE || *file_name == paths::HOME_MARKER_FILE {
                continue;
            }
            std::fs::write(state_home.join(file_name), b"state").unwrap();
        }
        let user_note = state_home.join("my-personal-notes.txt");
        std::fs::write(&user_note, b"keep me").unwrap();
        // Phantom names that AgentDocker does NOT write must stay untouched even in a verified home!
        let phantom_projects = state_home.join("projects");
        std::fs::create_dir_all(&phantom_projects).unwrap();
        std::fs::write(phantom_projects.join("important.txt"), b"mine").unwrap();
        let phantom_backups = state_home.join("backups");
        std::fs::create_dir_all(&phantom_backups).unwrap();
        std::fs::write(phantom_backups.join("manual.bak"), b"mine").unwrap();
        // Legacy git worktree checkouts under `<home>/worktrees` and `<home>.worktrees` must stay!
        let home_wt = state_home.join("worktrees/repo-a/wt-1");
        std::fs::create_dir_all(&home_wt).unwrap();
        std::fs::write(
            home_wt.join(".git"),
            b"gitdir: /tmp/repo-a/.git/worktrees/wt-1\n",
        )
        .unwrap();
        std::fs::write(home_wt.join("dirty.rs"), b"uncommitted").unwrap();
        let sibling_wt = paths::legacy_sibling_worktrees(&state_home).join("wt-2");
        std::fs::create_dir_all(&sibling_wt).unwrap();
        std::fs::write(
            sibling_wt.join(".git"),
            b"gitdir: /tmp/repo-a/.git/worktrees/wt-2\n",
        )
        .unwrap();
        std::fs::write(sibling_wt.join("dirty.rs"), b"uncommitted").unwrap();

        // App temp dir
        let app_temp = state_tmp.path().join("agentdocker-files");
        dirs::ensure_private_dir(&app_temp).unwrap();
        let copy_dir = app_temp.join("file-1");
        dirs::ensure_private_dir(&copy_dir).unwrap();
        std::fs::write(copy_dir.join("notes.md"), b"temp copy").unwrap();

        let locks_dir = state_tmp.path().join("config-locks");
        dirs::ensure_private_dir(&locks_dir).unwrap();
        std::fs::write(locks_dir.join("abc.lock"), b"").unwrap();

        let user_home = state_tmp.path().join("user-home");
        std::fs::create_dir_all(&user_home).unwrap();

        let mut own_pin = None;
        let (plan, pins, _) = build_purge_plan(
            &layout,
            &state_home,
            None,
            &user_home,
            &app_temp,
            Some(&locks_dir),
            cfg!(target_os = "macos"),
            true,
            false,
            false,
            false,
            Vec::new(),
            &[],
            |_| None,
            || Ok(services::References::default()),
            &mut own_pin,
        )
        .unwrap();

        assert_eq!(plan.operation, "purge");
        assert!(plan.remove.contains(&dropped));
        assert!(
            plan.remove
                .contains(&layout.root.join("versions").join(&release.id))
        );
        assert!(plan.sweep.iter().any(|l| l.path == dl_dir));
        assert!(plan.temp_files.contains(&copy_dir));
        for dir_name in paths::STATE_HOME_DIRS {
            assert!(
                plan.state_home.contains(&state_home.join(dir_name)),
                "expected state_home dir {dir_name} in plan"
            );
        }
        assert!(plan.retained.iter().any(|e| e.path == user_note));
        assert!(plan.retained.iter().any(|e| e.path == phantom_projects));
        assert!(plan.retained.iter().any(|e| e.path == phantom_backups));
        assert!(
            plan.retained
                .iter()
                .any(|e| e.path == home_wt && e.reason.contains("git worktree remove")),
            "expected home worktree retained: {:?}",
            plan.retained
        );
        assert!(
            plan.retained
                .iter()
                .any(|e| e.path == sibling_wt && e.reason.contains("repo clean")),
            "expected sibling worktree retained: {:?}",
            plan.retained
        );

        let mut post_retained = plan.retained.clone();
        let mut s_lock = None;
        let mut i_lock = None;
        let mut d_lock = None;
        let lock_path = paths::daemon_lock(&state_home, &dirs::socket_path(&state_home));
        apply_purge_fs(
            &layout,
            &state_home,
            &app_temp,
            Some(&locks_dir),
            &lock_path,
            true,
            &plan,
            pins,
            &mut s_lock,
            &mut i_lock,
            &mut d_lock,
            &mut post_retained,
        )
        .unwrap();

        assert!(
            !layout.root.exists(),
            "desktop store should be completely removed"
        );
        assert!(dropped.symlink_metadata().is_err());
        assert!(!app_temp.exists(), "app temp files dir should be removed");
        assert!(
            !locks_dir.exists(),
            "unlocked config locks dir should be removed"
        );
        for dir_name in paths::STATE_HOME_DIRS {
            assert!(
                !state_home.join(dir_name).exists(),
                "expected state_home dir {dir_name} to be removed"
            );
        }
        // Phantom names, personal file, and git worktrees stayed intact!
        assert_eq!(std::fs::read(&user_note).unwrap(), b"keep me");
        assert_eq!(
            std::fs::read(phantom_projects.join("important.txt")).unwrap(),
            b"mine"
        );
        assert_eq!(
            std::fs::read(phantom_backups.join("manual.bak")).unwrap(),
            b"mine"
        );
        assert_eq!(
            std::fs::read(home_wt.join("dirty.rs")).unwrap(),
            b"uncommitted"
        );
        assert_eq!(
            std::fs::read(sibling_wt.join("dirty.rs")).unwrap(),
            b"uncommitted"
        );
        assert!(post_retained.iter().any(|e| e.path == user_note));
    }

    #[test]
    fn p3_changed_bin_link_during_purge_is_retained_without_aborting() {
        let (_temp, layout) = fixture();
        let release = make_retained(&layout, "current", 1);
        layout.activate(release.clone(), None).unwrap();

        let state_tmp = tempfile::tempdir().unwrap();
        let state_home = state_tmp.path().join("ad-home");
        dirs::secure_state_dir(&state_home).unwrap();
        dirs::mark_state_home(&state_home);
        let app_temp = state_tmp.path().join("agentdocker-files");
        let user_home = state_tmp.path().join("user-home");
        std::fs::create_dir_all(&user_home).unwrap();

        let mut own_pin = None;
        let (plan, pins, _) = build_purge_plan(
            &layout,
            &state_home,
            None,
            &user_home,
            &app_temp,
            None,
            cfg!(target_os = "macos"),
            true,
            false,
            false,
            false,
            Vec::new(),
            &[],
            |_| None,
            || Ok(services::References::default()),
            &mut own_pin,
        )
        .unwrap();

        // Replace one planned bin link with a user script between preview and apply.
        let replaced_bin = layout.bin.join("agentd");
        std::fs::remove_file(&replaced_bin).unwrap();
        std::fs::write(&replaced_bin, b"#!/bin/sh\necho user-owned\n").unwrap();

        let mut post_retained = plan.retained.clone();
        let mut s_lock = None;
        let mut i_lock = None;
        let mut d_lock = None;
        let lock_path = paths::daemon_lock(&state_home, &dirs::socket_path(&state_home));
        apply_purge_fs(
            &layout,
            &state_home,
            &app_temp,
            None,
            &lock_path,
            true,
            &plan,
            pins,
            &mut s_lock,
            &mut i_lock,
            &mut d_lock,
            &mut post_retained,
        )
        .unwrap();

        assert_eq!(
            std::fs::read(&replaced_bin).unwrap(),
            b"#!/bin/sh\necho user-owned\n"
        );
        assert!(
            post_retained
                .iter()
                .any(|e| e.path == replaced_bin && e.reason.contains("changed since preview")),
            "replaced link should be retained without aborting purge: {post_retained:?}"
        );
        assert!(!layout.root.exists(), "rest of store must still be purged");
        assert!(!state_home.exists(), "verified home must still be purged");
    }

    #[test]
    fn unverified_custom_home_is_never_deleted() {
        let state_tmp = tempfile::tempdir().unwrap();
        let foreign_home = state_tmp.path().join("unrelated-folder");
        std::fs::create_dir_all(foreign_home.join("logs")).unwrap();
        std::fs::write(foreign_home.join("logs/other.log"), b"precious").unwrap();
        std::fs::create_dir_all(foreign_home.join("projects")).unwrap();
        std::fs::write(foreign_home.join("projects/work.txt"), b"precious").unwrap();
        // Sibling `<home>.worktrees` is still named in retained even when home is unverified.
        let sibling_wt = paths::legacy_sibling_worktrees(&foreign_home).join("checkout-1");
        std::fs::create_dir_all(&sibling_wt).unwrap();
        std::fs::write(
            sibling_wt.join(".git"),
            b"gitdir: /tmp/x/.git/worktrees/c1\n",
        )
        .unwrap();

        let (remove, retained) = plan_state_home(&foreign_home, &None, None);
        assert!(remove.is_empty(), "must delete nothing in unverified home");
        assert!(retained.iter().any(|e| e.path == foreign_home));
        assert!(retained.iter().any(|e| e.path == sibling_wt));
        assert!(foreign_home.join("logs/other.log").exists());
    }

    #[test]
    fn d1_live_mcp_process_blocks_purge_and_e1_service_pid_is_exempt_until_step_1() {
        let (_temp, layout) = fixture();
        let release = make_retained(&layout, "current", 1);
        layout.activate(release.clone(), None).unwrap();
        let state_tmp = tempfile::tempdir().unwrap();
        let state_home = state_tmp.path().join("home");
        std::fs::create_dir_all(&state_home).unwrap();

        let mcp_exe = layout
            .payload(&release)
            .join(layout.binary_subdir())
            .join("agentdocker");
        let agentd_exe = layout
            .payload(&release)
            .join(layout.binary_subdir())
            .join("agentd");

        let procs = vec![
            procinfo::Process {
                pid: 42424,
                ppid: 1,
                argv: vec![mcp_exe.display().to_string(), "mcp".into()],
            },
            procinfo::Process {
                pid: 42425,
                ppid: 1,
                argv: vec![
                    agentd_exe.display().to_string(),
                    "--home".into(),
                    state_home.display().to_string(),
                ],
            },
        ];

        let bin_links: BTreeSet<PathBuf> = layout.links().into_iter().map(|(p, _)| p).collect();
        let mut exempt = BTreeSet::new();
        exempt.insert(42425);

        // Before Step 1: owned service pid 42425 is exempt, live MCP 42424 blocks!
        let found = find_live_processes(
            &layout,
            &state_home,
            None,
            &procs,
            |pid| match pid {
                42424 => Some(mcp_exe.clone()),
                42425 => Some(agentd_exe.clone()),
                _ => None,
            },
            &bin_links,
            &exempt,
            true,
            false,
            false,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pid, 42424);
        assert_eq!(found[0].role, "agentdocker mcp");

        // After Step 1 (zero exemptions): surviving agentd 42425 also blocks!
        let after = find_live_processes(
            &layout,
            &state_home,
            None,
            &procs,
            |pid| match pid {
                42424 => Some(mcp_exe.clone()),
                42425 => Some(agentd_exe.clone()),
                _ => None,
            },
            &bin_links,
            &BTreeSet::new(),
            false,
            false,
            false,
        );
        assert_eq!(after.len(), 2);
    }

    #[test]
    fn e3_file_created_mid_purge_in_home_is_reported_not_failed() {
        let state_tmp = tempfile::tempdir().unwrap();
        let state_home = state_tmp.path().join("custom-home");
        dirs::secure_state_dir(&state_home).unwrap();
        dirs::mark_state_home(&state_home);
        // Simulate an external client writing a file into state_home right before remove_dir.
        let late = state_home.join("late-client.tmp");
        std::fs::write(&late, b"hi").unwrap();
        let mut retained = Vec::new();
        remove_dir_or_report_remaining(&state_home, &mut retained);
        assert!(state_home.exists());
        assert!(late.exists());
        assert!(retained.iter().any(|e| e.path == late));
    }
}
