//! `agentdocker verdict` and `agentdocker gate`: a reviewer's word on a
//! branch at the commit it read, and whether a branch may land now. The
//! gate is the daemon's; this side turns a pull request or a branch into
//! the branch and the full commit it means, and can set the answer as a
//! commit status on GitHub, where any later commit starts without one.
//! `verdict --supersede <id>` is the person setting a verdict aside.
//! And `agentdocker report-commit`, what the post-commit hook of a worktree
//! AgentDocker created runs, so the daemon keeps who made each commit there
//! and refuses that agent's word on the branch.
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::client::Client;
use crate::sender;
use agentdocker_core::gate::{
    CodeVerdict, Findings, GATE_ROLE, Gate, SupersedeReason, WitnessFile,
};
use agentdocker_core::{HUMAN, Request, Response};
use anyhow::{Context, Result, bail, ensure};

/// How long a `git` or `gh` call may take.
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// The commit status context the gate sets.
pub const STATUS_CONTEXT: &str = "agentdocker/review";
/// Where a repository lists the GitHub Actions check runs a pull request's
/// head must pass before merge, read from the pull request's base branch.
pub const GATE_CONFIG_PATH: &str = ".config/agentdocker/gate.toml";
/// The most check-run pages read for one commit (`20 * 100 = 2,000` runs).
const MAX_CHECK_RUN_PAGES: usize = 20;
/// The most review-thread pages read for one pull request (`20 * 100 = 2,000` threads).
const MAX_THREAD_PAGES: usize = 20;

#[derive(clap::Args, Debug)]
pub struct VerdictArgs {
    /// Reviewer; defaults to this agent's identity, or `user` in a human terminal.
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID")]
    agent: Option<String>,
    /// The branch reviewed.
    #[arg(required_unless_present = "supersede")]
    branch: Option<String>,
    /// The commit you read: a full id, or anything `git rev-parse` turns into one here.
    #[arg(long, required_unless_present = "supersede")]
    head: Option<String>,
    /// The commit an earlier review read, when you read only what came after it.
    #[arg(long)]
    from: Option<String>,
    // One word is required unless a verdict is being set aside; the group
    // keeps it to one. (A plain `required` would be waived by the group
    // alone, a `required_unless_present` is not.)
    #[arg(
        long,
        group = "word",
        required_unless_present_any = ["changes", "none", "supersede"],
        visible_alias = "approve"
    )]
    /// Good to land at this commit (no important finding).
    pass: bool,
    #[arg(long, group = "word")]
    /// Not yet; say what to change in the note.
    changes: bool,
    #[arg(long, group = "word", visible_alias = "comment")]
    /// Read, and no verdict given: neither passes nor blocks.
    none: bool,
    /// Findings by severity, as `important,nit,pre-existing` counts (`0,1,0`). Absent, the verdict says its counts were not stated.
    #[arg(long, value_parser = parse_findings)]
    findings: Option<Findings>,
    /// When your review of this branch started (an RFC 3339 time, or a duration ago such as `90m` or `2h`): the window your model evidence is read in. Absent, the window is inferred and said so.
    #[arg(long, value_parser = parse_since)]
    since: Option<chrono::DateTime<chrono::Utc>>,
    /// Project id, root or unique prefix (default: the reviewer's, or this checkout's).
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// What you checked and what you found.
    note: Option<String>,
    /// Set a verdict aside by its id so it counts at no gate (the person only): the way
    /// out when a reviewer asked for changes and is gone.
    #[arg(
        long,
        value_name = "VERDICT",
        conflicts_with_all = ["branch", "head", "from", "pass", "changes", "none", "findings", "since", "note"]
    )]
    supersede: Option<String>,
    /// Why the verdict is set aside (with --supersede).
    // Its own conflicts too: clap waives a `requires` when anything the
    // required argument conflicts with is given.
    #[arg(
        long,
        requires = "supersede",
        conflicts_with_all = ["branch", "head", "from", "pass", "changes", "none", "findings", "since", "note"]
    )]
    reason: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct GateArgs {
    /// Asker; defaults to this agent's identity, or `user` in a human terminal.
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID")]
    agent: Option<String>,
    /// A pull request (`#402` or `402`, read with `gh`) or a branch.
    target: String,
    /// The commit to ask about (default: the pull request's head, or the branch's head on `origin` now).
    #[arg(long)]
    head: Option<String>,
    /// Whose approvals count, besides the person's (default: `reviewer`).
    #[arg(long)]
    role: Option<String>,
    /// Project id, root or unique prefix (default: the asker's, or this checkout's).
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// Additional GitHub Actions check run required on a pull request's head (repeatable; adds to `.config/agentdocker/gate.toml` on the base branch, never replaces or waives it).
    #[arg(long = "require-check", value_name = "NAME")]
    require_check: Vec<String>,
    /// Also set the answer as the `agentdocker/review` commit status on GitHub.
    #[arg(long)]
    publish: bool,
    /// Print the answer as JSON.
    #[arg(long)]
    json: bool,
}

/// A stated start: an RFC 3339 time, or a duration ago (`90m`, `2h`, `1d`).
fn parse_since(text: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(at.with_timezone(&chrono::Utc));
    }
    let (number, unit) = text.split_at(text.trim_end_matches(char::is_alphabetic).len());
    let amount = number
        .parse::<u64>()
        .ok()
        .and_then(|amount| i64::try_from(amount).ok())
        .ok_or_else(|| {
            "a start is an RFC 3339 time or a duration ago (`90m`, `2h`, `1d`)".to_owned()
        })?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err("a duration ago ends in s, m, h or d".to_owned()),
    };
    amount
        .checked_mul(seconds)
        .and_then(chrono::Duration::try_seconds)
        .and_then(|ago| chrono::Utc::now().checked_sub_signed(ago))
        .ok_or_else(|| "that start is further back than a time can be".to_owned())
}

const FINDINGS_FORM: &str = "findings are three counts, important,nit,pre-existing (`0,1,0`)";

fn parse_findings(text: &str) -> Result<Findings, String> {
    let counts: Vec<u32> = text
        .split(',')
        .map(|n| n.trim().parse::<u32>())
        .collect::<Result<_, _>>()
        .map_err(|_| FINDINGS_FORM.to_owned())?;
    match counts.as_slice() {
        [important, nit, pre_existing] => Ok(Findings {
            important: *important,
            nit: *nit,
            pre_existing: *pre_existing,
        }),
        _ => Err(FINDINGS_FORM.to_owned()),
    }
}

fn tool(argv: &[&str]) -> Result<String> {
    tool_with(&std::env::current_dir()?, argv, &[])
}

/// The environment a command is run in to be asked of the directory it
/// runs in, whatever repository this one's names: Git's own variables that
/// name one and `GH_REPO` are not inherited.
fn outside() -> Vec<(&'static str, Option<&'static std::ffi::OsStr>)> {
    agentdocker_host::project::REPOSITORY_ENV
        .into_iter()
        .chain(["GH_REPO"])
        .map(|name| (name, None))
        .collect()
}

/// What `argv` says of the repository `dir` is in ([`outside`]).
fn tool_of(dir: &Path, argv: &[&str]) -> Result<String> {
    tool_with(dir, argv, &outside())
}

fn tool_with(
    dir: &Path,
    argv: &[&str],
    environment: &[(&str, Option<&std::ffi::OsStr>)],
) -> Result<String> {
    let argv: Vec<String> = argv.iter().map(|&a| a.to_owned()).collect();
    let output = agentdocker_host::command::run_with_env(dir, &argv, TOOL_TIMEOUT, environment)
        .with_context(|| format!("cannot run {}", argv[0]))?;
    ensure!(
        output.success,
        "`{}` failed: {}",
        argv.join(" "),
        output.text.trim()
    );
    Ok(output.stdout.trim().to_owned())
}

/// The full id of the commit `reference` names here.
pub(crate) fn commit(reference: &str) -> Result<String> {
    tool(&[
        "git",
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{reference}^{{commit}}"),
    ])
    .with_context(|| format!("{reference} is not a commit this checkout knows"))
}

/// This checkout's root, for a project when none is named: of the
/// directory this runs in, whatever repository the environment names.
fn checkout_root() -> Result<PathBuf> {
    Ok(PathBuf::from(tool_of(
        &std::env::current_dir()?,
        &["git", "rev-parse", "--show-toplevel"],
    )?))
}

/// Whether the repository at `dir` holds `fingerprint`'s commit, for a
/// project that has one: what tells a path that holds another repository
/// now. Not whether it is still the oldest root of what is checked out,
/// which an orphan branch, a deepened clone or a merged history moves
/// within one repository. Nothing is walked and nothing fetched.
fn holds(dir: &Path, fingerprint: Option<&str>) -> bool {
    fingerprint.is_none_or(|commit| {
        let mut environment = outside();
        environment.push(("GIT_NO_LAZY_FETCH", Some(std::ffi::OsStr::new("1"))));
        !commit.is_empty()
            && commit.bytes().all(|b| b.is_ascii_hexdigit())
            && tool_with(
                dir,
                &["git", "cat-file", "-e", &format!("{commit}^{{commit}}")],
                &environment,
            )
            .is_ok()
    })
}

/// Whether `project`'s root, as the daemon recorded it, still is its: a
/// root of its own there, with the commit the project is known by.
fn still_there(project: &agentdocker_core::ProjectRef) -> bool {
    project.root.is_dir()
        && agentdocker_host::project::discover(&project.root).root == project.root
        && holds(&project.root, project.fingerprint.as_deref())
}

/// This checkout, when the daemon says the directory is project `id`'s and
/// the repository in it still holds what the project is known by. It may be
/// a clone no record names, and a repository that only took that history in
/// is another project by the daemon's word, which is asked for.
async fn own_checkout(
    client: &Client,
    id: &agentdocker_core::ProjectId,
    named: &[agentdocker_core::ProjectRef],
) -> Option<PathBuf> {
    let here = checkout_root().ok()?;
    let Response::Agents { agents, .. } = client
        .call(&Request::List {
            all: true,
            project: Some(here.display().to_string()),
            labels: Default::default(),
        })
        .await
        .ok()?
    else {
        return None;
    };
    let project = agents
        .into_iter()
        .filter_map(|record| record.project)
        .find(|project| project.id() == *id)?;
    let root = agentdocker_host::project::discover(&here).root;
    let is = match &project.fingerprint {
        Some(commit) => holds(&here, Some(commit)),
        None => named.iter().any(|project| project.root == root),
    };
    is.then_some(here)
}

/// The project to send: the one named, else none when an agent asks (the
/// daemon takes its own), else this checkout's.
/// The project a verdict or a gate names: the one given, else for the
/// person (by the `user` name or by their record's id, as
/// `AGENTDOCKER_AGENT_ID=$(agentdocker me)` sets it) this checkout's;
/// an agent's own the daemon knows.
pub(crate) async fn project(
    client: &Client,
    named: Option<String>,
    agent: &str,
) -> Result<Option<String>> {
    if named.is_some() {
        return Ok(named);
    }
    let person = agent == HUMAN
        || matches!(
            client.call(&Request::Inspect { agent: agent.to_owned() }).await,
            Ok(Response::Agent { agent }) if agent.spec.runtime == agentdocker_core::HUMAN_RUNTIME
        );
    if !person {
        return Ok(None);
    }
    Ok(Some(checkout_root()?.display().to_string()))
}

/// A pull request number, from `#402` or `402`.
fn pull_request(target: &str) -> Option<u64> {
    target
        .strip_prefix('#')
        .unwrap_or(target)
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

/// The project a read of a pull request is of, as the daemon names it, and
/// the root its number is read in. A number names another change in every
/// repository, so the two are one: a project named by its root (an
/// absolute path) is read there; one named by id or prefix is the daemon's
/// to resolve, and read in this checkout when it is the project's, else in
/// the one root its records give that still is (clones share an id, so
/// there may be several, and none is guessed); with none named, the asking
/// agent's own project, or for the person this checkout.
async fn pr_project(
    client: &Client,
    named: Option<String>,
    agent: &str,
) -> Result<(PathBuf, String)> {
    use agentdocker_core::HUMAN_RUNTIME;
    let unknown = |project: &str| {
        format!(
            "no record here gives project {project}'s repository as it is now, where the pull request number would be read: name the branch, or pass the project's root as --project"
        )
    };
    match named {
        Some(root) if Path::new(&root).is_absolute() => Ok((PathBuf::from(&root), root)),
        Some(selector) => {
            let Response::Agents { agents, .. } = client
                .call(&Request::List {
                    all: true,
                    project: Some(selector.clone()),
                    labels: Default::default(),
                })
                .await?
            else {
                bail!("the daemon did not resolve project {selector}");
            };
            let named: Vec<agentdocker_core::ProjectRef> = agents
                .into_iter()
                .filter_map(|record| record.project)
                .collect();
            let id = named.first().with_context(|| unknown(&selector))?.id();
            if let Some(here) = own_checkout(client, &id, &named).await {
                return Ok((here, id.to_string()));
            }
            let mut roots: Vec<PathBuf> = named
                .iter()
                .filter(|project| still_there(project))
                .map(|project| project.root.clone())
                .collect();
            roots.sort();
            roots.dedup();
            ensure!(
                roots.len() < 2,
                "project {id} has several repositories here, and a pull request number names another change in each: pass one as --project, run this from one, or name the branch ({})",
                roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let root = roots.pop().with_context(|| unknown(&selector))?;
            Ok((root, id.to_string()))
        }
        None => {
            let record = if agent == HUMAN {
                None
            } else {
                match client
                    .call(&Request::Inspect {
                        agent: agent.to_owned(),
                    })
                    .await?
                {
                    Response::Agent { agent } => Some(agent),
                    _ => bail!("the daemon did not say who is asking"),
                }
            };
            match record.filter(|record| record.spec.runtime != HUMAN_RUNTIME) {
                Some(record) => {
                    let project = record.project.with_context(|| unknown("of the asker"))?;
                    let id = project.id();
                    ensure!(still_there(&project), unknown(id.as_str()));
                    Ok((project.root, id.to_string()))
                }
                None => {
                    let here = checkout_root()?;
                    let root = here.display().to_string();
                    Ok((here, root))
                }
            }
        }
    }
}

/// The branch pull request `number` is of, as `gh` reads it in `dir`, the
/// repository chosen for the read, whatever `GH_REPO` or Git's own
/// variables name.
fn pr_branch(gh: &str, dir: &Path, number: u64) -> Result<String> {
    let found = tool_of(
        dir,
        &[
            gh,
            "pr",
            "view",
            &number.to_string(),
            "--json",
            "headRefName",
        ],
    )?;
    let found: serde_json::Value =
        serde_json::from_str(&found).context("`gh pr view` gave no pull request")?;
    Ok(found["headRefName"]
        .as_str()
        .context("the pull request names no branch")?
        .to_owned())
}

/// The branch a read names, and its project: a pull request's branch in
/// its project's repository, else the branch as given.
async fn read_target(
    client: &Client,
    target: &str,
    named: Option<String>,
    agent: &str,
) -> Result<(String, Option<String>)> {
    match pull_request(target) {
        Some(number) => {
            let (dir, project) = pr_project(client, named, agent).await?;
            Ok((pr_branch("gh", &dir, number)?, Some(project)))
        }
        None => Ok((target.to_owned(), project(client, named, agent).await?)),
    }
}

/// The branch and commit a branch-target gate is asked about.
fn branch_target_head(branch: &str, head: Option<&str>) -> Result<String> {
    match head {
        Some(head) => commit(head),
        None => remote_head(branch),
    }
}

/// Whether a pull request meets all merge conditions (review pass, zero open
/// review threads, and required CI checks green or unconfigured).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum MergeState {
    Ready,
    Waiting,
}

impl MergeState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Waiting => "waiting",
        }
    }
}

