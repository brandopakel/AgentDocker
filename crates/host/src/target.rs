//! Bounded, read-only GitHub requests shared by the gate and desktop.
//! Read the policy by commit, never from the checkout or a PR's head.
use agentdocker_core::gate::full_commit;
use agentdocker_core::target::{
    BranchHistory, GitHubCheckRun, Policy, Runs, Target, WorkflowRun, evaluate_target,
};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

pub const GATE_CONFIG_PATH: &str = ".config/agentdocker/gate.toml";
pub type BaseConfig = Result<Option<Policy>, String>;

pub fn parse_gate_config(text: &str) -> Result<Policy, String> {
    let mut policy: Policy =
        toml::from_str(text).map_err(|e| format!("invalid {GATE_CONFIG_PATH}: {e}"))?;
    let mut checks = Vec::new();
    for raw in policy.required_checks {
        let name = raw.trim();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(format!("invalid {GATE_CONFIG_PATH}: invalid check name"));
        }
        if !checks.iter().any(|existing| existing == name) {
            checks.push(name.to_owned());
        }
    }
    if checks.is_empty() {
        return Err(format!(
            "invalid {GATE_CONFIG_PATH}: required_checks must list at least one check"
        ));
    }
    policy.required_checks = checks;
    for files in [
        &mut policy.default_branch_push_workflows,
        &mut policy.default_branch_trailing_workflows,
        &mut policy.scheduled_workflows,
    ] {
        let mut seen = std::collections::BTreeSet::new();
        files.retain(|file| seen.insert(file.clone()));
        if files.len() > 16
            || files.iter().any(|file| {
                file.starts_with('.')
                    || file.len() > 128
                    || !file.ends_with(".yml") && !file.ends_with(".yaml")
                    || !file
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            })
        {
            return Err(format!(
                "invalid {GATE_CONFIG_PATH}: expected up to 16 literal workflow filenames per list"
            ));
        }
    }
    if let Some(file) = policy
        .default_branch_trailing_workflows
        .iter()
        .find(|file| policy.default_branch_push_workflows.contains(file))
    {
        return Err(format!(
            "invalid {GATE_CONFIG_PATH}: {file} is both a tip and a trailing workflow"
        ));
    }
    Ok(policy)
}

const BASE_CONFIG_QUERY: &str = r#"
query($owner: String!, $name: String!, $expr: String!) {
  repository(owner: $owner, name: $name) {
    object(expression: $expr) {
      __typename
      ... on Blob { text isBinary isTruncated }
    }
  }
}
"#;

const DEFAULT_QUERY: &str = r#"
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name target { oid } }
  }
}
"#;

#[derive(Deserialize)]
struct CheckPage {
    total_count: usize,
    check_runs: Vec<GitHubCheckRun>,
}

#[derive(Deserialize)]
struct RunPage {
    total_count: usize,
    workflow_runs: Vec<WorkflowRun>,
}

pub struct Reader<'a> {
    gh: &'a str,
    dir: &'a Path,
    repo: &'a str,
    timeout: Duration,
    deadline: Instant,
}

impl<'a> Reader<'a> {
    pub fn new(
        gh: &'a str,
        dir: &'a Path,
        repo: &'a str,
        timeout: Duration,
        budget: Duration,
    ) -> Self {
        Self {
            gh,
            dir,
            repo,
            timeout,
            deadline: Instant::now() + budget,
        }
    }

