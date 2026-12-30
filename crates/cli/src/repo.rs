//! `agentdocker repo` and `agentdocker repo clean`: inspect and remove what
//! AgentDocker has put in a git repository.
//!
//! Inspection (`agentdocker repo`) never starts `agentd` and never modifies
//! files. Cleaning (`agentdocker repo clean`) is person-only:
//! - When `agentd` is ready (`presence::Reading::Ready`), it runs in `agentd`
//!   via `Request::RepoClean` (fenced against concurrent worktree creations,
//!   checked with `actor.human` and `person_refusal`, and emitting
//!   `EventKind::RepoCleaned`).
//! - When `agentd` is positively absent (`presence::Reading::Vacant`), it
//!   verifies the caller is the person offline (`sender::ensure_person_offline`)
//!   and holds the repository ledger lock (`<home>/repos/<sha256>.lock`) for
//!   its entire run so a daemon autostarted mid-clean waits instead of writing
//!   files back.
//! - When `agentd` is starting, stopping, refusing, or ambiguous, offline
//!   cleaning is refused.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentdocker_core::repo::{RepoCleanPhase, RepoCleanReport, RepoFootprint};
use agentdocker_core::{HUMAN, Request, Response, paths};
use agentdocker_host::repo::{self as host_repo, CleanMode, OFFLINE_PROBE_MIN_AGE};
use agentdocker_host::{dirs, project};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Args, Subcommand};

use crate::client::Client;

#[derive(Args)]
pub struct RepoArgs {
    #[command(subcommand)]
    pub command: Option<RepoCommand>,
    /// Repository path (default: current directory).
    pub path: Option<PathBuf>,
    /// Exit 1 when anything removable of AgentDocker's is present in the repository.
    #[arg(help = "Exit with 1 if removable items remain", long_help)]
    #[arg(long)]
    pub leftovers: bool,
    /// Print JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum RepoCommand {
    /// Take out what AgentDocker put in a git repository (person-only).
    #[command(about = "Remove AgentDocker changes from the repository", long_about)]
    Clean(RepoCleanArgs),
}

#[derive(Args)]
pub struct RepoCleanArgs {
    /// Repository path (default: current directory).
    pub path: Option<PathBuf>,
    /// Preview what clean would remove and keep, saving a prepared receipt without changing the repository.
    #[arg(help = "Save a plan without removing anything", long_help)]
    #[arg(long, conflicts_with_all = ["apply", "show", "list"])]
    pub preview: bool,
    /// Apply a previously prepared repository clean receipt by id.
    #[arg(help = "Apply a saved cleanup plan", long_help)]
    #[arg(long, value_name = "ID", conflicts_with_all = ["preview", "show", "list", "path"])]
    pub apply: Option<String>,
    /// Show the redacted summary of a saved repository clean receipt by id.
    #[arg(help = "Show a saved plan with private details removed", long_help)]
    #[arg(long, value_name = "ID", conflicts_with_all = ["preview", "apply", "list", "path", "include_setup"])]
    pub show: Option<String>,
    /// List saved repository clean receipts (newest first).
    #[arg(help = "List the repository's saved cleanup receipts", long_help)]
    #[arg(long, conflicts_with_all = ["preview", "apply", "show", "path", "include_setup"])]
    pub list: bool,
    /// Also remove repo-local setup entries (--git-hook, repo-local hooks files) through `setup`'s own removal plan.
    #[arg(help = "Also remove repository setup entries", long_help)]
    #[arg(long)]
    pub include_setup: bool,
    /// Print JSON output.
    #[arg(long)]
    pub json: bool,
    /// Caller identity (defaults to this session / person).
    #[arg(help = "Agent or person making the request", long_help)]
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    pub from: Option<String>,
}

enum DaemonPresence {
    Ready,
    Vacant,
    Ambiguous(String),
}

async fn observe_daemon(home: &Path, socket: Option<&Path>) -> DaemonPresence {
    let socket_path = socket
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs::socket_path(home));
    #[cfg(unix)]
    {
        use agentdocker_host::presence::{self, Reading};
        let lock_path = paths::daemon_lock(home, &socket_path);
        let observation = presence::observe(
            &socket_path,
            &lock_path,
            Instant::now() + Duration::from_secs(2),
        )
        .await;
        match observation.reading() {
            Reading::Ready => DaemonPresence::Ready,
            Reading::Vacant => DaemonPresence::Vacant,
            _ => DaemonPresence::Ambiguous(observation.words()),
        }
    }
    #[cfg(not(unix))]
    {
        let client = Client::new(Some(socket_path)).with_start_timeout(None);
        match client.call(&Request::Ping).await {
            Ok(Response::Pong { .. }) => DaemonPresence::Ready,
            Ok(_) => DaemonPresence::Ambiguous("unexpected answer from agentd".to_owned()),
            Err(_) => DaemonPresence::Vacant,
        }
    }
}