/// Aggregate state of the required GitHub Actions check runs on a pull
/// request's exact head commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CiState {
    Green,
    Pending,
    Failed,
    Cancelled,
    Missing,
    Unknown,
    Unconfigured,
}

impl CiState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
            Self::Unconfigured => "unconfigured",
        }
    }

    fn allows_merge(self) -> bool {
        matches!(self, Self::Green | Self::Unconfigured)
    }
}

/// State of one required GitHub Actions check run on the exact head commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckState {
    Green,
    Pending,
    Failed,
    Cancelled,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct CheckOutcome {
    name: String,
    state: CheckState,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct CiEvaluation {
    state: CiState,
    conflict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    checks: Vec<CheckOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct OpenThread {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
    author: String,
    summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ThreadsEvaluation {
    Counted { open: usize, items: Vec<OpenThread> },
    Unknown { reason: String },
}

impl ThreadsEvaluation {
    fn allows_merge(&self) -> bool {
        matches!(self, Self::Counted { open: 0, .. })
    }

    fn token(&self) -> String {
        match self {
            Self::Counted { open, .. } => open.to_string(),
            Self::Unknown { .. } => "unknown".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrGateEvaluation {
    pr: u64,
    base_ref: String,
    merge: MergeState,
    threads: ThreadsEvaluation,
    ci: CiEvaluation,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GateConfigFile {
    required_checks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BaseConfig {
    /// Base branch has no `.config/agentdocker/gate.toml`.
    Absent,
    /// Valid required check names read from the base branch commit.
    Checks(Vec<String>),
    /// File existed on base branch but could not be read or parsed, or GitHub failed.
    Invalid(String),
}

fn parse_gate_config(text: &str) -> Result<Vec<String>, String> {
    let parsed: GateConfigFile =
        toml::from_str(text).map_err(|error| format!("invalid {GATE_CONFIG_PATH}: {error}"))?;
    let mut checks = Vec::new();
    for raw in parsed.required_checks {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "invalid {GATE_CONFIG_PATH}: required_checks contains an empty name"
            ));
        }
        if !checks.iter().any(|existing| existing == trimmed) {
            checks.push(trimmed.to_owned());
        }
    }
    if checks.is_empty() {
        return Err(format!(
            "invalid {GATE_CONFIG_PATH}: required_checks must list at least one check"
        ));
    }
    Ok(checks)
}

/// Combine the base branch's config with repeatable `--require-check` flags.
/// Flags only add to the base list; they never replace or waive a base check,
/// and never turn an invalid/unreadable base config green.
fn resolve_required_checks(
    base: BaseConfig,
    extra: &[String],
) -> Result<Option<Vec<String>>, String> {
    match base {
        BaseConfig::Invalid(reason) => Err(reason),
        BaseConfig::Absent => {
            if extra.is_empty() {
                return Ok(None);
            }
            let mut checks = Vec::new();
            for name in extra {
                if !checks.iter().any(|existing| existing == name) {
                    checks.push(name.clone());
                }
            }
            Ok(Some(checks))
        }
        BaseConfig::Checks(mut checks) => {
            for name in extra {
                if !checks.iter().any(|existing| existing == name) {
                    checks.push(name.clone());
                }
            }
            Ok(Some(checks))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct GitHubCheckApp {
    slug: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct GitHubCheckRun {
    id: u64,
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    app: Option<GitHubCheckApp>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct GitHubCheckRunsPage {
    check_runs: Vec<GitHubCheckRun>,
}

fn classify_check_run(run: &GitHubCheckRun) -> CheckState {
    if !run.status.eq_ignore_ascii_case("completed") {
        return CheckState::Pending;
    }
    match run
        .conclusion
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("success") => CheckState::Green,
        Some("cancelled") => CheckState::Cancelled,
        // `failure`, `timed_out`, `action_required`, `startup_failure`,
        // `skipped`, `neutral`, `stale`, missing, or unknown: never green.
        _ => CheckState::Failed,
    }
}

fn evaluate_ci(
    required: &[String],
    head: &str,
    runs: &[GitHubCheckRun],
    conflict: bool,
) -> CiEvaluation {
    let mut checks = Vec::with_capacity(required.len());
    for name in required {
        let latest = runs
            .iter()
            .filter(|run| {
                run.head_sha == head
                    && run.name == *name
                    && run
                        .app
                        .as_ref()
                        .and_then(|app| app.slug.as_deref())
                        .is_some_and(|slug| slug == "github-actions")
            })
            .max_by_key(|run| run.id);
        let outcome = match latest {
            None => CheckOutcome {
                name: name.clone(),
                state: CheckState::Missing,
                status: None,
                conclusion: None,
                id: None,
            },
            Some(run) => CheckOutcome {
                name: name.clone(),
                state: classify_check_run(run),
                status: Some(run.status.clone()),
                conclusion: run.conclusion.clone(),
                id: Some(run.id),
            },
        };
        checks.push(outcome);
    }
    let state = if checks.iter().any(|c| c.state == CheckState::Failed) {
        CiState::Failed
    } else if checks.iter().any(|c| c.state == CheckState::Cancelled) {
        CiState::Cancelled
    } else if checks.iter().any(|c| c.state == CheckState::Missing) {
        CiState::Missing
    } else if checks.iter().any(|c| c.state == CheckState::Pending) {
        CiState::Pending
    } else {
        CiState::Green
    };
    CiEvaluation {
        state,
        conflict,
        reason: None,
        checks,
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
struct GraphQlThreadCommentAuthor {
    login: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct GraphQlThreadComment {
    author: Option<GraphQlThreadCommentAuthor>,
    body: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct GraphQlThreadComments {
    #[serde(default)]
    nodes: Vec<Option<GraphQlThreadComment>>,
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlReviewThread {
    is_resolved: bool,
    is_outdated: bool,
    path: Option<String>,
    line: Option<u64>,
    comments: Option<GraphQlThreadComments>,
}

fn first_prose_line(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("<!--")
            || trimmed.chars().all(|c| matches!(c, '-' | '*' | '_'))
        {
            continue;
        }
        return trimmed.to_owned();
    }
    String::new()
}

/// Same rule as `scripts/pr_threads.py`: unresolved and not outdated.
fn filter_open_threads(threads: &[GraphQlReviewThread]) -> Vec<OpenThread> {
    threads
        .iter()
        .filter(|thread| !thread.is_resolved && !thread.is_outdated)
        .map(|thread| {
            let first = thread
                .comments
                .as_ref()
                .and_then(|c| c.nodes.first())
                .and_then(|c| c.as_ref());
            let author = first
                .and_then(|c| c.author.as_ref())
                .and_then(|a| a.login.as_deref())
                .unwrap_or("unknown")
                .to_owned();
            let summary = first
                .and_then(|c| c.body.as_deref())
                .map(first_prose_line)
                .unwrap_or_default();
            OpenThread {
                path: thread.path.clone(),
                line: thread.line,
                author,
                summary,
            }
        })
        .collect()
}

fn pr_merge_state(gate: &Gate, threads: &ThreadsEvaluation, ci: &CiEvaluation) -> MergeState {
    if gate.approved() && threads.allows_merge() && ci.state.allows_merge() {
        MergeState::Ready
    } else {
        MergeState::Waiting
    }
}

fn check_detail(check: &CheckOutcome) -> String {
    let status = match check.state {
        CheckState::Green => "success".to_owned(),
        CheckState::Missing => "missing".to_owned(),
        CheckState::Cancelled => "cancelled".to_owned(),
        CheckState::Pending => check
            .status
            .as_deref()
            .unwrap_or("pending")
            .to_ascii_lowercase(),
        CheckState::Failed => check
            .conclusion
            .as_deref()
            .unwrap_or("failed")
            .to_ascii_lowercase(),
    };
    format!("{}: {status}", check.name)
}

fn pr_human_line(gate: &Gate, branch: &str, head: &str, eval: &PrGateEvaluation) -> String {
    if eval.merge == MergeState::Ready {
        let reviewer = gate
            .verdict()
            .map(who)
            .unwrap_or_else(|| "unknown".to_owned());
        let ci_word = match eval.ci.state {
            CiState::Green => format!(
                "CI green ({}/{})",
                eval.ci.checks.len(),
                eval.ci.checks.len()
            ),
            CiState::Unconfigured => "CI unconfigured".to_owned(),
            other => format!("CI {}", other.as_str()),
        };
        return format!(
            "mergeable: #{} {branch} at {} (review approved by {reviewer}; threads 0 open; {ci_word})",
            eval.pr,
            short(head)
        );
    }
    let mut missing = Vec::new();
    if !gate.approved() {
        missing.push(format!("review: {}", said(gate, branch, head)));
    }
    match &eval.threads {
        ThreadsEvaluation::Counted { open: 0, .. } => {}
        ThreadsEvaluation::Counted { open, .. } => {
            missing.push(format!("threads: {open} open"));
        }
        ThreadsEvaluation::Unknown { reason } => {
            missing.push(format!("threads: unknown ({reason})"));
        }
    }
    if !eval.ci.state.allows_merge() {
        let mut ci_msg = match eval.ci.state {
            CiState::Unknown => format!(
                "CI unknown ({})",
                eval.ci
                    .reason
                    .as_deref()
                    .unwrap_or("GitHub checks could not be read")
            ),
            other => {
                let failing: Vec<String> = eval
                    .ci
                    .checks
                    .iter()
                    .filter(|c| c.state != CheckState::Green)
                    .map(check_detail)
                    .collect();
                if failing.is_empty() {
                    format!("CI {}", other.as_str())
                } else {
                    format!("CI {} ({})", other.as_str(), failing.join(", "))
                }
            }
        };
        if eval.ci.conflict && eval.ci.state == CiState::Missing {
            ci_msg.push_str(&format!(
                "; pull request conflicts with {} (no CI run until resolved)",
                eval.base_ref
            ));
        }
        missing.push(ci_msg);
    }
    format!(
        "waiting: #{} {branch} at {} — {}",
        eval.pr,
        short(head),
        missing.join("; ")
    )
}

/// One parseable line for `agentdocker gate <PR>`: keeps `gate=<review state>`
/// first with its existing meaning, adds `merge=`, `ci=`, and `threads=` as
/// single `key=value` tokens, and keeps `by=<reviewer>` last.
fn pr_machine_line(gate: &Gate, branch: &str, head: &str, eval: &PrGateEvaluation) -> String {
    let mut line = format!(
        "gate={} merge={} ci={} threads={} branch={branch} head={head}",
        gate.as_str(),
        eval.merge.as_str(),
        eval.ci.state.as_str(),
        eval.threads.token()
    );
    if let Some(verdict) = gate.verdict() {
        line.push(' ');
        line.push_str(&verdict.line());
    }
    line
}

fn graphql_error(value: &serde_json::Value) -> Option<String> {
    let errors = value.get("errors")?.as_array()?;
    if errors.is_empty() {
        return None;
    }
    let messages: Vec<&str> = errors
        .iter()
        .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
        .collect();
    if messages.is_empty() {
        Some("GitHub GraphQL returned an error".to_owned())
    } else {
        Some(messages.join("; "))
    }
}

fn repo_owner_name(gh: &str, dir: &Path) -> Result<(String, String)> {
    let raw = tool_of(dir, &[gh, "repo", "view", "--json", "owner,name"])
        .context("cannot read repository owner and name with `gh`")?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).context("`gh repo view` did not return valid JSON")?;
    let owner = value["owner"]["login"]
        .as_str()
        .context("`gh repo view` named no owner")?
        .to_owned();
    let name = value["name"]
        .as_str()
        .context("`gh repo view` named no repository name")?
        .to_owned();
    Ok((owner, name))
}

struct PrSnapshot {
    branch: String,
    head: String,
    base_ref: String,
    base_oid: String,
    conflict: bool,
    threads: ThreadsEvaluation,
}

const PR_SNAPSHOT_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefName
      headRefOid
      baseRefName
      baseRefOid
      baseRef { target { oid } }
      mergeable
      mergeStateStatus
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          isResolved
          isOutdated
          path
          line
          comments(first: 1) { nodes { author { login } body } }
        }
      }
    }
  }
}
"#;

fn fetch_pr_snapshot(
    gh: &str,
    dir: &Path,
    owner: &str,
    name: &str,
    number: u64,
) -> Result<PrSnapshot> {
    let owner_arg = format!("owner={owner}");
    let name_arg = format!("name={name}");
    let number_arg = format!("number={number}");
    let query_arg = format!("query={PR_SNAPSHOT_QUERY}");
    let mut after: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut head: Option<String> = None;
    let mut base_ref: Option<String> = None;
    let mut base_oid: Option<String> = None;
    let mut conflict = false;
    let mut raw_threads: Vec<GraphQlReviewThread> = Vec::new();
    let mut pages = 0usize;
    let mut threads_error: Option<String> = None;

    loop {
        pages += 1;
        if pages > MAX_THREAD_PAGES {
            threads_error = Some(format!(
                "pull request #{number} has more than {} pages of review threads",
                MAX_THREAD_PAGES
            ));
            break;
        }
        let mut argv: Vec<&str> = vec![
            gh,
            "api",
            "graphql",
            "-f",
            &query_arg,
            "-F",
            &owner_arg,
            "-F",
            &name_arg,
            "-F",
            &number_arg,
        ];
        let after_arg;
        if let Some(cursor) = &after {
            after_arg = format!("after={cursor}");
            argv.push("-F");
            argv.push(&after_arg);
        }
        let raw = match tool_of(dir, &argv) {
            Ok(raw) => raw,
            Err(error) => {
                if branch.is_none() {
                    return Err(error)
                        .with_context(|| format!("cannot read pull request #{number}"));
                }
                threads_error = Some(format!("{error:#}"));
                break;
            }
        };
        let value: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                if branch.is_none() {
                    return Err(error).context("`gh api graphql` did not return valid JSON");
                }
                threads_error = Some(format!("invalid GraphQL JSON: {error}"));
                break;
            }
        };
        if let Some(err) = graphql_error(&value) {
            if branch.is_none() {
                bail!("GitHub GraphQL error reading pull request #{number}: {err}");
            }
            threads_error = Some(err);
            break;
        }
        let pr = &value["data"]["repository"]["pullRequest"];
        if pr.is_null() {
            bail!("pull request #{number} was not found");
        }
        if branch.is_none() {
            branch = Some(
                pr["headRefName"]
                    .as_str()
                    .context("the pull request names no branch")?
                    .to_owned(),
            );
            head = Some(
                pr["headRefOid"]
                    .as_str()
                    .context("the pull request names no head commit")?
                    .to_owned(),
            );
            base_ref = Some(
                pr["baseRefName"]
                    .as_str()
                    .context("the pull request names no base branch")?
                    .to_owned(),
            );
            let oid = pr["baseRef"]["target"]["oid"]
                .as_str()
                .or_else(|| pr["baseRefOid"].as_str())
                .context("the pull request names no base commit")?;
            base_oid = Some(oid.to_owned());
            conflict = pr["mergeable"].as_str() == Some("CONFLICTING")
                || pr["mergeStateStatus"].as_str() == Some("DIRTY");
        }
        let page = &pr["reviewThreads"];
        let nodes = page["nodes"]
            .as_array()
            .context("the pull request review threads did not list nodes")?;
        for node in nodes {
            if node.is_null() {
                continue;
            }
            match serde_json::from_value::<GraphQlReviewThread>(node.clone()) {
                Ok(thread) => raw_threads.push(thread),
                Err(error) => {
                    threads_error = Some(format!("cannot parse review thread: {error}"));
                    break;
                }
            }
        }
        if threads_error.is_some() {
            break;
        }
        if !page["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false) {
            break;
        }
        match page["pageInfo"]["endCursor"].as_str() {
            Some(cursor) => after = Some(cursor.to_owned()),
            None => {
                threads_error =
                    Some("review threads pageInfo had hasNextPage without endCursor".to_owned());
                break;
            }
        }
    }

    let threads = match threads_error {
        Some(reason) => ThreadsEvaluation::Unknown { reason },
        None => {
            let items = filter_open_threads(&raw_threads);
            let open = items.len();
            ThreadsEvaluation::Counted { open, items }
        }
    };

    Ok(PrSnapshot {
        branch: branch.context("the pull request names no branch")?,
        head: head.context("the pull request names no head commit")?,
        base_ref: base_ref.context("the pull request names no base branch")?,
        base_oid: base_oid.context("the pull request names no base commit")?,
        conflict,
        threads,
    })
}

const BASE_CONFIG_QUERY: &str = r#"
query($owner: String!, $name: String!, $expr: String!) {
  repository(owner: $owner, name: $name) {
    object(expression: $expr) {
      __typename
      ... on Blob {
        text
        isBinary
      }
    }
  }
}
"#;

fn fetch_base_config(gh: &str, dir: &Path, owner: &str, name: &str, base_oid: &str) -> BaseConfig {
    if !agentdocker_core::gate::full_commit(base_oid) {
        return BaseConfig::Invalid(format!("base commit {base_oid:?} is not a full commit id"));
    }
    let query_arg = format!("query={BASE_CONFIG_QUERY}");
    let owner_arg = format!("owner={owner}");
    let name_arg = format!("name={name}");
    let expr_arg = format!("expr={base_oid}:{GATE_CONFIG_PATH}");
    let raw = match tool_of(
        dir,
        &[
            gh, "api", "graphql", "-f", &query_arg, "-F", &owner_arg, "-F", &name_arg, "-F",
            &expr_arg,
        ],
    ) {
        Ok(raw) => raw,
        Err(error) => {
            return BaseConfig::Invalid(format!(
                "cannot read {GATE_CONFIG_PATH} from base commit: {error:#}"
            ));
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            return BaseConfig::Invalid(format!(
                "invalid GraphQL JSON reading {GATE_CONFIG_PATH}: {error}"
            ));
        }
    };
    if let Some(err) = graphql_error(&value) {
        return BaseConfig::Invalid(format!(
            "GitHub GraphQL error reading {GATE_CONFIG_PATH}: {err}"
        ));
    }
    let object = &value["data"]["repository"]["object"];
    if object.is_null() {
        return BaseConfig::Absent;
    }
    if object["__typename"].as_str() != Some("Blob")
        || object["isBinary"].as_bool().unwrap_or(false)
    {
        return BaseConfig::Invalid(format!(
            "{GATE_CONFIG_PATH} on base branch is not a text file"
        ));
    }
    let Some(text) = object["text"].as_str() else {
        return BaseConfig::Invalid(format!("{GATE_CONFIG_PATH} on base branch has no text"));
    };
    match parse_gate_config(text) {
        Ok(checks) => BaseConfig::Checks(checks),
        Err(reason) => BaseConfig::Invalid(reason),
    }
}

fn fetch_check_runs(
    gh: &str,
    dir: &Path,
    owner: &str,
    name: &str,
    head: &str,
) -> Result<Vec<GitHubCheckRun>> {
    let mut runs = Vec::new();
    for page in 1..=MAX_CHECK_RUN_PAGES {
        let endpoint =
            format!("repos/{owner}/{name}/commits/{head}/check-runs?per_page=100&page={page}");
        let raw = tool_of(dir, &[gh, "api", &endpoint])
            .with_context(|| format!("cannot read GitHub check runs for {}", short(head)))?;
        let parsed: GitHubCheckRunsPage =
            serde_json::from_str(&raw).context("GitHub check-runs response did not parse")?;
        let count = parsed.check_runs.len();
        runs.extend(parsed.check_runs);
        if count < 100 {
            return Ok(runs);
        }
    }
    bail!(
        "commit {} has more than {} pages of check runs",
        short(head),
        MAX_CHECK_RUN_PAGES
    );
}

fn commit_in(dir: &Path, reference: &str) -> Result<String> {
    tool_of(
        dir,
        &[
            "git",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .with_context(|| format!("{reference} is not a commit this checkout knows"))
}

fn evaluate_pr_github(
    gh: &str,
    dir: &Path,
    number: u64,
    head_override: Option<&str>,
    extra_checks: &[String],
) -> Result<(String, String, String, ThreadsEvaluation, CiEvaluation)> {
    let (owner, name) = repo_owner_name(gh, dir)?;
    let snapshot = fetch_pr_snapshot(gh, dir, &owner, &name, number)?;
    let head = match head_override {
        Some(h) if agentdocker_core::gate::full_commit(h) => h.to_owned(),
        Some(h) => commit_in(dir, h)?,
        None => snapshot.head,
    };
    let base_config = fetch_base_config(gh, dir, &owner, &name, &snapshot.base_oid);
    let ci = match resolve_required_checks(base_config, extra_checks) {
        Err(reason) => CiEvaluation {
            state: CiState::Unknown,
            conflict: snapshot.conflict,
            reason: Some(reason),
            checks: Vec::new(),
        },
        Ok(None) => CiEvaluation {
            state: CiState::Unconfigured,
            conflict: snapshot.conflict,
            reason: None,
            checks: Vec::new(),
        },
        Ok(Some(required)) => match fetch_check_runs(gh, dir, &owner, &name, &head) {
            Ok(runs) => evaluate_ci(&required, &head, &runs, snapshot.conflict),
            Err(error) => CiEvaluation {
                state: CiState::Unknown,
                conflict: snapshot.conflict,
                reason: Some(format!("{error:#}")),
                checks: Vec::new(),
            },
        },
    };
    Ok((
        snapshot.branch,
        head,
        snapshot.base_ref,
        snapshot.threads,
        ci,
    ))
}

/// The branch's head on `origin` as it is now, asked of the remote rather
/// than read from a tracking ref a fetch may not have updated. Not found
/// is an error, never a commit taken from somewhere else: name one with
/// `--head` to ask about a branch `origin` does not have.
fn remote_head(branch: &str) -> Result<String> {
    let listed = tool(&[
        "git",
        "ls-remote",
        "--end-of-options",
        "origin",
        &format!("refs/heads/{branch}"),
    ])
    .context("cannot ask origin for the branch's head; name the commit with --head")?;
    let head = listed
        .lines()
        .find_map(|line| line.split_whitespace().next())
        .filter(|commit| agentdocker_core::gate::full_commit(commit))
        .with_context(|| {
            format!("origin has no branch {branch}; name the commit to ask about with --head")
        })?;
    Ok(head.to_owned())
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(8)]
}

/// The reviewer, its runtime and what it found, as a person reads it:
/// `reviewer-1 (codex; important 0, nit 1, pre-existing 0)`.
/// Who gave it, in what, and what they found: the name and the runtime
/// are what a record said, shown with any control or direction mark
/// written out.
fn who(v: &CodeVerdict) -> String {
    use crate::out::text::shown;
    format!(
        "{} ({}; {})",
        shown(&v.by_name),
        shown(v.runtime_said()),
        v.findings.said_as(v.findings_presence)
    )
}

/// One line saying what the gate said.
fn said(gate: &Gate, branch: &str, head: &str) -> String {
    match gate {
        Gate::Approved { verdict } => {
            format!("approved: {branch} at {} by {}", short(head), who(verdict))
        }
        Gate::Changes { verdict } => format!(
            "changes asked: {branch} by {} at {}",
            who(verdict),
            short(&verdict.head)
        ),
        Gate::Stale { verdict } => format!(
            "stale: {branch} was passed at {} by {}; {}..{} is unreviewed",
            short(&verdict.head),
            who(verdict),
            short(&verdict.head),
            short(head)
        ),
        Gate::Missing => format!("unreviewed: nobody who counts has passed {branch}"),
    }
}

/// One line for each verdict set aside at `role`'s gate: which it was,
/// whose, and who set it aside.
fn set_aside(superseded: &[CodeVerdict], role: &str) -> Vec<String> {
    superseded
        .iter()
        .filter_map(|verdict| {
            let mark = verdict.superseded_at(role)?;
            let why = match mark.reason {
                SupersedeReason::ReviewerEnded => {
                    format!(
                        "{} has left; {} passed since",
                        verdict.by_name, mark.by_name
                    )
                }
                SupersedeReason::Person => format!("set aside by {}", mark.by_name),
            };
            Some(format!(
                "superseded: {} by {} at {} (verdict {}): {why}",
                verdict.verdict,
                verdict.by_name,
                short(&verdict.head),
                verdict.id
            ))
        })
        .collect()
}

/// The commit status that says the same, with the counts and the
/// reviewer's runtime: GitHub keeps it on this commit only, so a later
/// one starts without it.
fn status(gate: &Gate) -> (&'static str, String) {
    let description = match gate {
        Gate::Approved { verdict } => format!("pass by {}", who(verdict)),
        Gate::Changes { verdict } => format!("changes by {}", who(verdict)),
        Gate::Stale { verdict } => format!(
            "pass at {} by {}; later commits unreviewed",
            short(&verdict.head),
            who(verdict)
        ),
        Gate::Missing => "not reviewed".to_owned(),
    };
    let state = match gate {
        Gate::Approved { .. } => "success",
        Gate::Changes { .. } => "failure",
        Gate::Stale { .. } | Gate::Missing => "pending",
    };
    (state, description.chars().take(140).collect())
}

fn publish(dir: &Path, gate: &Gate, head: &str) -> Result<()> {
    let (state, description) = status(gate);
    tool_of(
        dir,
        &[
            "gh",
            "api",
            "--method",
            "POST",
            &format!("repos/{{owner}}/{{repo}}/statuses/{head}"),
            "-f",
            &format!("state={state}"),
            "-f",
            &format!("context={STATUS_CONTEXT}"),
            "-f",
            &format!("description={description}"),
        ],
    )
    .context("cannot set the commit status on GitHub")?;
    Ok(())
}

pub async fn verdict(client: &Client, args: VerdictArgs) -> Result<()> {
    let agent = sender::resolve(client, args.agent)
        .await?
        .unwrap_or_else(|| HUMAN.into());
    if let Some(id) = args.supersede {
        let request = Request::SupersedeVerdict {
            project: project(client, args.project, &agent).await?,
            agent,
            verdict: id,
            reason: args.reason,
        };
        let Response::CodeVerdict { verdict } = client.call(&request).await? else {
            bail!("the daemon did not set the verdict aside");
        };
        println!("{}", verdict.id);
        eprintln!(
            "superseded: {} {} at {} by {}; ask `agentdocker gate {}` for the gate now",
            verdict.verdict,
            verdict.branch,
            short(&verdict.head),
            verdict.by_name,
            verdict.branch
        );
        return Ok(());
    }
    let (Some(branch), Some(head)) = (args.branch, args.head) else {
        bail!("a verdict names the branch and --head it read");
    };
    let word = if args.pass {
        "pass"
    } else if args.changes {
        "changes"
    } else {
        "none"
    };
    let request = Request::CodeVerdict {
        project: project(client, args.project, &agent).await?,
        agent,
        branch,
        head: commit(&head)?,
        from: args.from.as_deref().map(commit).transpose()?,
        verdict: word.to_owned(),
        findings_stated: Some(args.findings.is_some()),
        findings: args.findings.unwrap_or_default(),
        since: args.since,
        note: args.note,
    };
    let Response::CodeVerdict { verdict } = client.call(&request).await? else {
        bail!("the daemon did not record the verdict");
    };
    // Its id, as every command that makes something says it; then the
    // line a job parses, for the person reading.
    println!("{}", verdict.id);
    eprintln!("{} {}", verdict.branch, verdict.line());
    Ok(())
}

#[derive(clap::Args, Debug)]
pub struct VerdictsArgs {
    /// Asker; defaults to this agent's identity, or `user` in a human terminal.
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID")]
    agent: Option<String>,
    /// A pull request (`#402` or `402`, read with `gh`) or a branch.
    target: String,
    /// Project id, root or unique prefix (default: the asker's, or this checkout's).
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// Print the verdicts as JSON.
    #[arg(long)]
    json: bool,
}

/// Every retained verdict on a branch, oldest first, each with what it
/// kept of its reviewer's model.
pub async fn verdicts(client: &Client, args: VerdictsArgs) -> Result<()> {
    let agent = sender::resolve(client, args.agent).await?;
    let (branch, project) = read_target(
        client,
        &args.target,
        args.project,
        agent.as_deref().unwrap_or(HUMAN),
    )
    .await?;
    let Response::Verdicts { verdicts, retained } = client
        .call(&Request::Verdicts {
            project,
            agent,
            branch: branch.clone(),
        })
        .await?
    else {
        bail!("the daemon did not list the verdicts");
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "branch": branch, "verdicts": verdicts, "retained": retained,
            }))?
        );
        return Ok(());
    }
    if verdicts.is_empty() {
        eprintln!("no verdict retained on {branch} (a project keeps at most {retained})");
        return Ok(());
    }
    for verdict in &verdicts {
        println!("{}", round(verdict));
    }
    eprintln!(
        "(only retained verdicts are listed: a project keeps at most {retained}, so an absent round proves nothing)"
    );
    Ok(())
}

#[derive(clap::Args, Debug)]
pub struct AuthorshipArgs {
    /// Asker; defaults to this agent's identity, or `user` in a human terminal.
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID")]
    agent: Option<String>,
    /// A pull request (`#402` or `402`, read with `gh`) or a branch.
    target: String,
    /// Project id, root or unique prefix (default: the asker's, or this checkout's).
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// Start after this receipt (the `next` a page printed).
    #[arg(long)]
    after: Option<u64>,
    /// At most this many receipts (up to 200).
    #[arg(long)]
    limit: Option<usize>,
    /// Print the page as JSON.
    #[arg(long)]
    json: bool,
}

/// A branch's retained receipts, oldest first, labelled with the project
/// and the full ref, and what they cannot establish.
pub async fn authorship(client: &Client, args: AuthorshipArgs) -> Result<()> {
    let agent = sender::resolve(client, args.agent).await?;
    let (branch, project) = read_target(
        client,
        &args.target,
        args.project,
        agent.as_deref().unwrap_or(HUMAN),
    )
    .await?;
    let response = client
        .call(&Request::Authorship {
            project,
            agent,
            branch,
            after: args.after,
            limit: args.limit,
        })
        .await?;
    let Response::Authorship {
        project,
        branch,
        receipts,
        next,
        coverage,
    } = response
    else {
        bail!("the daemon did not list the branch's receipts");
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "project": project, "branch": branch, "receipts": receipts,
                "next": next, "coverage": coverage,
            }))?
        );
        return Ok(());
    }
    print!(
        "{}",
        receipts_said(&project, &branch, &receipts, next, &coverage)
    );
    Ok(())
}

