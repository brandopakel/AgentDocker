//! GitHub Actions evidence for the pull request head and its target.
//! A job id identifies a check. Only a workflow run id can name a repair.
use crate::gate::full_commit;
use serde::{Deserialize, Serialize};

/// Aggregate state of the required GitHub Actions check runs on one exact commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Green,
    Pending,
    Failed,
    Cancelled,
    Missing,
    Unknown,
    Unconfigured,
}

impl CiState {
    pub fn as_str(self) -> &'static str {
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

    // The word summarizes all items. A repair still has to check each one.
    fn aggregate(states: impl Iterator<Item = Self>) -> Self {
        states
            .min_by_key(|state| match state {
                Self::Failed => 0,
                Self::Cancelled => 1,
                Self::Unknown => 2,
                Self::Missing => 3,
                Self::Pending => 4,
                Self::Green => 5,
                Self::Unconfigured => 6,
            })
            .unwrap_or(Self::Unknown)
    }

    pub fn allows_merge(self) -> bool {
        matches!(self, Self::Green | Self::Unconfigured)
    }
}

/// State of one required GitHub Actions check run on the exact head commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Green,
    Pending,
    Failed,
    Cancelled,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CheckOutcome {
    pub name: String,
    pub state: CheckState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CiEvaluation {
    pub state: CiState,
    pub conflict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub checks: Vec<CheckOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct GitHubCheckApp {
    pub slug: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct GitHubCheckRun {
    pub id: u64,
    pub name: String,
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub app: Option<GitHubCheckApp>,
    pub check_suite: Option<CheckSuite>,
}

impl From<CheckState> for CiState {
    fn from(state: CheckState) -> Self {
        match state {
            CheckState::Green => Self::Green,
            CheckState::Pending => Self::Pending,
            CheckState::Missing => Self::Missing,
            CheckState::Failed => Self::Failed,
            CheckState::Cancelled => Self::Cancelled,
        }
    }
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

pub fn evaluate_ci(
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
    let state = CiState::aggregate(checks.iter().map(|c| c.state.into()));
    CiEvaluation {
        state,
        conflict,
        reason: None,
        checks,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CheckSuite {
    pub id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub required_checks: Vec<String>,
    #[serde(default)]
    pub default_branch_push_workflows: Vec<String>,
    #[serde(default)]
    pub scheduled_workflows: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct WorkflowRun {
    pub id: u64,
    pub run_attempt: u64,
    pub path: String,
    pub event: String,
    pub head_branch: String,
    pub head_sha: String,
    pub check_suite_id: u64,
    pub status: String,
    pub conclusion: Option<String>,
}

impl WorkflowRun {
    fn file(&self) -> &str {
        self.path.strip_prefix(".github/workflows/").unwrap_or("")
    }

    fn state(&self) -> CiState {
        if self.id == 0
            || self.run_attempt == 0
            || self.check_suite_id == 0
            || !full_commit(&self.head_sha)
            || self.file().is_empty()
        {
            return CiState::Unknown;
        }
        match (self.status.as_str(), self.conclusion.as_deref()) {
            ("completed", Some("success")) => CiState::Green,
            ("completed", Some("cancelled")) => CiState::Cancelled,
            (
                "completed",
                Some("failure" | "timed_out" | "startup_failure" | "action_required"),
            ) => CiState::Failed,
            ("queued" | "requested" | "pending" | "waiting" | "in_progress", _) => CiState::Pending,
            _ => CiState::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TargetItem {
    pub name: String,
    pub state: CiState,
    pub reason: String,
    pub run: Option<WorkflowRun>,
}

impl TargetItem {
    fn unknown(name: &str, reason: &str) -> Self {
        Self {
            name: name.into(),
            state: CiState::Unknown,
            reason: reason.into(),
            run: None,
        }
    }

    fn workflow(
        name: &str,
        runs: Result<&[WorkflowRun], &String>,
        branch: &str,
        sha: Option<&str>,
    ) -> Self {
        let runs = match runs {
            Ok(runs) => runs,
            Err(reason) => return Self::unknown(name, reason),
        };
        let run = runs
            .iter()
            .filter(|r| {
                r.head_branch == branch
                    && r.file() == name
                    && match sha {
                        Some(tip) => r.event == "push" && r.head_sha == tip,
                        None => matches!(r.event.as_str(), "schedule" | "workflow_dispatch"),
                    }
            })
            .max_by_key(|r| (r.id, r.run_attempt));
        let (state, reason) = match run {
            None => (
                CiState::Missing,
                if sha.is_some() {
                    "no push run at tip"
                } else {
                    "no schedule or dispatch"
                },
            ),
            Some(r) => (
                r.state(),
                if r.status == "completed" {
                    r.conclusion.as_deref().unwrap_or("no conclusion")
                } else if r.status == "in_progress" {
                    "running"
                } else {
                    &r.status
                },
            ),
        };
        Self {
            name: name.into(),
            state,
            reason: reason.into(),
            run: run.cloned(),
        }
    }

    pub fn detail(&self) -> String {
        let mut text = format!("{} {} ({})", self.name, self.state.as_str(), self.reason);
        if let Some(r) = &self.run {
            text.push_str(&format!(
                " · {} {} run {} attempt {} at {}",
                r.file(),
                r.event,
                r.id,
                r.run_attempt,
                r.head_sha
            ));
        }
        text
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    pub branch: String,
    pub sha: String,
    pub state: CiState,
    pub items: Vec<TargetItem>,
}

impl Target {
    pub fn unknown(branch: &str, sha: &str, reason: &str) -> Self {
        Self::from_items(branch, sha, vec![TargetItem::unknown("target", reason)])
    }

    pub fn unconfigured(branch: &str, sha: &str, reason: &str) -> Self {
        let item = TargetItem {
            state: CiState::Unconfigured,
            ..TargetItem::unknown("target", reason)
        };
        Self::from_items(branch, sha, vec![item])
    }

    fn from_items(branch: &str, sha: &str, items: Vec<TargetItem>) -> Self {
        let state = CiState::aggregate(items.iter().map(|item| item.state));
        Self {
            branch: branch.into(),
            sha: sha.into(),
            state,
            items,
        }
    }

    pub fn invalidate(&mut self, reason: &str) {
        self.items.push(TargetItem::unknown("target", reason));
        self.state = CiState::aggregate(self.items.iter().map(|item| item.state));
    }

    /// Even a named red check cannot excuse a workflow still running.
    pub fn allows_merge(&self, repair: &[u64]) -> bool {
        if repair.is_empty() {
            return self.state.allows_merge();
        }
        let mut failures = Vec::new();
        for item in &self.items {
            if item.state == CiState::Green {
                continue;
            }
            let Some(run) = &item.run else { return false };
            if !matches!(item.state, CiState::Failed | CiState::Cancelled)
                || !matches!(run.state(), CiState::Failed | CiState::Cancelled)
                || !repair.contains(&run.id)
            {
                return false;
            }
            failures.push(run.id);
        }
        repair.iter().all(|id| failures.contains(id))
    }

    pub fn hold(&self) -> Option<String> {
        if self.state.allows_merge() {
            return None;
        }
        // Keep the chip's spoken name and tooltip short. The CLI lists
        // all evidence, including each successful item.
        let primary = self.items.iter().find(|item| item.state == self.state)?;
        let mut reasons = primary.detail();
        let others = self
            .items
            .iter()
            .filter(|item| !item.state.allows_merge())
            .count()
            - 1;
        if others > 0 {
            reasons.push_str(&format!(" (+{others} more)"));
        }

        let branch = if self.branch.is_empty() {
            "branch"
        } else {
            &self.branch
        };
        Some(format!(
            "Target {branch} {} · {reasons}",
            self.state.as_str()
        ))
    }
}

pub type Runs = Result<Vec<WorkflowRun>, String>;

/// Join only the latest push suites for this branch and tip. The same SHA
/// can also have PR, batch branch and other event suites with identical jobs.
fn push_checks(
    policy: &Policy,
    sha: &str,
    runs: &[WorkflowRun],
    checks: &[GitHubCheckRun],
) -> Vec<TargetItem> {
    let mut latest = std::collections::BTreeMap::new();
    for run in runs {
        let entry = latest.entry(run.file()).or_insert(run);
        if (run.id, run.run_attempt) > (entry.id, entry.run_attempt) {
            *entry = run;
        }
    }
    let suites: std::collections::BTreeMap<_, _> = latest
        .values()
        .map(|&run| (run.check_suite_id, run))
        .collect();
    if suites.len() != latest.len() {
        return policy
            .required_checks
            .iter()
            .map(|name| TargetItem::unknown(name, "ambiguous workflow suites"))
            .collect();
    }
    let jobs: Vec<_> = checks
        .iter()
        .filter(|c| {
            c.check_suite
                .as_ref()
                .is_some_and(|s| suites.contains_key(&s.id))
        })
        .cloned()
        .collect();
    evaluate_ci(&policy.required_checks, sha, &jobs, false)
        .checks
        .into_iter()
        .map(|c| {
            let run =
                c.id.and_then(|id| jobs.iter().find(|job| job.id == id))
                    .and_then(|job| suites.get(&job.check_suite.as_ref()?.id))
                    .map(|&r| r.clone());
            let state = CiState::from(c.state);
            // A completed job without a conclusion cannot be named as a
            // finished failure, even when its workflow failed.
            let state = if c.state == CheckState::Failed && c.conclusion.is_none() {
                CiState::Unknown
            } else {
                state
            };
            let reason = c
                .conclusion
                .or(c.status)
                .unwrap_or_else(|| "no matching push check".into());
            let mut item = TargetItem {
                name: c.name,
                state,
                reason,
                run,
            };
            if let Some(r) = &item.run {
                // A rerun can still expose the prior attempt's green checks.
                if matches!(r.state(), CiState::Pending | CiState::Unknown) {
                    item.state = r.state();
                    item.reason = format!("workflow {}", r.status);
                }
            }
            item
        })
        .collect()
}

pub fn evaluate_target(
    branch: &str,
    sha: &str,
    policy: &Policy,
    pushes: Runs,
    checks: Result<Vec<GitHubCheckRun>, String>,
    schedules: &std::collections::BTreeMap<String, Runs>,
) -> Target {
    let pushes = pushes.map(|runs| {
        runs.into_iter()
            .filter(|r| r.event == "push" && r.head_branch == branch && r.head_sha == sha)
            .collect::<Vec<_>>()
    });
    let mut items: Vec<_> = policy
        .default_branch_push_workflows
        .iter()
        .map(|file| TargetItem::workflow(file, pushes.as_deref(), branch, Some(sha)))
        .collect();
    match (&pushes, &checks) {
        (Ok(runs), Ok(jobs)) => items.extend(push_checks(policy, sha, runs, jobs)),
        (Err(error), _) | (_, Err(error)) => items.extend(
            policy
                .required_checks
                .iter()
                .map(|name| TargetItem::unknown(name, error)),
        ),
    }
    for file in &policy.scheduled_workflows {
        items.push(match schedules.get(file) {
            Some(runs) => TargetItem::workflow(file, runs.as_deref(), branch, None),
            None => TargetItem::unknown(file, "schedule not read"),
        });
    }
    Target::from_items(branch, sha, items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn push() -> WorkflowRun {
        WorkflowRun {
            id: 41,
            run_attempt: 1,
            path: ".github/workflows/build.yml".into(),
            event: "push".into(),
            head_branch: "main".into(),
            head_sha: "a".repeat(40),
            check_suite_id: 72,
            status: "completed".into(),
            conclusion: Some("success".into()),
        }
    }

    fn job() -> GitHubCheckRun {
        GitHubCheckRun {
            id: 101,
            name: "linux".into(),
            head_sha: push().head_sha,
            status: "completed".into(),
            conclusion: Some("success".into()),
            app: Some(GitHubCheckApp {
                slug: Some("github-actions".into()),
            }),
            check_suite: Some(CheckSuite { id: 72 }),
        }
    }

    fn schedule() -> WorkflowRun {
        WorkflowRun {
            id: 42,
            path: ".github/workflows/fuzz.yml".into(),
            event: "schedule".into(),
            head_sha: "b".repeat(40),
            check_suite_id: 73,
            ..push()
        }
    }

    fn assess(pushes: Vec<WorkflowRun>, jobs: Vec<GitHubCheckRun>, schedules: Runs) -> Target {
        let policy = Policy {
            required_checks: vec!["linux".into()],
            default_branch_push_workflows: vec!["build.yml".into()],
            scheduled_workflows: vec!["fuzz.yml".into()],
        };
        evaluate_target(
            "main",
            &push().head_sha,
            &policy,
            Ok(pushes),
            Ok(jobs),
            &BTreeMap::from([("fuzz.yml".into(), schedules)]),
        )
    }

    #[test]
    fn precedence_keeps_every_reason_and_repairs_only_named_finished_runs() {
        use CiState::*;
        let mut items = Vec::new();
        for state in [Green, Pending, Missing, Unknown, Cancelled, Failed] {
            items.insert(
                0,
                TargetItem {
                    name: "job".into(),
                    state,
                    reason: "test".into(),
                    run: Some(push()),
                },
            );
            let result = Target::from_items("main", &push().head_sha, items.clone());
            assert_eq!(result.state, state);
            assert_eq!(result.items, items);
            assert!(!result.allows_merge(&[41]));
            assert_eq!(result.allows_merge(&[]), state == Green);
        }
        let failed = WorkflowRun {
            conclusion: Some("failure".into()),
            ..push()
        };
        let cancelled = WorkflowRun {
            conclusion: Some("cancelled".into()),
            ..schedule()
        };
        let red = GitHubCheckRun {
            conclusion: Some("failure".into()),
            ..job()
        };
        let mut both = assess(vec![failed.clone()], vec![red.clone()], Ok(vec![cancelled]));
        assert_eq!(both.state, Failed);
        assert!(both.allows_merge(&[41, 42]));
        for ids in [&[][..], &[41], &[42], &[41, 42, 101]] {
            assert!(!both.allows_merge(ids));
        }
        both.invalidate("tip moved");
        assert_eq!(both.state, Failed);
        assert!(!both.allows_merge(&[41, 42]));
        let running = WorkflowRun {
            status: "queued".into(),
            conclusion: None,
            ..schedule()
        };
        for schedules in [Ok(vec![running]), Ok(vec![]), Err("rate limit".into())] {
            let held = assess(vec![failed.clone()], vec![red.clone()], schedules);
            assert_eq!(held.state, Failed);
            assert!(!held.allows_merge(&[41]));
            assert!(!held.allows_merge(&[41, 42]));
        }
    }

    #[test]
    fn only_push_suites_on_the_exact_default_tip_can_supply_a_check() {
        let green = assess(vec![push()], vec![job()], Ok(vec![schedule()]));
        assert_eq!(green.state, CiState::Green);
        assert!(green.hold().is_none());
        assert_eq!(green.items[1].run.as_ref().unwrap().id, 41);
        for wrong in [
            WorkflowRun {
                head_branch: "batch/next".into(),
                ..push()
            },
            WorkflowRun {
                event: "pull_request".into(),
                ..push()
            },
            WorkflowRun {
                head_sha: "c".repeat(40),
                ..push()
            },
            WorkflowRun {
                check_suite_id: 99,
                ..push()
            },
        ] {
            assert_eq!(
                assess(vec![wrong], vec![job()], Ok(vec![schedule()])).state,
                CiState::Missing
            );
        }
        let newer = WorkflowRun {
            id: 52,
            check_suite_id: 98,
            ..push()
        };
        for jobs in [
            vec![job()],
            vec![GitHubCheckRun {
                app: None,
                check_suite: Some(CheckSuite { id: 98 }),
                ..job()
            }],
        ] {
            assert_eq!(
                assess(vec![newer.clone(), push()], jobs, Ok(vec![schedule()])).state,
                CiState::Missing
            );
        }
        let running = WorkflowRun {
            run_attempt: 2,
            status: "in_progress".into(),
            conclusion: None,
            ..push()
        };
        let target = assess(vec![running, push()], vec![job()], Ok(vec![schedule()]));
        assert_eq!(target.state, CiState::Pending);
        assert!(!target.allows_merge(&[41]));
        assert!(target.hold().unwrap().contains("run 41 attempt 2"));
    }

    #[test]
    fn schedule_uses_the_latest_run_and_attempt_on_default_even_at_older_sha() {
        let failure = WorkflowRun {
            conclusion: Some("failure".into()),
            ..schedule()
        };
        let dispatch = WorkflowRun {
            id: 49,
            event: "workflow_dispatch".into(),
            ..schedule()
        };
        let read = |other| assess(vec![push()], vec![job()], Ok(vec![failure.clone(), other]));
        for unrelated in [
            WorkflowRun {
                head_branch: "feature".into(),
                ..dispatch.clone()
            },
            WorkflowRun {
                event: "push".into(),
                ..dispatch.clone()
            },
            WorkflowRun {
                id: 40,
                ..dispatch.clone()
            },
        ] {
            let held = read(unrelated);
            assert_eq!(held.state, CiState::Failed);
            assert!(held.allows_merge(&[42]));
            assert!(held.hold().unwrap().contains(&"b".repeat(40)));
        }
        assert_eq!(read(dispatch).state, CiState::Green);
        assert_eq!(
            read(WorkflowRun {
                run_attempt: 2,
                ..schedule()
            })
            .state,
            CiState::Green
        );
        assert_eq!(
            read(WorkflowRun {
                run_attempt: 2,
                status: "queued".into(),
                conclusion: None,
                ..schedule()
            })
            .state,
            CiState::Pending
        );
    }
}