/// One repository with AgentDocker footprints surfaced before uninstall/purge.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RepoLeftoverSummary {
    pub(crate) project_root: PathBuf,
    pub(crate) items: Vec<String>,
}

/// Inspect every repository tracked in `<home>/repos/*.json` ledgers (plus any
/// project the running daemon knows, without autostarting it) before
/// `desktop uninstall` or `desktop uninstall --purge`.
///
/// Refuses when `!(preview || keep_repos)` and any repository has leftovers or
/// a ledger cannot be read. Under `purge && keep_repos`, warns explicitly that
/// `<home>/repos/` ledgers are about to be removed so footprints will need to
/// be cleaned by hand later.
pub(crate) async fn before_uninstall_repos(
    home: &Path,
    preview: bool,
    keep_repos: bool,
    purge: bool,
    socket: Option<PathBuf>,
) -> Result<Vec<RepoLeftoverSummary>> {
    let ledgers = match host_repo::list_ledgers(home) {
        Ok(ledgers) => ledgers,
        Err(why) => {
            eprintln!(
                "repository ledgers under {} could not be read: {why}",
                host_repo::repos_dir(home).display()
            );
            ensure!(
                preview || keep_repos,
                "whether repositories still hold AgentDocker footprints is not known: fix what stopped the ledger check or pass `--keep-repos` to uninstall anyway"
            );
            return Ok(Vec::new());
        }
    };

    // Deduplicate candidate repositories by canonical common_git.
    let mut repos: std::collections::BTreeMap<PathBuf, PathBuf> = std::collections::BTreeMap::new();
    for ledger in ledgers {
        let common = project::canonical(&ledger.common_git);
        repos.entry(common).or_insert(ledger.project_root);
    }

    // Also include projects the daemon already knows (never autostarting it).
    if matches!(
        observe_daemon(home, socket.as_deref()).await,
        DaemonPresence::Ready
    ) {
        let client = Client::new(socket.clone()).with_start_timeout(None);
        if let Ok(Response::Agents { agents, .. }) = client
            .call(&Request::List {
                all: true,
                project: None,
                labels: Default::default(),
            })
            .await
        {
            for agent in agents {
                let candidate = agent
                    .project
                    .as_ref()
                    .map(|p| p.dir().to_path_buf())
                    .or_else(|| agent.spec.workdir.clone());
                if let Some(dir) = candidate
                    && dir.exists()
                    && let Ok((root, common)) = host_repo::resolve_repo(&dir)
                {
                    repos.entry(project::canonical(&common)).or_insert(root);
                }
            }
        }
    }

    let mut found = Vec::new();
    for (common_git, project_root) in repos {
        if !project_root.exists() || !common_git.exists() {
            continue;
        }
        let fp = match host_repo::inspect_repo(home, &project_root, &[], &HashMap::new()) {
            Ok(mut fp) => {
                if let Ok((entries, _kept)) =
                    crate::setup::guided::repo_setup_entries(&fp.project_root, &fp.common_git)
                {
                    fp.repo_setup = entries;
                }
                fp
            }
            Err(why) => {
                eprintln!(
                    "repository {} could not be checked for AgentDocker footprints: {why}",
                    project_root.display()
                );
                ensure!(
                    preview || keep_repos,
                    "whether {} still holds AgentDocker footprints is not known: run `agentdocker repo {}` or pass `--keep-repos`",
                    project_root.display(),
                    project_root.display()
                );
                continue;
            }
        };
        let mut items = Vec::new();
        if let Some(hook) = &fp.witness_hook
            && (hook.hook_is_ours
                || hook.chained_present
                || hook.lock_present
                || !hook.stale_temps.is_empty())
        {
            items.push("git post-commit witness hook".to_owned());
        }
        if let Some(ex) = &fp.exclude
            && !ex.rules.is_empty()
        {
            items.push(format!("{} info/exclude rule(s)", ex.rules.len()));
        }
        if !fp.worktrees.is_empty() {
            items.push(format!("{} AgentDocker worktree(s)", fp.worktrees.len()));
        }
        if !fp.probes.is_empty() {
            items.push(format!("{} probe file(s)", fp.probes.len()));
        }
        for entry in &fp.repo_setup {
            if !entry.is_agentfile_upgrade {
                items.push(format!("repo setup: {}", entry.path.display()));
            }
        }
        if !items.is_empty() {
            found.push(RepoLeftoverSummary {
                project_root: fp.project_root,
                items,
            });
        }
    }

    if found.is_empty() {
        return Ok(found);
    }

    eprintln!("Repositories still hold AgentDocker footprints:");
    for repo in &found {
        eprintln!(
            "  {} ({}) — run `agentdocker repo clean {}`",
            repo.project_root.display(),
            repo.items.join(", "),
            repo.project_root.display()
        );
    }
    if purge && (preview || keep_repos) {
        eprintln!(
            "note: `--purge` removes {}/repos/ ledgers; any kept repository footprints must be cleaned by hand afterward (the witness post-commit hook still lets commits through once the binary is gone)",
            home.display()
        );
    }
    ensure!(
        preview || keep_repos,
        "repositories still hold AgentDocker footprints: run `agentdocker repo clean <path>` first, or pass `--keep-repos` to uninstall and leave them"
    );
    Ok(found)
}