/// A page of receipts as lines: the project and ref it is of, a line per
/// receipt, and what the page cannot establish.
fn receipts_said(
    project: &agentdocker_core::ProjectId,
    branch: &str,
    receipts: &[agentdocker_core::gate::AuthorshipReceipt],
    next: Option<u64>,
    coverage: &agentdocker_core::gate::AuthorshipCoverage,
) -> String {
    use crate::out::text::shown;
    use agentdocker_core::gate::{Basis, Unreceipted};
    let mut out = format!("{} in project {project}\n", shown(branch));
    if receipts.is_empty() {
        out.push_str("no receipts on this page\n");
    }
    for receipt in receipts {
        let how = match receipt.basis {
            Basis::DaemonCommit => "made by the daemon for it",
            Basis::HookSession => "reported from its own session",
            Basis::HookOwner => {
                "reported unauthenticated; its worktree, not shown to be its commit"
            }
            Basis::Unknown => "basis unknown",
        };
        let who = match &receipt.author {
            Some(author) => {
                let configured = author.configured.as_ref().map_or_else(String::new, |c| {
                    format!(
                        ", configured {}/{}{}",
                        shown(c.provider.as_deref().unwrap_or("?")),
                        shown(c.model.as_deref().unwrap_or("?")),
                        author.configured_by.said()
                    )
                });
                let reported = author.reported.as_ref().map_or_else(String::new, |r| {
                    reported_said(r, None).replacen("; ", ", ", 1)
                });
                format!(
                    "{} ({}{configured}{reported})",
                    shown(&author.name),
                    shown(&author.runtime)
                )
            }
            None => format!("agent {} (no snapshot kept)", receipt.agent.short()),
        };
        out.push_str(&format!(
            "#{} {} by {who} at {}: {}, {how}\n",
            receipt.seq,
            short(&receipt.commit),
            receipt.at.format("%Y-%m-%d %H:%M:%S UTC"),
            shown(&receipt.witness),
        ));
    }
    if let Some(next) = next {
        out.push_str(&format!("more after #{next} (--after {next})\n"));
    }
    out.push_str(&format!(
        "(a project keeps its newest {} receipts; a ref's receipts do not by themselves identify a change's commits, since a branch reused, force-pushed or named alike in a fork can put others under it; a configured model is what the record asked for, not what wrote the change)\n",
        coverage.retained
    ));
    if let Some(since) = coverage.capture_since {
        out.push_str(&format!(
            "receipts kept since {}; one taken then of a commit witnessed before keeps the agent's id, with basis unknown and no snapshot\n",
            since.format("%Y-%m-%d %H:%M:%S UTC")
        ));
    }
    if let Some(pruned) = coverage.pruned_through {
        out.push_str(&format!(
            "the project's bound has pruned receipts through #{pruned}, on any ref\n"
        ));
    }
    match coverage.oldest_retained {
        Some(oldest) => out.push_str(&format!(
            "the project's oldest retained receipt, on any ref, was kept at {}\n",
            oldest.format("%Y-%m-%d %H:%M:%S UTC")
        )),
        None => out.push_str("the project holds no receipt\n"),
    }
    if coverage.seed_skipped > 0 {
        out.push_str(&format!(
            "{} rows were left out when receipts were first taken, past the bound\n",
            coverage.seed_skipped
        ));
    }
    if coverage.page_may_miss {
        out.push_str("this page may be missing receipts the bound pruned\n");
    }
    match coverage.unreceipted {
        Unreceipted::Counted { count: 0 } => out.push_str(
            "every commit still recorded as witnessed on this ref has a receipt (which does not show capture was continuous)\n",
        ),
        Unreceipted::Counted { count } => out.push_str(&format!(
            "{count} commits recorded as witnessed on this ref have no receipt, for a cause that cannot be told\n"
        )),
        Unreceipted::AtLeast { count } => out.push_str(&format!(
            "at least {count} commits recorded as witnessed on this ref have no receipt, for a cause that cannot be told\n"
        )),
        Unreceipted::Unknown => out.push_str(
            "whether commits recorded as witnessed on this ref lack a receipt is not known\n",
        ),
    }
    out
}