    fn api<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("GitHub read timed out".into());
        }
        let argv = [self.gh, "api"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut env: Vec<_> = crate::project::REPOSITORY_ENV
            .into_iter()
            .chain(["GH_REPO"])
            .map(|name| (name, None))
            .collect();
        let quiet = Some(std::ffi::OsStr::new("1"));
        env.extend([
            ("GH_PROMPT_DISABLED", quiet),
            ("GH_NO_UPDATE_NOTIFIER", quiet),
            ("NO_COLOR", quiet),
        ]);
        let out = crate::command::run_with_env(self.dir, &argv, left.min(self.timeout), &env)
            .map_err(|e| e.to_string())?;
        if !out.success {
            return Err(format!(
                "GitHub read failed: {}",
                out.text.trim().chars().take(200).collect::<String>()
            ));
        }
        serde_json::from_str(&out.stdout).map_err(|e| format!("invalid GitHub response: {e}"))
    }

    fn repository(&self, query: &str, extra: &[&str]) -> Result<Value, String> {
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or("missing repository owner")?;
        let query = format!("query={query}");
        let owner = format!("owner={owner}");
        let name = format!("name={name}");
        let mut args = vec!["graphql", "-f", &query, "-f", &owner, "-f", &name];
        args.extend_from_slice(extra);
        let mut value: Value = self.api(&args)?;
        if value
            .get("errors")
            .is_some_and(|v| v.as_array().is_none_or(|e| !e.is_empty()))
        {
            return Err("GitHub GraphQL returned errors".into());
        }
        value
            .pointer_mut("/data/repository")
            .filter(|repo| repo.is_object())
            .map(Value::take)
            .ok_or_else(|| "missing GitHub repository".to_owned())
    }

    pub fn config(&self, sha: &str) -> BaseConfig {
        if !full_commit(sha) {
            return Err("no live base commit".into());
        }
        let expr = format!("expr={sha}:{GATE_CONFIG_PATH}");
        let repo = self.repository(BASE_CONFIG_QUERY, &["-f", &expr])?;
        match repo.get("object") {
            Some(Value::Null) => Ok(None),
            Some(blob)
                if blob["__typename"] == "Blob"
                    && blob["isBinary"] == false
                    && blob["isTruncated"] == false =>
            {
                parse_gate_config(blob["text"].as_str().ok_or("missing gate.toml text")?).map(Some)
            }
            _ => Err(format!(
                "could not read {GATE_CONFIG_PATH} as complete text"
            )),
        }
    }

    /// Re-read the PR after fetching its evidence. A retarget, force push
    /// or default-branch change makes the earlier assessment stale.
    pub fn confirm(
        &self,
        number: u64,
        head: &str,
        default: &str,
        target: &Target,
    ) -> Result<(), String> {
        let repo = self.repository(
            r#"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequest(number: $number) { headRefOid baseRefName baseRef { target { oid } } }
  }
}
"#,
            &["-F", &format!("number={number}")],
        )?;
        let pr = &repo["pullRequest"];
        if repo["defaultBranchRef"]["name"] != default
            || pr["headRefOid"] != head
            || pr["baseRefName"] != target.branch
            || pr["baseRef"]["target"]["oid"] != target.sha
        {
            return Err("PR head, base or default branch changed or could not be confirmed".into());
        }
        Ok(())
    }

    fn default_tip(&self) -> Result<(String, String), String> {
        let repo = self.repository(DEFAULT_QUERY, &[])?;
        let branch = &repo["defaultBranchRef"];
        let name = branch["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("missing default branch")?;
        let sha = branch["target"]["oid"]
            .as_str()
            .filter(|s| full_commit(s))
            .ok_or("missing live default tip")?;
        Ok((name.to_owned(), sha.to_owned()))
    }

    // A short page alone cannot prove completeness. GitHub caps filtered
    // searches and the set can change between requests.
    fn pages<T>(
        &self,
        mut fetch: impl FnMut(usize) -> Result<(usize, Vec<T>), String>,
    ) -> Result<Vec<T>, String> {
        let mut all = Vec::new();
        let mut expected = None;
        for page in 1..=20 {
            let (total, rows) = fetch(page)?;
            if expected.replace(total).is_some_and(|n| n != total)
                || rows.len() != 100.min(total.saturating_sub(all.len()))
            {
                return Err("incomplete or changing GitHub results".into());
            }
            all.extend(rows);
            if all.len() == total {
                return Ok(all);
            }
        }
        Err("GitHub page limit reached".into())
    }

    pub fn checks(&self, sha: &str) -> Result<Vec<GitHubCheckRun>, String> {
        if !full_commit(sha) {
            return Err("invalid check commit".into());
        }
        self.pages(|page| {
            let checks: CheckPage = self.api(&[&format!(
                "repos/{}/commits/{sha}/check-runs?filter=all&per_page=100&page={page}",
                self.repo
            )])?;
            Ok((checks.total_count, checks.check_runs))
        })
    }

    fn pushes(&self, branch: &str, sha: &str) -> Runs {
        self.pages(|page| {
            let runs: RunPage = self.api(&[
                &format!(
                    "repos/{}/actions/runs?event=push&head_sha={sha}&per_page=100&page={page}",
                    self.repo
                ),
                "--method",
                "GET",
                "-f",
                &format!("branch={branch}"),
            ])?;
            Ok((runs.total_count, runs.workflow_runs))
        })
    }

    fn schedule(&self, branch: &str, file: &str) -> Runs {
        let mut latest = Vec::new();
        for event in ["schedule", "workflow_dispatch"] {
            let page: RunPage = self.api(&[
                &format!(
                    "repos/{}/actions/workflows/{file}/runs?event={event}&per_page=1",
                    self.repo
                ),
                "--method",
                "GET",
                "-f",
                &format!("branch={branch}"),
            ])?;
            if page.workflow_runs.len() != page.total_count.min(1)
                || page.workflow_runs.iter().any(|r| {
                    r.event != event
                        || r.head_branch != branch
                        || r.path != format!(".github/workflows/{file}")
                })
            {
                return Err("incomplete or mismatched workflow response".into());
            }
            latest.extend(page.workflow_runs);
        }
        Ok(latest)
    }

    fn trailing(&self, branch: &str, file: &str, limit: usize) -> Runs {
        // One page per workflow. No finished evidence in this bounded
        // window is a hold, never a reason to trust an older cached result.
        // Leave room for the first over-limit push and retries without
        // downloading a hundred full Actions records for every short queue.
        let count = (limit + 2).clamp(10, 100);
        let page: RunPage = self.api(&[
            &format!(
                "repos/{}/actions/workflows/{file}/runs?event=push&per_page={count}",
                self.repo
            ),
            "--method",
            "GET",
            "-f",
            &format!("branch={branch}"),
        ])?;
        let mut runs = page.workflow_runs;
        let mut numbers = std::collections::BTreeSet::new();
        if runs.len() != page.total_count.min(count)
            || runs.iter().any(|r| {
                r.event != "push"
                    || r.head_branch != branch
                    || r.path != format!(".github/workflows/{file}")
                    || !numbers.insert(r.run_number)
            })
        {
            return Err("incomplete or mismatched trailing workflow response".into());
        }
        // GitHub lists only the latest attempt of each run. Recover a
        // decisive previous result during a retry, including a red one.
        if let Some(retry) = runs
            .iter()
            .filter(|r| r.status == "completed" || r.run_attempt > 1)
            .max_by_key(|r| r.run_number)
            .filter(|r| r.status != "completed")
        {
            let attempt = retry.run_attempt - 1;
            let previous: WorkflowRun = self.api(&[&format!(
                "repos/{}/actions/runs/{}/attempts/{attempt}",
                self.repo, retry.id
            )])?;
            if previous.id != retry.id
                || previous.run_number != retry.run_number
                || previous.head_sha != retry.head_sha
                || previous.run_attempt != attempt
                || previous.status != "completed"
            {
                return Err("missing or mismatched previous attempt".into());
            }
            runs.push(previous);
        }
        Ok(runs)
    }

    /// Follow only explicit first-parent edges. GitHub's commit list also
    /// contains side branches and the local checkout can be stale or shallow.
    fn first_parents(&self, tip: &str, limit: usize) -> Result<Vec<String>, String> {
        let mut chain = vec![tip.to_string()];
        // Share one walk across workflows. Re-anchor at a missing parent
        // after a large merge. A truncated walk cannot prove a distant run.
        for _ in 0..4 {
            let sha = chain.last().unwrap();
            let edges: Vec<(String, Option<String>)> = self.api(&[
                &format!("repos/{}/commits?sha={sha}&per_page=100", self.repo),
                "--jq",
                "map([.sha, .parents[0].sha])",
            ])?;
            if edges.first().is_none_or(|(start, _)| start != sha) {
                return Err("missing first-parent history".into());
            }
            let edges: std::collections::BTreeMap<_, _> = edges.into_iter().collect();
            while let Some(parent) = edges.get(chain.last().unwrap()) {
                let Some(parent) = parent else {
                    return Ok(chain);
                };
                if !full_commit(parent) || chain.contains(parent) {
                    return Err("invalid first-parent history".into());
                }
                chain.push(parent.clone());
                if chain.len() == limit + 2 {
                    return Ok(chain);
                }
            }
        }
        Ok(chain)
    }

    pub fn target(&self, branch: &str, sha: &str, default: &str, config: &BaseConfig) -> Target {
        if branch.is_empty() || default.is_empty() || !full_commit(sha) {
            return Target::unknown(branch, sha, "missing live base or default branch");
        }
        if branch != default {
            return Target::unconfigured(branch, sha, "base is not the default branch");
        }
        let policy = match config {
            Err(error) => return Target::unknown(branch, sha, error),
            Ok(None) => return Target::unconfigured(branch, sha, "no gate.toml on base"),
            Ok(Some(policy)) => policy,
        };
        let pushes = self.pushes(branch, sha);
        let checks = self.checks(sha);
        let schedules = policy
            .scheduled_workflows
            .iter()
            .map(|file| (file.clone(), self.schedule(branch, file)))
            .collect();
        let trailing = policy
            .default_branch_trailing_workflows
            .iter()
            .map(|file| {
                (
                    file.clone(),
                    self.trailing(branch, file, policy.trailing_limit()),
                )
            })
            .collect();
        let mut history = BranchHistory {
            schedules,
            trailing,
            ..Default::default()
        };
        if history.trailing.values().any(|runs| {
            runs.as_ref().is_ok_and(|runs| {
                !runs
                    .iter()
                    .any(|r| r.status == "completed" && r.head_sha == sha)
            })
        }) {
            history.first_parents = self
                .first_parents(sha, policy.trailing_limit())
                .unwrap_or_default();
        }
        evaluate_target(branch, sha, policy, pushes, checks, &history)
    }

    /// One desktop read serves every PR in this repository. The CLI already
    /// has the base from its PR snapshot and rechecks the PR itself.
    pub fn read_default(&self) -> Target {
        let (branch, sha) = match self.default_tip() {
            Ok(tip) => tip,
            Err(error) => return Target::unknown("", "", &error),
        };
        let mut target = self.target(&branch, &sha, &branch, &self.config(&sha));
        match self.default_tip() {
            Ok((name, tip)) if name == branch && tip == sha => (),
            Ok(_) => target.invalidate("default branch moved during lookup"),
            Err(error) => target.invalidate(&error),
        }
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::target::CiState;

    #[test]
    fn config_keeps_exact_workflow_filenames_and_bounds_the_number_of_reads() {
        let config = |names: &str| {
            parse_gate_config(&format!(
                "required_checks=['build']\nscheduled_workflows=[{names}]"
            ))
        };
        assert_eq!(
            config("'fuzz.yml','fuzz.yml'").unwrap().scheduled_workflows,
            ["fuzz.yml"]
        );
        for name in [
            "../fuzz.yml",
            "*",
            "qa.yml?branch=other",
            ".hidden.yml",
            "a/b.yml",
            "bad.txt",
            "",
        ] {
            assert!(config(&format!("'{name}'")).is_err());
        }
        assert!(
            config(
                &(0..17)
                    .map(|i| format!("'{i}.yml'"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
            .is_err()
        );
        let policy =
            parse_gate_config(include_str!("../../../.config/agentdocker/gate.toml")).unwrap();
        assert_eq!(policy.default_branch_push_workflows, ["ci.yml"]);
        assert_eq!(policy.trailing_limit(), 3);
        assert_eq!(
            policy.default_branch_trailing_workflows,
            [
                "containers.yml",
                "desktop.yml",
                "cli-release.yml",
                "performance.yml"
            ]
        );
        assert_eq!(policy.scheduled_workflows, ["fuzz.yml"]);
    }

    #[test]
    fn trailing_policy_is_disjoint_and_zero_requires_the_tip() {
        let policy = "required_checks=['test']\ndefault_branch_push_workflows=['ci.yml']\n";
        let read = |value: &str| {
            parse_gate_config(&format!(
                "{policy}default_branch_trailing_workflows={value}"
            ))
        };
        assert_eq!(read("['job.yml']").unwrap().trailing_limit(), 3);
        assert_eq!(
            read("['job.yml']\ntrailing_max_merges=0")
                .unwrap()
                .trailing_limit(),
            0
        );
        assert!(read("['ci.yml']").is_err());
        assert!(read("['../job.yml']").is_err());
        assert!(read("[]\ntrailing_max_merges=-1").is_err());
    }

    #[test]
    fn pagination_rejects_partial_changing_and_truncated_answers() {
        let reader = Reader::new(
            "unused",
            Path::new("."),
            "org/app",
            Duration::ZERO,
            Duration::ZERO,
        );
        let pages = reader
            .pages(|page| Ok((101, vec![page; if page == 1 { 100 } else { 1 }])))
            .unwrap();
        assert_eq!(pages[100], 2);
        assert!(reader.pages(|_| Ok((101, vec![1; 99]))).is_err());
        assert!(reader.pages(|page| Ok((200 + page, vec![1; 100]))).is_err());
        assert!(reader.pages(|_| Ok((2001, vec![1; 100]))).is_err());
        let timed_out = reader.read_default();
        assert_eq!(timed_out.state, CiState::Unknown);
        assert!(timed_out.hold().unwrap().contains("timed out"));
        let tip = "a".repeat(40);
        assert_eq!(
            reader.target("stack", &tip, "main", &Ok(None)).state,
            CiState::Unconfigured
        );
        assert_eq!(
            reader.target("main", &tip, "main", &Ok(None)).state,
            CiState::Unconfigured
        );
        assert_eq!(
            reader
                .target("main", &tip, "main", &Err("rate limited".into()))
                .state,
            CiState::Unknown
        );
        assert_eq!(
            reader.target("main", "", "main", &Ok(None)).state,
            CiState::Unknown
        );
    }
}