pub async fn run(args: RepoArgs, socket: Option<PathBuf>) -> Result<()> {
    match args.command {
        Some(RepoCommand::Clean(clean_args)) => run_clean(clean_args, socket).await,
        None => run_inspect(args.path, args.leftovers, args.json, socket).await,
    }
}

async fn busy_worktrees_from_daemon(
    home: &Path,
    project_root: &Path,
    common_git: &Path,
    socket: Option<PathBuf>,
) -> HashMap<PathBuf, String> {
    let mut busy = HashMap::new();
    let Ok(candidates) = host_repo::candidate_live_worktrees(home, project_root, common_git, &[])
    else {
        return busy;
    };
    if candidates.is_empty() {
        return busy;
    }
    let client = Client::new(socket).with_start_timeout(None);
    let agents = match client
        .call(&Request::List {
            all: false,
            project: None,
            labels: Default::default(),
        })
        .await
    {
        Ok(Response::Agents { agents, .. }) => agents,
        _ => return busy,
    };
    let leases = match client
        .call(&Request::Leases {
            agent: None,
            resource: None,
        })
        .await
    {
        Ok(Response::Leases { leases }) => leases,
        _ => Vec::new(),
    };

    for (wt, branch) in &candidates {
        if let Some(agent) = agents.iter().find(|record| {
            record.status.is_live()
                && (record
                    .project
                    .as_ref()
                    .is_some_and(|p| project::canonical(p.dir()).starts_with(wt))
                    || record
                        .spec
                        .workdir
                        .as_ref()
                        .is_some_and(|wd| project::canonical(wd).starts_with(wt)))
        }) {
            busy.insert(
                wt.clone(),
                format!(
                    "{} ({}) is working in this worktree",
                    agent.spec.name,
                    agent.id.short()
                ),
            );
            continue;
        }
        if let Some(lease) = leases.iter().find(|lease| {
            let key = &lease.resource;
            (key.kind() == "path" && project::canonical(Path::new(key.value())).starts_with(wt))
                || (key.kind() == "branch" && branch.as_deref().is_some_and(|b| key.value() == b))
        }) {
            let holder = agents
                .iter()
                .find(|a| a.id == lease.holder)
                .map(|a| a.spec.name.clone())
                .unwrap_or_else(|| lease.holder.short().to_owned());
            busy.insert(
                wt.clone(),
                format!("{holder} holds lease {}", lease.resource),
            );
        }
    }
    busy
}

async fn run_inspect(
    path: Option<PathBuf>,
    leftovers: bool,
    json: bool,
    socket: Option<PathBuf>,
) -> Result<()> {
    let home = dirs::home();
    let target = match path {
        Some(p) => p,
        None => std::env::current_dir().context("cannot read the current directory")?,
    };
    let (project_root, common_git) =
        host_repo::resolve_repo(&target).map_err(|why| anyhow!("{why}"))?;

    let busy = match observe_daemon(&home, socket.as_deref()).await {
        DaemonPresence::Ready => {
            busy_worktrees_from_daemon(&home, &project_root, &common_git, socket).await
        }
        DaemonPresence::Vacant | DaemonPresence::Ambiguous(_) => HashMap::new(),
    };

    let mut footprint =
        host_repo::inspect_repo(&home, &target, &[], &busy).map_err(|why| anyhow!("{why}"))?;
    let (setup_entries, setup_kept) =
        crate::setup::guided::repo_setup_entries(&footprint.project_root, &footprint.common_git)?;
    footprint.repo_setup = setup_entries;
    footprint.would_stay.extend(setup_kept);

    if json {
        println!("{}", serde_json::to_string_pretty(&footprint)?);
    } else {
        print!("{}", format_footprint(&footprint));
    }

    if leftovers && footprint.has_leftovers() {
        std::process::exit(1);
    }
    Ok(())
}