/// What a provider's hook reported of a turn's model, with when: said to
/// come before the window starting at `from`, when it did, so a turn long
/// past is never read as the one under review.
fn reported_said(
    reported: &agentdocker_core::evidence::ReportedModel,
    from: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    use crate::out::text::shown;
    format!(
        "; reported {} at {}{}",
        shown(&reported.model),
        reported.observed_at.format("%Y-%m-%d %H:%M:%S UTC"),
        if reported.before(from) {
            " (before this window)"
        } else {
            ""
        }
    )
}

/// One round: its order, word, commit, reviewer, counts and model evidence.
fn round(v: &CodeVerdict) -> String {
    use crate::out::text::shown;
    use agentdocker_core::evidence::{ObservedResult, WindowSource};
    // A provider or model is what a record or a usage source said: shown
    // with its controls and direction marks made visible.
    let pair = |provider: Option<&str>, model: Option<&str>| {
        format!(
            "{}/{}",
            shown(provider.unwrap_or("?")),
            shown(model.unwrap_or("?"))
        )
    };
    let mut said = format!(
        "#{} {} at {} by {}{}",
        v.seq,
        v.verdict,
        short(&v.head),
        who(v),
        if v.superseded.is_empty() {
            ""
        } else {
            " (set aside)"
        }
    );
    let Some(evidence) = &v.evidence else {
        said.push_str(if v.human {
            "; the person's word"
        } else {
            "; no model evidence kept"
        });
        return said;
    };
    if let Some(configured) = &evidence.configured {
        said.push_str(&format!(
            "; configured {}{}",
            pair(configured.provider.as_deref(), configured.model.as_deref()),
            evidence.configured_by.said()
        ));
    }
    let window_from = evidence
        .observed
        .as_ref()
        .and_then(|observed| observed.window.as_ref())
        .map(|window| window.from);
    match &evidence.reported {
        Some(reported) => said.push_str(&reported_said(reported, window_from)),
        // A runtime whose adapter reports its model does so at each turn;
        // none kept is said.
        None if agentdocker_core::evidence::ReportSource::reports(&v.runtime) => {
            said.push_str("; no model reported")
        }
        None => {}
    }
    if let Some(observed) = &evidence.observed {
        let window = match observed.window.as_ref() {
            Some(window) => match (window.source, &window.previous) {
                (WindowSource::Stated, _) => "since the stated start".to_owned(),
                (WindowSource::PreviousVerdict, Some(previous)) => {
                    format!("since its verdict #{} (inferred)", previous.seq)
                }
                (WindowSource::PreviousVerdict, None) => {
                    "since its previous verdict (inferred)".to_owned()
                }
                (WindowSource::RecordStart, _) => "since its record started (inferred)".to_owned(),
                (WindowSource::Unknown, _) => "in a window of a kind not known here".to_owned(),
            },
            None => "with no window".to_owned(),
        };
        let others = |count: u64| match count {
            0 => String::new(),
            1 => "; 1 sample attributed to it from another session".to_owned(),
            n => format!("; {n} samples attributed to it from other sessions"),
        };
        match &observed.result {
            ObservedResult::Found(found) => {
                let pairs: Vec<String> = found
                    .pairs
                    .iter()
                    .map(|p| pair(p.provider.as_deref(), p.model.as_deref()))
                    .collect();
                said.push_str(&format!(
                    "; observed {window}: {}{} in {} samples of retained data{}",
                    pairs.join(", "),
                    if found.pairs_truncated { ", …" } else { "" },
                    found.samples,
                    others(found.other_sessions)
                ));
            }
            ObservedResult::NoneFound { other_sessions } => {
                said.push_str(&format!(
                    "; observed {window}: none of its own session in retained data{}",
                    others(*other_sessions)
                ));
            }
            ObservedResult::Unavailable { why } => {
                said.push_str(&format!("; observed: unavailable ({})", shown(why)));
            }
            ObservedResult::Unknown => {
                said.push_str("; observed: a result of a kind not known here");
            }
        }
        if !observed.incomplete.is_empty() {
            let reasons: Vec<&str> = observed.incomplete.iter().map(|r| r.said()).collect();
            said.push_str(&format!(" (may be incomplete: {})", reasons.join("; ")));
        }
    }
    said
}

/// Ask the gate. `Ok(true)` when a branch is approved at that commit, or
/// when a pull request is mergeable (`merge=ready`: approved at its head,
/// zero open review threads, and required CI checks green or unconfigured).
pub async fn gate(client: &Client, args: GateArgs) -> Result<bool> {
    let agent = sender::resolve(client, args.agent).await?;
    let mut extra_checks = Vec::new();
    for raw in &args.require_check {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty(),
            "--require-check must name a non-empty GitHub Actions check"
        );
        extra_checks.push(trimmed.to_owned());
    }
    // The role the daemon reads the gate for, as it takes it.
    let role = args
        .role
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(GATE_ROLE)
        .to_owned();
    if let Some(number) = pull_request(&args.target) {
        let (dir, project_id) =
            pr_project(client, args.project, agent.as_deref().unwrap_or(HUMAN)).await?;
        let (branch, head, base_ref, threads, ci) =
            evaluate_pr_github("gh", &dir, number, args.head.as_deref(), &extra_checks)?;
        let request = Request::ReviewGate {
            project: Some(project_id),
            agent,
            branch: branch.clone(),
            head: head.clone(),
            role: args.role,
        };
        let Response::ReviewGate { gate, superseded } = client.call(&request).await? else {
            bail!("the daemon did not answer for the gate");
        };
        if args.publish {
            publish(&dir, &gate, &head)?;
        }
        let merge = pr_merge_state(&gate, &threads, &ci);
        let eval = PrGateEvaluation {
            pr: number,
            base_ref,
            merge,
            threads,
            ci,
        };
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "pr": eval.pr,
                    "branch": branch,
                    "head": head,
                    "gate": gate,
                    "superseded": superseded,
                    "merge": eval.merge,
                    "mergeable": eval.merge == MergeState::Ready,
                    "threads": eval.threads,
                    "ci": eval.ci,
                }))?
            );
        } else {
            println!("{}", pr_human_line(&gate, &branch, &head, &eval));
            println!("{}", pr_machine_line(&gate, &branch, &head, &eval));
            for line in set_aside(&superseded, &role) {
                println!("{line}");
            }
        }
        return Ok(eval.merge == MergeState::Ready);
    }
    ensure!(
        extra_checks.is_empty(),
        "--require-check applies to a pull request, not a branch"
    );
    let branch = args.target;
    let head = branch_target_head(&branch, args.head.as_deref())?;
    let request = Request::ReviewGate {
        project: project(client, args.project, agent.as_deref().unwrap_or(HUMAN)).await?,
        agent,
        branch: branch.clone(),
        head: head.clone(),
        role: args.role,
    };
    let Response::ReviewGate { gate, superseded } = client.call(&request).await? else {
        bail!("the daemon did not answer for the gate");
    };
    if args.publish {
        publish(&std::env::current_dir()?, &gate, &head)?;
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "branch": branch, "head": head, "gate": gate, "superseded": superseded,
            }))?
        );
    } else {
        // What it said for the person, then the line a job gates on.
        println!("{}", said(&gate, &branch, &head));
        println!("{}", gate.line(&branch, &head));
        for line in set_aside(&superseded, &role) {
            println!("{line}");
        }
    }
    Ok(gate.approved())
}

/// How long `agentdocker brief` waits for GitHub's list of open pull
/// requests, and with `--all`, which pages through many more.
const PULLS_TIMEOUT: Duration = Duration::from_secs(10);
const PULLS_TIMEOUT_ALL: Duration = Duration::from_secs(120);
/// How many open pull requests `agentdocker brief` asks GitHub for, and
/// with `--all`. One more is asked for, to know when there are more.
const PULLS_ASKED: usize = 100;
const PULLS_ASKED_ALL: usize = 2000;
/// The least of the command's text the pull requests may have when the
/// brief and they do not both fit: a quarter of it.
const PULLS_SHARE: usize = agentdocker_core::brief::COMMAND_BYTES / 4;

/// An open pull request, as `gh pr list --json` gives it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Pull {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(rename = "headRefName")]
    branch: String,
    #[serde(rename = "headRefOid")]
    head: String,
}

fn parse_pulls(json: &str) -> Result<Vec<Pull>> {
    serde_json::from_str(json).context("GitHub's list of pull requests does not parse")
}

/// The first `asked` of the pull requests GitHub listed, having been
/// asked for one more, and whether it had more than `asked`.
fn first_pulls(json: &str, asked: usize) -> Result<(Vec<Pull>, bool)> {
    let mut pulls = parse_pulls(json)?;
    let more = pulls.len() > asked;
    pulls.truncate(asked);
    Ok((pulls, more))
}

/// GitHub's open pull requests, as `agentdocker brief` tells them.
#[derive(Debug)]
pub struct Pulls {
    /// One line each, with what the gate says at its head.
    pub lines: Vec<String>,
    /// How many GitHub was asked for.
    pub asked: usize,
    /// GitHub had more open than were asked for: they are not here.
    pub more: bool,
    /// The checkout GitHub was asked from.
    pub repository: PathBuf,
}

/// The open pull requests of the repository checked out at `repository`
/// as GitHub lists them now (`gh`, run there), each with what the gate
/// says at its head, as `agentdocker gate` says it, asked of the daemon
/// for the same `project` as the brief. The first [`PULLS_ASKED`], or with
/// `all` the first [`PULLS_ASKED_ALL`], and whether GitHub has more.
/// `Err` says why GitHub could not be asked. A title is quoted, as every
/// record's text in a brief is.
pub async fn open_pulls(
    client: &Client,
    agent: Option<String>,
    project: Option<String>,
    repository: &Path,
    all: bool,
) -> Result<Pulls> {
    let (asked, timeout) = if all {
        (PULLS_ASKED_ALL, PULLS_TIMEOUT_ALL)
    } else {
        (PULLS_ASKED, PULLS_TIMEOUT)
    };
    let limit = (asked + 1).to_string();
    let argv: Vec<String> = [
        "gh",
        "pr",
        "list",
        "--state",
        "open",
        "--limit",
        &limit,
        "--json",
        "number,title,headRefName,headRefOid",
    ]
    .iter()
    .map(|&a| a.to_owned())
    .collect();
    let output = agentdocker_host::command::run(repository, &argv, timeout)
        .with_context(|| format!("cannot run gh in {}", repository.display()))?;
    ensure!(output.success, "gh failed: {}", output.text.trim());
    let (pulls, more) = first_pulls(&output.stdout, asked)?;
    let mut lines = Vec::new();
    for pull in pulls {
        let request = Request::ReviewGate {
            agent: agent.clone(),
            project: project.clone(),
            branch: pull.branch.clone(),
            head: pull.head.clone(),
            role: None,
        };
        let word = match client.call(&request).await {
            Ok(Response::ReviewGate { gate, .. }) => said(&gate, &pull.branch, &pull.head),
            Ok(other) => format!("the gate could not be read ({other:?})"),
            Err(error) => format!("the gate could not be read ({error:#})"),
        };
        let title = agentdocker_core::memory::headline(&pull.title);
        lines.push(format!(
            "- #{} {}: {}",
            pull.number,
            serde_json::to_string(&title).unwrap_or_default(),
            agentdocker_core::memory::headline(&word)
        ));
    }
    Ok(Pulls {
        lines,
        asked,
        more,
        repository: repository.to_owned(),
    })
}

/// `text` as one POSIX shell word meaning exactly it, whole: as it is when
/// it needs no quoting, else in single quotes, inside which the shell
/// expands nothing (`$(…)`, backticks, `$VAR` stay text), a quote in it
/// closed, escaped and reopened. None when it holds a control character
/// or any space but a plain one (a line break among them), which a command
/// told on one line cannot carry as itself.
pub(crate) fn shell_word(text: &str) -> Option<String> {
    if text.is_empty()
        || text
            .chars()
            .any(|c| c.is_control() || (c.is_whitespace() && c != ' '))
    {
        return None;
    }
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:@+=,".contains(c))
    {
        return Some(text.to_owned());
    }
    Some(format!("'{}'", text.replace('\'', "'\\''")))
}