async fn run_clean(args: RepoCleanArgs, socket: Option<PathBuf>) -> Result<()> {
    let home = dirs::home();

    if let Some(id) = args.show.as_deref() {
        let receipt = host_repo::load_receipt(&home, id).map_err(|why| anyhow!("{why}"))?;
        let report = receipt.report();
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", format_report(&report));
        }
        return Ok(());
    }

    if args.list {
        let reports = host_repo::list_receipts(&home).map_err(|why| anyhow!("{why}"))?;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "receipts": reports }))?
            );
        } else if reports.is_empty() {
            println!("No repository clean receipts saved.");
        } else {
            for report in &reports {
                let phase = phase_word(report.phase);
                let mode = if report.offline { "offline" } else { "online" };
                println!(
                    "{}  {:<8}  {:<7}  {}",
                    report.id,
                    phase,
                    mode,
                    report.project_root.display()
                );
            }
        }
        return Ok(());
    }

    let (target_repo, prepared_setup_plan_id) = if let Some(id) = args.apply.as_deref() {
        let existing = host_repo::load_receipt(&home, id).map_err(|why| anyhow!("{why}"))?;
        ensure!(
            existing.phase == RepoCleanPhase::Prepared,
            "receipt `{id}` is in phase {}, not prepared",
            phase_word(existing.phase)
        );
        (existing.project_root, existing.setup_plan_id)
    } else {
        let raw = match args.path.clone() {
            Some(p) => p,
            None => std::env::current_dir().context("cannot read the current directory")?,
        };
        let (project_root, _) = host_repo::resolve_repo(&raw).map_err(|why| anyhow!("{why}"))?;
        (project_root, None)
    };

    let mut report = match observe_daemon(&home, socket.as_deref()).await {
        DaemonPresence::Ready => {
            let client = Client::new(socket).with_start_timeout(None);
            let from = crate::sender::resolve(&client, args.from.clone())
                .await?
                .unwrap_or_else(|| HUMAN.to_owned());
            match client
                .call(&Request::RepoClean {
                    from,
                    path: target_repo.clone(),
                    preview: args.preview,
                    plan_id: args.apply.clone(),
                })
                .await?
            {
                Response::RepoClean { report } => report,
                other => bail!("unexpected reply to repo_clean: {other:?}"),
            }
        }
        DaemonPresence::Vacant => {
            crate::sender::ensure_person_offline(args.from.as_deref())?;
            let (project_root, common_git) =
                host_repo::resolve_repo(&target_repo).map_err(|why| anyhow!("{why}"))?;
            let execution = if args.preview {
                host_repo::execute_clean(
                    &home,
                    &project_root,
                    &common_git,
                    CleanMode::Offline {
                        probe_min_age: OFFLINE_PROBE_MIN_AGE,
                    },
                    true,
                    None,
                    None,
                )
                .map_err(|why| anyhow!("{why}"))?
            } else {
                // Hold the repository ledger lock for the entire offline clean so
                // a daemon autostarted mid-clean waits instead of writing files back.
                let ledger_lock =
                    host_repo::acquire_lock(&home, &common_git, host_repo::LEDGER_LOCK_WAIT)
                        .map_err(|why| anyhow!("{why}"))?;
                let exec = host_repo::execute_clean(
                    &home,
                    &project_root,
                    &common_git,
                    CleanMode::Offline {
                        probe_min_age: OFFLINE_PROBE_MIN_AGE,
                    },
                    false,
                    args.apply.clone(),
                    Some(&ledger_lock),
                )
                .map_err(|why| anyhow!("{why}"))?;
                drop(ledger_lock);
                exec
            };
            execution.receipt.report()
        }
        DaemonPresence::Ambiguous(why) => {
            bail!(
                "cannot clean repository offline while agentd state is ambiguous ({why}); wait for agentd to finish starting or stopping, then retry"
            );
        }
    };

    // Optional repo-local setup removal runs ONLY after person checks passed,
    // delegating to `setup`'s own Format-2 plan saved under `<home>/setup/` so
    // setup's `History` stays intact.
    if args.apply.is_some()
        && let Some(setup_id) = prepared_setup_plan_id
    {
        let outcome = crate::setup::guided::apply_saved_setup_plan(&setup_id)?;
        attach_setup_outcome(&home, &mut report, outcome, false)?;
    } else if args.include_setup {
        if let Some(outcome) = crate::setup::guided::remove_repo_setup(
            &report.project_root,
            &report.common_git,
            args.preview,
        )? {
            attach_setup_outcome(&home, &mut report, outcome, args.preview)?;
        }
    } else if let Ok((entries, _)) =
        crate::setup::guided::repo_setup_entries(&report.project_root, &report.common_git)
        && entries.iter().any(|e| !e.is_agentfile_upgrade)
    {
        report.notes.push(
            "Repo-local setup entries remain; run `agentdocker setup --remove` or pass `--include-setup` to take them out."
                .to_owned(),
        );
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }

    Ok(())
}

fn attach_setup_outcome(
    home: &Path,
    report: &mut RepoCleanReport,
    outcome: crate::setup::guided::RepoSetupRemoval,
    preview: bool,
) -> Result<()> {
    let mut receipt = host_repo::load_receipt(home, &report.id).map_err(|why| anyhow!("{why}"))?;
    if let Some(plan_id) = outcome.plan_id {
        let note = if preview {
            format!(
                "Repo-local setup removal planned as setup plan {plan_id} ({} change{}); applying this clean applies it too.",
                outcome.changes,
                if outcome.changes == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "Repo-local setup entries removed through setup plan {plan_id} ({} change{}); undo with `agentdocker setup --undo {plan_id}`.",
                outcome.changes,
                if outcome.changes == 1 { "" } else { "s" }
            )
        };
        report.setup_plan_id = Some(plan_id.clone());
        report.notes.push(note.clone());
        receipt.setup_plan_id = Some(plan_id);
        receipt.notes.push(note);
    }
    if !outcome.kept.is_empty() {
        report.kept.extend(outcome.kept.iter().cloned());
        receipt.kept.extend(outcome.kept);
    }
    host_repo::save_receipt(home, &receipt).map_err(|why| anyhow!("{why}"))?;
    Ok(())
}

fn phase_word(phase: RepoCleanPhase) -> &'static str {
    match phase {
        RepoCleanPhase::Prepared => "prepared",
        RepoCleanPhase::Applying => "applying",
        RepoCleanPhase::Applied => "applied",
    }
}

fn format_footprint(fp: &RepoFootprint) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "Repository: {}", fp.project_root.display());
    let _ = writeln!(
        out,
        "Common git: {} ({})",
        fp.common_git.display(),
        if fp.ledger_present {
            "recorded in ledger"
        } else {
            "unrecorded"
        }
    );

    let nothing_present =
        !fp.has_leftovers() && fp.repo_setup.is_empty() && fp.would_stay.is_empty();
    if nothing_present {
        let _ = writeln!(
            out,
            "Nothing of AgentDocker's is present in this repository."
        );
        return out;
    }

    if let Some(hook) = &fp.witness_hook {
        let _ = writeln!(out, "\nWitness hook ({}):", hook.hooks_dir.display());
        if hook.hook_present {
            let _ = writeln!(
                out,
                "  - post-commit ({})",
                if hook.hook_is_ours {
                    "AgentDocker witness hook"
                } else {
                    "not AgentDocker's; would stay"
                }
            );
        }
        if hook.chained_present {
            let _ = writeln!(
                out,
                "  - post-commit.agentdocker-chained (person's hook moved aside; restored on clean)"
            );
        }
        if hook.lock_present {
            let _ = writeln!(out, "  - post-commit.agentdocker-lock");
        }
        for tmp in &hook.stale_temps {
            let _ = writeln!(out, "  - stale hook temp: {}", tmp.display());
        }
    }

    if let Some(exc) = &fp.exclude {
        let _ = writeln!(out, "\nExclude file ({}):", exc.path.display());
        if exc.comment_present {
            let _ = writeln!(out, "  - AgentDocker exclude comment present");
        }
        for rule in &exc.rules {
            let _ = writeln!(out, "  - rule: {rule}");
        }
    }

    if !fp.worktrees.is_empty() {
        let _ = writeln!(out, "\nWorktrees & dangling entries:");
        for wt in &fp.worktrees {
            let state = if wt.dangling { "dangling" } else { "live" };
            let branch = wt
                .branch
                .as_deref()
                .map(|b| format!(" [branch {b}]"))
                .unwrap_or_default();
            let keep = wt
                .would_keep
                .as_deref()
                .map(|why| format!(" — would stay: {why}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  - {} ({state}){branch}{keep}", wt.path.display());
        }
    }

    if !fp.made_dirs.is_empty() {
        let _ = writeln!(out, "\nDirectories AgentDocker created:");
        for dir in &fp.made_dirs {
            let _ = writeln!(out, "  - {}", dir.display());
        }
    }

    if !fp.probes.is_empty() {
        let _ = writeln!(out, "\nCrash probe files:");
        for probe in &fp.probes {
            let _ = writeln!(out, "  - {}", probe.display());
        }
    }

    if !fp.repo_setup.is_empty() {
        let _ = writeln!(out, "\nRepo-local setup & Agentfile upgrades:");
        for entry in &fp.repo_setup {
            if entry.is_agentfile_upgrade {
                let _ = writeln!(
                    out,
                    "  - {} ({}, your upgrade; not counted by --leftovers): {}",
                    entry.path.display(),
                    entry.channel,
                    entry.hint
                );
            } else {
                let _ = writeln!(
                    out,
                    "  - {} ({} {}): {}",
                    entry.path.display(),
                    entry.runtime,
                    entry.channel,
                    entry.hint
                );
            }
        }
    }

    if !fp.would_stay.is_empty() {
        let _ = writeln!(out, "\nWould stay if cleaned now:");
        for line in &fp.would_stay {
            let _ = writeln!(out, "  - {line}");
        }
    }

    out
}