/// The line that says which open pull requests are not told, when any are
/// not: `left` for room, and those GitHub was not asked for. The way to
/// the rest names the project (`whole`, [`agentdocker_core::brief::all_command`])
/// or the checkout GitHub was asked from, so it means the same wherever it
/// is run.
fn pulls_left_out(left: usize, pulls: &Pulls, whole: &str, all: bool) -> Option<String> {
    let mut parts = Vec::new();
    if left > 0 {
        parts.push(format!("{left} not shown for room"));
    }
    if pulls.more {
        parts.push(format!(
            "GitHub has more than the {} asked for",
            pulls.asked
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let how = if all {
        let gh = "gh pr list --state open --limit <n>";
        // An absolute path only: `cd` would take a leading `-` for an option.
        let dir = Some(&pulls.repository).filter(|dir| dir.is_absolute());
        match dir.and_then(|dir| dir.to_str()).and_then(shell_word) {
            Some(dir) => format!("`cd {dir} && {gh}` lists the rest, without the gate's word"),
            // No command that would mean another place: the path, as data.
            None => format!(
                "`{gh}`, run in the checkout at {} (a path no shell word here holds exactly), \
                 lists the rest, without the gate's word",
                serde_json::to_string(&pulls.repository.to_string_lossy()).unwrap_or_default()
            ),
        }
    } else {
        format!("`{whole}` lists up to {PULLS_ASKED_ALL}")
    };
    Some(format!(
        "Open pull requests left out: {}; {how}.",
        parts.join("; ")
    ))
}

/// The pull requests' part of `agentdocker brief`'s text, within
/// `max_bytes`: its heading, its lines while they fit, in GitHub's order,
/// and a closing line counting the rest, room for which is kept at its
/// longest, offering `whole` for them. Why GitHub was not asked, when it
/// was not. Nothing when even the heading and closing line do not fit.
pub fn pulls_text(pulls: &Result<Pulls>, whole: &str, all: bool, max_bytes: usize) -> String {
    let pulls = match pulls {
        Err(error) => {
            let text = format!(
                "GitHub was not asked for pull requests: {}",
                serde_json::to_string(&agentdocker_core::memory::headline(&format!("{error:#}")))
                    .unwrap_or_default()
            );
            return if text.len() <= max_bytes {
                text
            } else {
                String::new()
            };
        }
        Ok(pulls) => pulls,
    };
    if pulls.lines.is_empty() && !pulls.more {
        let text = "No open pull requests on GitHub.";
        return if text.len() <= max_bytes {
            text.to_owned()
        } else {
            String::new()
        };
    }
    let reserve = pulls_left_out(pulls.lines.len(), pulls, whole, all).map_or(0, |l| l.len() + 1);
    let mut text = "Open pull requests on GitHub, asked now (titles quoted as written):".to_owned();
    if text.len() + reserve > max_bytes {
        return String::new();
    }
    let room = max_bytes - reserve;
    let mut told = 0;
    for line in &pulls.lines {
        if text.len() + 1 + line.len() > room {
            break;
        }
        text.push('\n');
        text.push_str(line);
        told += 1;
    }
    if let Some(line) = pulls_left_out(pulls.lines.len() - told, pulls, whole, all) {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

/// `agentdocker brief`'s text: the brief, then GitHub's open pull requests,
/// within [`agentdocker_core::brief::COMMAND_BYTES`] in all unless `all`.
/// When both do not fit, the pull requests have the room the brief leaves,
/// and never less than a quarter of it; each part counts what it leaves.
pub fn brief_text(
    brief: &agentdocker_core::brief::Brief,
    pulls: &Result<Pulls>,
    now: chrono::DateTime<chrono::Utc>,
    all: bool,
) -> String {
    use agentdocker_core::brief::{COMMAND_BYTES, all_command, render};
    let command = all_command(brief);
    if all {
        return format!(
            "{}\n{}",
            render(brief, now, usize::MAX),
            pulls_text(pulls, &command, true, usize::MAX)
        );
    }
    let unbounded = render(brief, now, usize::MAX);
    let pulls_room = COMMAND_BYTES
        .saturating_sub(unbounded.len() + 1)
        .max(PULLS_SHARE);
    let pulls = pulls_text(pulls, &command, false, pulls_room);
    let brief = render(brief, now, COMMAND_BYTES.saturating_sub(pulls.len() + 1));
    match (brief.is_empty(), pulls.is_empty()) {
        (_, true) => brief,
        (true, false) => pulls,
        (false, false) => format!("{brief}\n{pulls}"),
    }
}

/// How long a hook's report may take: a commit waits for it.
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// A witness file is a few hundred bytes; past this it is not one.
const WITNESS_BYTES: u64 = 16 * 1024;

/// The report of the commit HEAD is at in the witness file's worktree:
/// HEAD and the full ref it names (none when detached), as git says now.
fn commit_report(witness: WitnessFile) -> Result<Request> {
    let git = |args: &[&str]| -> Result<agentdocker_host::command::Output> {
        let argv: Vec<String> = std::iter::once("git")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        agentdocker_host::command::run(&witness.checkout, &argv, TOOL_TIMEOUT)
            .context("cannot run git")
    };
    let head = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    ensure!(head.success, "HEAD names no commit");
    let branch = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    Ok(Request::ReportCommit {
        checkout: witness.checkout.clone(),
        head: head.stdout.trim().to_owned(),
        // `--quiet` makes a detached HEAD a failure that says nothing.
        branch: branch.success.then(|| branch.stdout.trim().to_owned()),
        token: witness.token,
        agent: None,
    })
}

/// `report-commit --witness <file>`: send the commit just made to the
/// daemon that created the worktree, at the socket the file names, never
/// starting one. Who made it is the daemon's to find.
pub async fn report_commit(witness: &Path) -> Result<Response> {
    use std::io::Read as _;
    let mut text = String::new();
    agentdocker_host::dirs::open_private(witness)
        .with_context(|| format!("cannot open {}", witness.display()))?
        .take(WITNESS_BYTES)
        .read_to_string(&mut text)?;
    let witness: WitnessFile =
        serde_json::from_str(&text).context("the witness file is not one")?;
    let client = Client::new(Some(witness.socket.clone())).with_start_timeout(None);
    let request = commit_report(witness)?;
    tokio::time::timeout(REPORT_TIMEOUT, client.call(&request))
        .await
        .context("the daemon did not answer in time")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::gate::Word;
    use agentdocker_core::{AgentId, ProjectId};

    /// The report names HEAD and its full ref, a tag of the branch's name
    /// notwithstanding, and no branch when HEAD is detached.
    #[test]
    fn a_report_names_head_and_its_full_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.email=t@example.invalid", "-c", "user.name=T"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(tmp.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "feature/mine"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&["tag", "feature/mine"]);
        let head = git(&["rev-parse", "HEAD"]);
        let witness = || WitnessFile {
            token: agentdocker_core::secret::SecretText::new("t".into()).unwrap(),
            socket: tmp.path().join("sock"),
            checkout: tmp.path().to_path_buf(),
        };
        let Request::ReportCommit {
            head: said,
            branch,
            agent,
            ..
        } = commit_report(witness()).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(said, head);
        assert_eq!(branch.as_deref(), Some("refs/heads/feature/mine"));
        assert_eq!(agent, None, "who made it is the daemon's to find");
        git(&["checkout", "-q", "--detach"]);
        let Request::ReportCommit { branch, .. } = commit_report(witness()).unwrap() else {
            unreachable!()
        };
        assert_eq!(branch, None);
    }

    fn verdict(head: &str) -> Box<CodeVerdict> {
        Box::new(CodeVerdict {
            id: "1".into(),
            seq: 1,
            project: ProjectId::from("p"),
            branch: "b".into(),
            head: head.into(),
            from: None,
            by: AgentId::from("r"),
            by_name: "reviewer-1".into(),
            human: false,
            roles: vec!["reviewer".into()],
            runtime: "codex".into(),
            verdict: Word::Pass,
            findings: Findings {
                important: 0,
                nit: 1,
                pre_existing: 0,
            },
            note: String::new(),
            at: chrono::Utc::now(),
            findings_presence: agentdocker_core::evidence::FindingsPresence::Stated,
            evidence: None,
            superseded: Vec::new(),
        })
    }

    /// A page of receipts names the project and the full ref, says how each
    /// agent was named and who it was (escaped), and what the page cannot
    /// establish.
    #[test]
    fn receipts_say_who_wrote_them_and_what_they_cannot_establish() {
        use agentdocker_core::gate::*;
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let receipt = |seq, basis, author| AuthorshipReceipt {
            seq,
            commit: "a".repeat(40),
            agent: AgentId::from("agent-1-id"),
            witness: "hook".into(),
            basis,
            author,
            at,
        };
        let author = AuthorSnapshot {
            name: "writ\u{202e}er".into(),
            runtime: "codex".into(),
            configured: Some(agentdocker_core::evidence::Configured {
                provider: Some("openai".into()),
                model: Some("model-a".into()),
            }),
            configured_by: agentdocker_core::evidence::ConfiguredBy::ThisRun,
            session: None,
            reported: None,
        };
        let coverage = AuthorshipCoverage {
            retained: 20_000,
            capture_since: Some(at),
            pruned_through: Some(4),
            oldest_retained: Some(at),
            seed_skipped: 2,
            page_may_miss: true,
            unreceipted: Unreceipted::Unknown,
        };
        let said = receipts_said(
            &ProjectId::from("p"),
            "refs/heads/feature/x",
            &[
                receipt(5, Basis::HookSession, Some(author.clone())),
                receipt(
                    4,
                    Basis::HookSession,
                    Some(AuthorSnapshot {
                        configured_by: Default::default(),
                        ..author
                    }),
                ),
                receipt(6, Basis::HookOwner, None),
            ],
            Some(6),
            &coverage,
        );
        for expected in [
            "refs/heads/feature/x in project p",
            "#5 aaaaaaaa by writ\\u{202e}er (codex, configured openai/model-a)",
            "#4 aaaaaaaa by writ\\u{202e}er (codex, configured openai/model-a (of which launch is not known))",
            "reported from its own session",
            "reported unauthenticated; its worktree, not shown to be its commit",
            "agent agent-1-id (no snapshot kept)",
            "more after #6 (--after 6)",
            "do not by themselves identify a change's commits",
            "pruned receipts through #4",
            "2 rows were left out when receipts were first taken",
            "oldest retained receipt, on any ref, was kept at 2023-11-14 22:13:20 UTC",
            "this page may be missing receipts",
            "lack a receipt is not known",
        ] {
            assert!(said.contains(expected), "{expected:?} in {said}");
        }
        // Words a newer daemon wrote read as unknown and are said so; an
        // empty page past earlier receipts says it is this page that is.
        let newer: AuthorshipReceipt = serde_json::from_value(serde_json::json!({
            "seq": 9, "commit": "b".repeat(40), "agent": "agent-2", "witness": "hook",
            "basis": "attested", "at": at,
        }))
        .unwrap();
        let unknown: Unreceipted =
            serde_json::from_value(serde_json::json!({"state": "estimated", "count": 3})).unwrap();
        let later = AuthorshipCoverage {
            unreceipted: unknown,
            ..coverage.clone()
        };
        let said = receipts_said(
            &ProjectId::from("p"),
            "refs/heads/feature/x",
            &[newer],
            None,
            &later,
        );
        assert!(said.contains("basis unknown"), "{said}");
        assert!(said.contains("lack a receipt is not known"), "{said}");
        assert!(
            said.contains("keeps the agent's id, with basis unknown and no snapshot"),
            "{said}"
        );
        // An empty page of a project that holds receipts on other pages or
        // refs, and an empty project, each said as what it is.
        let past = receipts_said(
            &ProjectId::from("p"),
            "refs/heads/feature/x",
            &[],
            None,
            &coverage,
        );
        assert!(past.contains("no receipts on this page"), "{past}");
        assert!(past.contains("oldest retained receipt"), "{past}");
        let empty = AuthorshipCoverage {
            pruned_through: None,
            oldest_retained: None,
            seed_skipped: 0,
            page_may_miss: false,
            unreceipted: Unreceipted::Counted { count: 0 },
            ..coverage.clone()
        };
        let none = receipts_said(
            &ProjectId::from("p"),
            "refs/heads/feature/x",
            &[],
            None,
            &empty,
        );
        assert!(none.contains("no receipts on this page"), "{none}");
        assert!(none.contains("the project holds no receipt"), "{none}");
    }

    /// `gh` reads a pull request in the repository it is given: the same
    /// number names another branch in another repository.
    #[cfg(unix)]
    #[test]
    fn a_pull_request_is_read_in_the_repository_given() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let gh = tmp.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\ncat \"$PWD/pr.json\"\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gh = gh.to_str().unwrap();
        let mut seen = Vec::new();
        for (name, branch) in [("one", "feature/one"), ("two", "feature/two")] {
            let repo = tmp.path().join(name);
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::write(
                repo.join("pr.json"),
                format!("{{\"headRefName\": \"{branch}\"}}"),
            )
            .unwrap();
            seen.push(pr_branch(gh, &repo, 7).unwrap());
        }
        assert_eq!(seen, vec!["feature/one", "feature/two"]);
    }

    /// A start is a time or a duration ago; one too far back for a time
    /// to hold, or negative, is refused, never a panic.
    #[test]
    fn a_start_too_far_back_is_refused() {
        let ago = parse_since("90m").unwrap();
        assert!(ago < chrono::Utc::now());
        for far in [
            "1000000000d",
            "9223372036854775807s",
            "99999999999999999999d",
            "-5m",
        ] {
            assert!(parse_since(far).is_err(), "{far}");
        }
    }

    /// A round says which limitations apply, the usage attributed to the
    /// reviewer from other sessions, and the strings a source supplied
    /// with their direction marks made visible.
    #[test]
    fn a_round_says_what_its_evidence_can_and_cannot_establish() {
        use agentdocker_core::evidence::*;
        let mut v = *verdict(&"a".repeat(40));
        let at = chrono::Utc::now();
        v.evidence = Some(ModelEvidence {
            configured: Some(Configured {
                provider: Some("open\u{202e}ai".into()),
                model: Some("model-b".into()),
            }),
            configured_by: ConfiguredBy::ThisRun,
            session: Some("s1".into()),
            observed: Some(Observed {
                window: Some(Window {
                    from: at,
                    to: at,
                    source: WindowSource::PreviousVerdict,
                    previous: Some(Predecessor {
                        id: "v1".into(),
                        seq: 4,
                        boundary: at,
                    }),
                }),
                captured_at: at,
                retained_from: None,
                read_from: None,
                collector: Collector::default(),
                result: ObservedResult::NoneFound { other_sessions: 3 },
                incomplete: vec![Incomplete::BeforeRetention, Incomplete::CollectorOff],
            }),
            reported: None,
        });
        v.by_name = "review\u{202e}er".into();
        let line = round(&v);
        assert!(line.contains("by review\\u{202e}er (codex"), "{line}");
        assert!(
            line.contains("configured open\\u{202e}ai/model-b"),
            "{line}"
        );
        assert!(!line.contains("of which launch"), "{line}");
        assert!(line.contains("since its verdict #4 (inferred)"), "{line}");
        assert!(
            line.contains("none of its own session in retained data; 3 samples attributed to it from other sessions"),
            "{line}"
        );
        assert!(
            line.contains(
                "may be incomplete: the window starts before retention; collection was off"
            ),
            "{line}"
        );
        assert!(
            line.contains("; no model reported"),
            "a Codex reviewer's none: {line}"
        );
        // What its hook reported, with when, and said to come before the
        // window when it did: a turn long past is not this review's.
        let from = v
            .evidence
            .as_ref()
            .unwrap()
            .observed
            .as_ref()
            .unwrap()
            .window
            .as_ref()
            .unwrap()
            .from;
        let reported = |at| agentdocker_core::evidence::ReportedModel {
            model: "gpt\u{202e}6".into(),
            session: "s1".into(),
            turn: "t1".into(),
            observed_at: at,
            source: agentdocker_core::evidence::ReportSource::CodexHook,
        };
        v.evidence.as_mut().unwrap().reported = Some(reported(from - chrono::Duration::hours(1)));
        let line = round(&v);
        assert!(line.contains("; reported gpt\\u{202e}6 at "), "{line}");
        assert!(line.contains("(before this window)"), "{line}");
        assert!(!line.contains("no model reported"), "{line}");
        v.evidence.as_mut().unwrap().reported = Some(reported(from));
        let line = round(&v);
        assert!(line.contains("; reported gpt\\u{202e}6 at "), "{line}");
        assert!(
            !line.contains("before this window"),
            "in the window: {line}"
        );
        v.evidence.as_mut().unwrap().reported = None;
        // Evidence that does not say of which launch its model is, says so.
        v.evidence.as_mut().unwrap().configured_by = ConfiguredBy::Unknown;
        let line = round(&v);
        assert!(
            line.contains("/model-b (of which launch is not known)"),
            "{line}"
        );
    }

    #[test]
    fn a_verdict_names_a_branch_and_head_with_a_word_or_sets_one_aside() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: VerdictArgs,
        }
        use clap::Parser as _;
        let parsed = |argv: &[&str]| {
            Cli::try_parse_from(std::iter::once("verdict").chain(argv.iter().copied()))
                .map(|cli| cli.args)
        };
        let changes = parsed(&["feature/x", "--head", "abc", "--changes", "fix the test"]).unwrap();
        assert_eq!(changes.branch.as_deref(), Some("feature/x"));
        assert!(changes.changes && changes.supersede.is_none());
        // The words, and the spellings kept for them.
        for (word, pass) in [
            ("--pass", true),
            ("--approve", true),
            ("--none", false),
            ("--comment", false),
        ] {
            let said = parsed(&["feature/x", "--head", "abc", word]).unwrap();
            assert_eq!((said.pass, said.none), (pass, !pass), "{word}");
        }
        let lifted = parsed(&["--supersede", "1", "--reason", "the reviewer is gone"]).unwrap();
        assert_eq!(lifted.supersede.as_deref(), Some("1"));
        assert_eq!(lifted.reason.as_deref(), Some("the reviewer is gone"));
        assert!(lifted.branch.is_none() && lifted.head.is_none() && lifted.note.is_none());
        assert!(parsed(&["--supersede", "1"]).unwrap().reason.is_none());
        for bad in [
            &["feature/x", "--head", "abc"][..],
            &["feature/x", "--head", "abc", "--approve", "--changes"],
            &["feature/x", "--changes"],
            &["--head", "abc", "--changes"],
            &["--supersede", "1", "--approve"],
            // A word after it would be taken for a branch, never a reason.
            &["--supersede", "1", "the reviewer is gone"],
            &["--supersede", "1", "--findings", "0,1,0"],
            &[
                "feature/x",
                "--head",
                "abc",
                "--changes",
                "--reason",
                "gone",
            ],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn findings_are_three_counts() {
        assert_eq!(
            parse_findings("0, 2,1").unwrap(),
            Findings {
                important: 0,
                nit: 2,
                pre_existing: 1
            }
        );
        for bad in ["", "1,2", "1,2,3,4", "a,b,c", "-1,0,0"] {
            assert!(parse_findings(bad).is_err(), "{bad:?}");
        }
    }

    /// GitHub's list is read as `gh pr list --json` writes it; anything
    /// else is said not to parse.
    #[test]
    fn open_pull_requests_are_read_from_ghs_json() {
        let pulls = parse_pulls(
            r#"[{"number":540,"title":"A brief","headRefName":"claude/ad-87-brief","headRefOid":"f14b62b60a0b52af93c490f12a99eaa85578a7f5"}]"#,
        )
        .unwrap();
        assert_eq!(
            pulls,
            [Pull {
                number: 540,
                title: "A brief".into(),
                branch: "claude/ad-87-brief".into(),
                head: "f14b62b60a0b52af93c490f12a99eaa85578a7f5".into(),
            }]
        );
        assert!(parse_pulls("[]").unwrap().is_empty());
        assert!(parse_pulls("not json").is_err());
    }

    fn pulls_json(n: usize) -> String {
        let pulls: Vec<serde_json::Value> = (0..n)
            .map(|i| {
                serde_json::json!({
                    "number": i + 1,
                    "title": format!("change {i}"),
                    "headRefName": format!("b{i}"),
                    "headRefOid": "f".repeat(40),
                })
            })
            .collect();
        serde_json::to_string(&pulls).unwrap()
    }

    /// GitHub is asked for one more than is told: when it has more, the
    /// text says so and how to have the rest, never dropping them silently:
    /// the brief of the project it is of, and, past that, `gh` in the
    /// checkout it was asked from, quoted as a shell word.
    #[test]
    fn more_open_pull_requests_than_were_asked_for_are_said() {
        let (pulls, more) = first_pulls(&pulls_json(PULLS_ASKED + 1), PULLS_ASKED).unwrap();
        assert_eq!((pulls.len(), more), (PULLS_ASKED, true));
        let (pulls, more) = first_pulls(&pulls_json(60), PULLS_ASKED).unwrap();
        assert_eq!((pulls.len(), more), (60, false));

        let listed = |more: bool| -> Result<Pulls> {
            Ok(Pulls {
                lines: (0..3).map(|i| format!("- #{i} \"t\": approved")).collect(),
                asked: 3,
                more,
                repository: PathBuf::from("/work/the other's repo"),
            })
        };
        let whole = "agentdocker brief --all --project b0";
        let text = pulls_text(&listed(true), whole, false, usize::MAX);
        assert!(
            text.ends_with(
                "Open pull requests left out: GitHub has more than the 3 asked for; \
                 `agentdocker brief --all --project b0` lists up to 2000."
            ),
            "{text}"
        );
        let text = pulls_text(&listed(true), whole, true, usize::MAX);
        assert!(
            text.ends_with(
                "`cd '/work/the other'\\''s repo' && gh pr list --state open --limit <n>` \
                 lists the rest, without the gate's word."
            ),
            "{text}"
        );
        let text = pulls_text(&listed(false), whole, false, usize::MAX);
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(!text.contains("left out"), "{text}");
        let unasked: Result<Pulls> = Err(anyhow::anyhow!("gh failed:\nnot logged in"));
        assert_eq!(
            pulls_text(&unasked, whole, false, usize::MAX),
            "GitHub was not asked for pull requests: \"gh failed: not logged in\""
        );
    }

    /// The way past `--all` names the checkout as one exact shell word,
    /// however long and whatever shell syntax its name holds: run, it
    /// selects that very directory and expands nothing. A path no word can
    /// hold on one line (a line break) or a relative one gets no command,
    /// only the path, as data.
    #[cfg(unix)]
    #[test]
    fn the_way_past_all_is_an_exact_shell_word_or_no_command() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let odd = root.join("it's $(touch ran) `touch ran` $HOME");
        let long = odd.join("d".repeat(120)).join("e".repeat(120));
        std::fs::create_dir_all(&long).unwrap();
        assert!(long.as_os_str().len() > 200);
        for dir in [&odd, &long] {
            let word = shell_word(dir.to_str().unwrap()).unwrap();
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("cd {word} && pwd -P"))
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{word}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'),
                dir.to_str().unwrap()
            );
        }
        assert!(!root.join("ran").exists(), "nothing was substituted");
        let line = |repository: &str| {
            let pulls = Pulls {
                lines: vec!["- #1 \"t\": approved".into()],
                asked: 1,
                more: true,
                repository: PathBuf::from(repository),
            };
            pulls_left_out(0, &pulls, "agentdocker brief --all", true).unwrap()
        };
        let long = long.to_str().unwrap();
        let told = line(long);
        assert!(
            told.contains(&format!("`cd {} && gh pr list", shell_word(long).unwrap())),
            "{told}"
        );
        let broken = line("/work/a\n$(touch ran)");
        assert!(!broken.contains("cd "), "{broken}");
        assert!(
            broken.contains(r#"run in the checkout at "/work/a\n$(touch ran)""#),
            "{broken}"
        );
        assert!(!line("work/relative").contains("cd "));
        assert_eq!(shell_word("/work/a\u{2028}b"), None);
    }

    /// The command's text, the brief and the pull requests together, stays
    /// within its bound however long the titles are in bytes, and each part
    /// counts what it leaves; `--all` tells every one.
    #[test]
    fn the_command_text_stays_within_its_bound() {
        use agentdocker_core::brief::{
            Brief, COMMAND_BYTES, CheckoutLine, PULL_REQUESTS, Reader, Standing,
        };
        let now = chrono::Utc::now();
        let checkouts = (0..200)
            .map(|i| CheckoutLine {
                path: PathBuf::from(format!("/work/checkout-{i}")),
                at: now,
                standing: Some(Standing {
                    branch: Some(format!("topic-{i}")),
                    head: Some("a".repeat(40)),
                    dirty: vec!["a.rs".into(), "b.rs".into()],
                    ..Standing::default()
                }),
                error: None,
                gate: None,
                yours: false,
            })
            .collect();
        let brief = Brief {
            project: "orchard".into(),
            reader: Reader::Person,
            groups: Vec::new(),
            held_live: Vec::new(),
            checkpoints: Vec::new(),
            questions: Vec::new(),
            leases: Vec::new(),
            checkouts,
            checkouts_clean: 0,
            checkouts_unread: 0,
            not_covered: vec![PULL_REQUESTS.into()],
            repository: None,
            project_id: Some("b0".into()),
        };
        let title: String = "\u{1F680}".repeat(80);
        let lines: Vec<String> = (0..50)
            .map(|i| {
                format!(
                    "- #{i} {}: unreviewed: nobody who counts has passed b{i}",
                    serde_json::to_string(&agentdocker_core::memory::headline(&title)).unwrap()
                )
            })
            .collect();
        let pulls = || -> Result<Pulls> {
            Ok(Pulls {
                lines: lines.clone(),
                asked: PULLS_ASKED,
                more: false,
                repository: PathBuf::from("/work/b"),
            })
        };
        assert!(pulls_text(&pulls(), "", false, usize::MAX).len() > COMMAND_BYTES);
        let text = brief_text(&brief, &pulls(), now, false);
        assert!(text.len() <= COMMAND_BYTES, "{}", text.len());
        assert!(
            text.contains("; `agentdocker brief --all --project b0` shows them."),
            "the brief counts, and names the project for the person"
        );
        let pulls_part = &text[text.find("Open pull requests on GitHub").unwrap()..];
        assert!(pulls_part.len() >= PULLS_SHARE / 2, "{}", pulls_part.len());
        let told = pulls_part.lines().filter(|l| l.starts_with("- #")).count();
        assert!(told > 0 && told < 50, "{told}");
        assert!(
            pulls_part.ends_with(&format!(
                "Open pull requests left out: {} not shown for room; \
                 `agentdocker brief --all --project b0` lists up to 2000.",
                50 - told
            )),
            "{pulls_part}"
        );
        let all = brief_text(&brief, &pulls(), now, true);
        assert_eq!(all.lines().filter(|l| l.starts_with("- #")).count(), 50);
        assert!(!all.contains("left out"), "{:?}", all.lines().last());
    }

    #[test]
    fn a_pull_request_is_a_number_and_anything_else_a_branch() {
        assert_eq!(pull_request("#402"), Some(402));
        assert_eq!(pull_request("402"), Some(402));
        assert_eq!(pull_request("claude/review-gate"), None);
        assert_eq!(pull_request("#0"), None);
    }

    #[test]
    fn the_status_says_what_the_gate_said_and_only_an_approval_passes() {
        let head = "a".repeat(40);
        let other = "b".repeat(40);
        let approved = Gate::Approved {
            verdict: verdict(&head),
        };
        assert_eq!(status(&approved).0, "success");
        // The status and the line carry the counts and the runtime.
        assert_eq!(
            status(&approved).1,
            "pass by reviewer-1 (codex; important 0, nit 1, pre-existing 0)"
        );
        assert_eq!(
            said(&approved, "b", &head),
            "approved: b at aaaaaaaa by reviewer-1 (codex; important 0, nit 1, pre-existing 0)"
        );
        let stale = Gate::Stale {
            verdict: verdict(&head),
        };
        assert_eq!(status(&stale).0, "pending");
        assert!(said(&stale, "b", &other).contains("aaaaaaaa..bbbbbbbb is unreviewed"));
        let mut changes = verdict(&head);
        changes.verdict = Word::Changes;
        let changes = Gate::Changes { verdict: changes };
        assert_eq!(status(&changes).0, "failure");
        assert!(
            status(&changes)
                .1
                .starts_with("changes by reviewer-1 (codex;")
        );
        assert_eq!(status(&Gate::Missing).0, "pending");
        assert!(status(&approved).1.chars().count() <= 140);
        // A verdict kept before runtimes were says so rather than nothing.
        let mut older = verdict(&head);
        older.runtime = String::new();
        assert!(
            status(&Gate::Approved { verdict: older })
                .1
                .contains("(unknown;")
        );
    }

    #[test]
    fn the_gate_says_which_verdict_was_set_aside_and_by_whom() {
        let head = "a".repeat(40);
        let mut lifted = *verdict(&head);
        lifted.verdict = Word::Changes;
        lifted.superseded = vec![agentdocker_core::gate::Supersession {
            by: AgentId::from("s"),
            by_name: "reviewer-2".into(),
            with: Some("2".into()),
            role: Some(GATE_ROLE.into()),
            reason: SupersedeReason::ReviewerEnded,
            note: String::new(),
            at: chrono::Utc::now(),
        }];
        assert_eq!(
            set_aside(std::slice::from_ref(&lifted), GATE_ROLE),
            [
                "superseded: changes by reviewer-1 at aaaaaaaa (verdict 1): reviewer-1 has left; reviewer-2 passed since"
            ]
        );
        // Said only at the gate it was lifted for.
        assert!(set_aside(std::slice::from_ref(&lifted), "tester").is_empty());
        // The person's word, at every gate.
        lifted.superseded = vec![agentdocker_core::gate::Supersession {
            by: AgentId::from("user"),
            by_name: "user".into(),
            with: None,
            role: None,
            reason: SupersedeReason::Person,
            note: "the reviewer is gone".into(),
            at: chrono::Utc::now(),
        }];
        assert_eq!(
            set_aside(&[lifted], "tester"),
            ["superseded: changes by reviewer-1 at aaaaaaaa (verdict 1): set aside by user"]
        );
    }

    #[test]
    fn gate_config_parses_valid_and_rejects_invalid_and_flags_only_add() {
        let valid = r#"
required_checks = [
  "documentation is current",
  "fmt + clippy + test (ubuntu-latest)",
  "fmt + clippy + test (macos-latest)",
  "documentation is current",
]
"#;
        assert_eq!(
            parse_gate_config(valid).unwrap(),
            vec![
                "documentation is current",
                "fmt + clippy + test (ubuntu-latest)",
                "fmt + clippy + test (macos-latest)",
            ]
        );
        for bad in [
            "",
            "required_checks = []",
            r#"required_checks = ["  "]"#,
            r#"required_checks = ["ok"]
extra = true"#,
            "not valid toml = [",
        ] {
            assert!(parse_gate_config(bad).is_err(), "{bad:?}");
        }
        // L1: missing base config is unconfigured unless --require-check adds one.
        assert_eq!(resolve_required_checks(BaseConfig::Absent, &[]), Ok(None));
        assert_eq!(
            resolve_required_checks(BaseConfig::Absent, &["extra".into()]),
            Ok(Some(vec!["extra".into()]))
        );
        // L2: --require-check adds to the base list, never replaces or waives it.
        assert_eq!(
            resolve_required_checks(
                BaseConfig::Checks(vec!["linux".into(), "macos".into()]),
                &["macos".into(), "docs".into()]
            ),
            Ok(Some(vec!["linux".into(), "macos".into(), "docs".into()]))
        );
        // L2: --require-check never turns an invalid/unreadable base config green.
        assert!(
            resolve_required_checks(BaseConfig::Invalid("broken".into()), &["docs".into()])
                .is_err()
        );
    }

    #[test]
    fn ci_evaluation_covers_every_state_reruns_and_exact_head_sha() {
        let head = "a".repeat(40);
        let other = "b".repeat(40);
        let required = vec![
            "documentation is current".to_owned(),
            "fmt + clippy + test (ubuntu-latest)".to_owned(),
            "fmt + clippy + test (macos-latest)".to_owned(),
        ];
        let run = |id: u64, name: &str, sha: &str, status: &str, conclusion: Option<&str>| {
            GitHubCheckRun {
                id,
                name: name.to_owned(),
                head_sha: sha.to_owned(),
                status: status.to_owned(),
                conclusion: conclusion.map(str::to_owned),
                app: Some(GitHubCheckApp {
                    slug: Some("github-actions".to_owned()),
                }),
            }
        };
        // All three green, plus an unrequired failing coverage/Windows job and an older failed attempt.
        let green_runs = vec![
            run(
                1,
                "documentation is current",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                2,
                "fmt + clippy + test (ubuntu-latest)",
                &head,
                "completed",
                Some("failure"),
            ),
            run(
                10,
                "fmt + clippy + test (ubuntu-latest)",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                3,
                "fmt + clippy + test (macos-latest)",
                &head,
                "completed",
                Some("success"),
            ),
            run(4, "coverage", &head, "completed", Some("failure")),
            run(
                5,
                "Windows native foundations",
                &head,
                "completed",
                Some("failure"),
            ),
        ];
        let eval = evaluate_ci(&required, &head, &green_runs, false);
        assert_eq!(eval.state, CiState::Green);
        assert_eq!(eval.checks[1].id, Some(10), "latest attempt wins");

        // Wrong-SHA run and non-GitHub-Actions check run are ignored.
        let wrong_sha_runs = vec![
            run(
                1,
                "documentation is current",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                2,
                "fmt + clippy + test (ubuntu-latest)",
                &other,
                "completed",
                Some("success"),
            ),
            GitHubCheckRun {
                id: 3,
                name: "fmt + clippy + test (macos-latest)".into(),
                head_sha: head.clone(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                app: Some(GitHubCheckApp {
                    slug: Some("other-app".into()),
                }),
            },
        ];
        let missing = evaluate_ci(&required, &head, &wrong_sha_runs, true);
        assert_eq!(missing.state, CiState::Missing);
        assert!(missing.conflict);

        // Pending (queued / in_progress).
        let pending_runs = vec![
            run(
                1,
                "documentation is current",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                2,
                "fmt + clippy + test (ubuntu-latest)",
                &head,
                "in_progress",
                None,
            ),
            run(
                3,
                "fmt + clippy + test (macos-latest)",
                &head,
                "queued",
                None,
            ),
        ];
        assert_eq!(
            evaluate_ci(&required, &head, &pending_runs, false).state,
            CiState::Pending
        );

        // Cancelled (newer cancelled attempt overrides older success).
        let cancelled_runs = vec![
            run(
                1,
                "documentation is current",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                2,
                "fmt + clippy + test (ubuntu-latest)",
                &head,
                "completed",
                Some("success"),
            ),
            run(
                20,
                "fmt + clippy + test (ubuntu-latest)",
                &head,
                "completed",
                Some("cancelled"),
            ),
            run(
                3,
                "fmt + clippy + test (macos-latest)",
                &head,
                "completed",
                Some("success"),
            ),
        ];
        assert_eq!(
            evaluate_ci(&required, &head, &cancelled_runs, false).state,
            CiState::Cancelled
        );

        // Failure, timed_out, action_required, skipped, and neutral are all never green.
        for bad in [
            "failure",
            "timed_out",
            "action_required",
            "skipped",
            "neutral",
        ] {
            let runs = vec![
                run(
                    1,
                    "documentation is current",
                    &head,
                    "completed",
                    Some("success"),
                ),
                run(
                    2,
                    "fmt + clippy + test (ubuntu-latest)",
                    &head,
                    "completed",
                    Some(bad),
                ),
                run(
                    3,
                    "fmt + clippy + test (macos-latest)",
                    &head,
                    "completed",
                    Some("success"),
                ),
            ];
            let res = evaluate_ci(&required, &head, &runs, false);
            assert_eq!(res.state, CiState::Failed, "{bad}");
            assert_eq!(
                check_detail(&res.checks[1]),
                format!("fmt + clippy + test (ubuntu-latest): {bad}")
            );
        }
    }

    #[test]
    fn open_review_threads_exclude_resolved_and_outdated() {
        let make = |resolved: bool, outdated: bool, path: &str, body: &str| GraphQlReviewThread {
            is_resolved: resolved,
            is_outdated: outdated,
            path: Some(path.into()),
            line: Some(42),
            comments: Some(GraphQlThreadComments {
                nodes: vec![Some(GraphQlThreadComment {
                    author: Some(GraphQlThreadCommentAuthor {
                        login: Some("reviewer".into()),
                    }),
                    body: Some(body.into()),
                })],
            }),
        };
        let threads = vec![
            make(false, false, "src/lib.rs", "<!-- marker -->\n---\nFix this"),
            make(true, false, "src/resolved.rs", "Done"),
            make(false, true, "src/outdated.rs", "Old line"),
        ];
        let open = filter_open_threads(&threads);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(open[0].summary, "Fix this");
    }

    #[test]
    fn pr_gate_vocabulary_preserves_gate_and_adds_merge_ci_and_threads() {
        let head = "a".repeat(40);
        let approved = Gate::Approved {
            verdict: verdict(&head),
        };
        let clear_threads = ThreadsEvaluation::Counted {
            open: 0,
            items: Vec::new(),
        };
        let green_ci = CiEvaluation {
            state: CiState::Green,
            conflict: false,
            reason: None,
            checks: vec![CheckOutcome {
                name: "fmt + clippy + test (ubuntu-latest)".into(),
                state: CheckState::Green,
                status: Some("completed".into()),
                conclusion: Some("success".into()),
                id: Some(1),
            }],
        };
        let ready_eval = PrGateEvaluation {
            pr: 633,
            base_ref: "main".into(),
            merge: pr_merge_state(&approved, &clear_threads, &green_ci),
            threads: clear_threads.clone(),
            ci: green_ci.clone(),
        };
        assert_eq!(ready_eval.merge, MergeState::Ready);
        let machine = pr_machine_line(&approved, "feature/x", &head, &ready_eval);
        assert!(
            machine.starts_with(&format!(
                "gate=approved merge=ready ci=green threads=0 branch=feature/x head={head} verdict=pass "
            )),
            "{machine}"
        );
        assert!(machine.ends_with(" by=reviewer-1"), "{machine}");
        let human = pr_human_line(&approved, "feature/x", &head, &ready_eval);
        assert!(
            human.starts_with("mergeable: #633 feature/x at aaaaaaaa"),
            "{human}"
        );

        // Approved review but pending CI: gate=approved stays, merge=waiting.
        let pending_ci = CiEvaluation {
            state: CiState::Pending,
            conflict: false,
            reason: None,
            checks: vec![CheckOutcome {
                name: "fmt + clippy + test (macos-latest)".into(),
                state: CheckState::Pending,
                status: Some("in_progress".into()),
                conclusion: None,
                id: Some(2),
            }],
        };
        let waiting_eval = PrGateEvaluation {
            pr: 633,
            base_ref: "main".into(),
            merge: pr_merge_state(&approved, &clear_threads, &pending_ci),
            threads: clear_threads.clone(),
            ci: pending_ci,
        };
        assert_eq!(waiting_eval.merge, MergeState::Waiting);
        assert!(
            pr_machine_line(&approved, "feature/x", &head, &waiting_eval)
                .starts_with("gate=approved merge=waiting ci=pending threads=0 ")
        );
        assert!(
            pr_human_line(&approved, "feature/x", &head, &waiting_eval)
                .contains("CI pending (fmt + clippy + test (macos-latest): in_progress)")
        );

        // Unconfigured CI still merges when review is approved and threads are 0 (L1).
        let unconfigured_ci = CiEvaluation {
            state: CiState::Unconfigured,
            conflict: false,
            reason: None,
            checks: Vec::new(),
        };
        assert_eq!(
            pr_merge_state(&approved, &clear_threads, &unconfigured_ci),
            MergeState::Ready
        );
        // Open thread blocks merge even when review is approved and CI is green.
        let open_threads = ThreadsEvaluation::Counted {
            open: 2,
            items: Vec::new(),
        };
        assert_eq!(
            pr_merge_state(&approved, &open_threads, &green_ci),
            MergeState::Waiting
        );
        // Conflicting PR with missing CI explains why CI did not run.
        let conflict_ci = CiEvaluation {
            state: CiState::Missing,
            conflict: true,
            reason: None,
            checks: vec![CheckOutcome {
                name: "fmt + clippy + test (ubuntu-latest)".into(),
                state: CheckState::Missing,
                status: None,
                conclusion: None,
                id: None,
            }],
        };
        let conflict_eval = PrGateEvaluation {
            pr: 633,
            base_ref: "main".into(),
            merge: pr_merge_state(&approved, &clear_threads, &conflict_ci),
            threads: clear_threads,
            ci: conflict_ci,
        };
        assert!(
            pr_human_line(&approved, "feature/x", &head, &conflict_eval)
                .contains("pull request conflicts with main (no CI run until resolved)")
        );
    }

    /// Fake `gh` end-to-end coverage of K5 + L1/L2: config read from base commit
    /// (never head), unconfigured vs invalid base config, additive `--require-check`,
    /// paginated review threads (open vs resolved/outdated), exact head_sha + latest
    /// check-run attempt, and GitHub failure failing closed.
    #[cfg(unix)]
    #[test]
    fn fake_github_pr_gate_reads_base_config_threads_and_check_runs() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let gh_path = tmp.path().join("fake-gh");
        let log_path = tmp.path().join("gh.log");
        let state_path = tmp.path().join("state.json");
        let base_oid = "1".repeat(40);
        let head_oid = "2".repeat(40);
        let other_oid = "3".repeat(40);

        std::fs::write(
            &gh_path,
            format!(
                r#"#!/usr/bin/env python3
import json, pathlib, sys
args = sys.argv[1:]
with open({log:?}, "a") as f:
    f.write(json.dumps(args) + "\n")
state = json.loads(pathlib.Path({state:?}).read_text())
if args[:2] == ["repo", "view"]:
    print(json.dumps({{"owner": {{"login": "acme"}}, "name": "demo"}}))
    sys.exit(0)
if args[:2] == ["api", "graphql"]:
    query = args[args.index("-f") + 1]
    vars_map = {{}}
    i = 0
    while i < len(args):
        if args[i] == "-F" and i + 1 < len(args):
            k, _, v = args[i + 1].partition("=")
            vars_map[k] = v
            i += 2
        else:
            i += 1
    if "reviewThreads" in query:
        page = 2 if vars_map.get("after") == "c1" else 1
        threads = state["threads_page_1"] if page == 1 else state["threads_page_2"]
        has_next = page == 1 and bool(state["threads_page_2"])
        print(json.dumps({{"data": {{"repository": {{"pullRequest": {{
            "headRefName": "feat/test",
            "headRefOid": state["head_oid"],
            "baseRefName": "main",
            "baseRefOid": state["base_oid"],
            "baseRef": {{"target": {{"oid": state["base_oid"]}}}},
            "mergeable": state.get("mergeable", "MERGEABLE"),
            "mergeStateStatus": state.get("merge_state", "CLEAN"),
            "reviewThreads": {{
                "pageInfo": {{"hasNextPage": has_next, "endCursor": "c1" if has_next else None}},
                "nodes": threads
            }}
        }}}}}}}}))
        sys.exit(0)
    if "object(expression:" in query:
        expr = vars_map["expr"]
        cfg = state["configs"].get(expr)
        print(json.dumps({{"data": {{"repository": {{"object": cfg}}}}}}))
        sys.exit(0)
if args[:1] == ["api"] and "/check-runs" in args[1]:
    if state.get("check_runs_fail"):
        sys.stderr.write("HTTP 500\n")
        sys.exit(1)
    print(json.dumps({{"check_runs": state["check_runs"]}}))
    sys.exit(0)
sys.stderr.write("unexpected: " + " ".join(args) + "\n")
sys.exit(9)
"#,
                log = log_path.to_str().unwrap(),
                state = state_path.to_str().unwrap(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&gh_path).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&gh_path, perms).unwrap();
        let gh = gh_path.to_str().unwrap();

        let base_expr = format!("{base_oid}:{GATE_CONFIG_PATH}");
        let head_expr = format!("{head_oid}:{GATE_CONFIG_PATH}");
        let write_state = |val: serde_json::Value| {
            std::fs::write(&state_path, serde_json::to_string(&val).unwrap()).unwrap();
        };

        // 1. Base config read from base_oid (head_oid has a tampered config that must be ignored),
        //    paginated threads ignore resolved/outdated and count open on page 2,
        //    reruns pick latest attempt and ignore wrong-sha check run.
        write_state(serde_json::json!({
            "base_oid": base_oid,
            "head_oid": head_oid,
            "configs": {
                base_expr.clone(): {"__typename": "Blob", "isBinary": false, "text": "required_checks = [\"linux\", \"macos\"]\n"},
                head_expr.clone(): {"__typename": "Blob", "isBinary": false, "text": "required_checks = [\"tampered\"]\n"},
            },
            "threads_page_1": [
                {"isResolved": true, "isOutdated": false, "path": "a.rs", "line": 1, "comments": {"nodes": []}},
                {"isResolved": false, "isOutdated": true, "path": "b.rs", "line": 2, "comments": {"nodes": []}},
            ],
            "threads_page_2": [
                {"isResolved": false, "isOutdated": false, "path": "c.rs", "line": 3, "comments": {"nodes": [{"author": {"login": "rev"}, "body": "fix c"}]}},
            ],
            "check_runs": [
                {"id": 1, "name": "linux", "head_sha": head_oid, "status": "completed", "conclusion": "failure", "app": {"slug": "github-actions"}},
                {"id": 2, "name": "linux", "head_sha": head_oid, "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
                {"id": 3, "name": "macos", "head_sha": other_oid, "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
                {"id": 4, "name": "macos", "head_sha": head_oid, "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
            ],
        }));
        let (branch, head, base_ref, threads, ci) =
            evaluate_pr_github(gh, tmp.path(), 42, None, &[]).unwrap();
        assert_eq!(
            (branch.as_str(), head.as_str(), base_ref.as_str()),
            ("feat/test", head_oid.as_str(), "main")
        );
        assert!(matches!(
            threads,
            ThreadsEvaluation::Counted { open: 1, .. }
        ));
        assert_eq!(ci.state, CiState::Green);
        assert_eq!(ci.checks.len(), 2);
        let log_text = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            log_text.contains(&base_expr),
            "queried base config: {log_text}"
        );
        assert!(
            !log_text.contains(&head_expr),
            "never queried head config: {log_text}"
        );

        // 2. Missing base config -> unconfigured (L1); --require-check adds check (L2).
        write_state(serde_json::json!({
            "base_oid": base_oid,
            "head_oid": head_oid,
            "configs": {},
            "threads_page_1": [],
            "threads_page_2": [],
            "check_runs": [],
        }));
        let (_, _, _, _, ci) = evaluate_pr_github(gh, tmp.path(), 42, None, &[]).unwrap();
        assert_eq!(ci.state, CiState::Unconfigured);
        let (_, _, _, _, ci_added) =
            evaluate_pr_github(gh, tmp.path(), 42, None, &["linux".into()]).unwrap();
        assert_eq!(ci_added.state, CiState::Missing);

        // 3. Present but invalid base config -> fails closed (`unknown`), even with --require-check.
        write_state(serde_json::json!({
            "base_oid": base_oid,
            "head_oid": head_oid,
            "configs": {
                base_expr.clone(): {"__typename": "Blob", "isBinary": false, "text": "unknown_key = 1\n"},
            },
            "threads_page_1": [],
            "threads_page_2": [],
            "check_runs": [
                {"id": 1, "name": "linux", "head_sha": head_oid, "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
            ],
        }));
        let (_, _, _, _, ci_bad) =
            evaluate_pr_github(gh, tmp.path(), 42, None, &["linux".into()]).unwrap();
        assert_eq!(ci_bad.state, CiState::Unknown);

        // 4. GitHub check-runs failure -> fails closed (`unknown`).
        write_state(serde_json::json!({
            "base_oid": base_oid,
            "head_oid": head_oid,
            "configs": {
                base_expr: {"__typename": "Blob", "isBinary": false, "text": "required_checks = [\"linux\"]\n"},
            },
            "threads_page_1": [],
            "threads_page_2": [],
            "check_runs": [],
            "check_runs_fail": true,
        }));
        let (_, _, _, _, ci_err) = evaluate_pr_github(gh, tmp.path(), 42, None, &[]).unwrap();
        assert_eq!(ci_err.state, CiState::Unknown);
    }

    #[test]
    fn gate_args_accept_repeatable_require_check() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: GateArgs,
        }
        use clap::Parser as _;
        let parsed = Cli::try_parse_from([
            "gate",
            "#633",
            "--require-check",
            "linux",
            "--require-check",
            "macos",
            "--publish",
            "--json",
        ])
        .unwrap()
        .args;
        assert_eq!(parsed.target, "#633");
        assert_eq!(parsed.require_check, vec!["linux", "macos"]);
        assert!(parsed.publish && parsed.json);
    }
}