fn format_report(report: &RepoCleanReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let heading = match report.phase {
        RepoCleanPhase::Prepared => "Preview",
        RepoCleanPhase::Applying => "Applying",
        RepoCleanPhase::Applied => "Cleaned",
    };
    let mode = if report.offline { "offline" } else { "online" };
    let _ = writeln!(
        out,
        "{heading} repository {} ({mode}, receipt {})",
        report.project_root.display(),
        report.id
    );

    let verb = if report.phase == RepoCleanPhase::Prepared {
        "Would remove"
    } else {
        "Removed"
    };
    let r = &report.removed;
    if !r.is_empty() {
        let _ = writeln!(out, "\n{verb}:");
        for wt in &r.worktrees {
            let _ = writeln!(out, "  - worktree: {}", wt.display());
        }
        for wt in &r.pruned_worktrees {
            let _ = writeln!(out, "  - dangling worktree entry: {}", wt.display());
        }
        for branch in &r.branches {
            let _ = writeln!(out, "  - merged branch: {branch}");
        }
        for dir in &r.dirs {
            let _ = writeln!(out, "  - empty directory: {}", dir.display());
        }
        if r.exclude_deleted {
            let _ = writeln!(out, "  - .git/info/exclude (created by AgentDocker)");
        } else {
            for rule in &r.exclude_rules {
                let _ = writeln!(out, "  - .git/info/exclude rule: {rule}");
            }
            if r.exclude_comment {
                let _ = writeln!(out, "  - .git/info/exclude comment");
            }
        }
        if r.hook_restored_from_chained {
            let _ = writeln!(
                out,
                "  - witness post-commit hook (restored post-commit.agentdocker-chained)"
            );
        } else if r.hook_removed {
            let _ = writeln!(out, "  - witness post-commit hook");
        }
        if r.hook_lock_removed {
            let _ = writeln!(out, "  - post-commit.agentdocker-lock");
        }
        for tmp in &r.hook_temps {
            let _ = writeln!(out, "  - stale hook temp: {}", tmp.display());
        }
        for probe in &r.probes {
            let _ = writeln!(out, "  - probe: {}", probe.display());
        }
    }

    if !report.kept.is_empty() {
        let _ = writeln!(out, "\nKept:");
        for item in &report.kept {
            let _ = writeln!(out, "  - {item}");
        }
    }

    if !report.notes.is_empty() {
        let _ = writeln!(out, "\nNotes:");
        for note in &report.notes {
            let _ = writeln!(out, "  - {note}");
        }
    }

    if report.phase == RepoCleanPhase::Prepared {
        let _ = writeln!(
            out,
            "\nApply this clean: agentdocker repo clean --apply {}",
            report.id
        );
    }

    out
}
