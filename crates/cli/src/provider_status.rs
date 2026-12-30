//! Normalized provider signals: never parse terminal prose or retain secrets.
use crate::client::{Backend, Client};
use agentdocker_core::{
    AgentRecord, ProviderIssue, ProviderIssueKind as Kind, ProviderReport, Request, Response,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use serde_json::Value;

#[derive(Args)]
pub struct ProviderArgs {
    #[command(subcommand)]
    command: ProviderCommand,
}

#[derive(Subcommand)]
enum ProviderCommand {
    /// Report a provider limit or interruption for the current process.
    #[command(about = "Report a provider limit or interruption", long_about)]
    Report {
        /// Agent id/name, or the current AgentDocker session from the environment.
        #[arg(help = "Agent name or ID", long_help)]
        #[arg(env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        /// usage, rate, budget, billing, concurrency, context, authentication, transport or unknown.
        #[arg(help = "Kind of provider limit or interruption", long_help)]
        #[arg(long)]
        kind: String,
        /// Only a reset time explicitly supplied by the provider, with offset.
        #[arg(help = "Reset time supplied by the provider", long_help)]
        #[arg(long)]
        reset_at: Option<DateTime<Utc>>,
        /// Explicit non-secret group matching the agent's provider-quota label.
        #[arg(help = "Provider quota group for this agent", long_help)]
        #[arg(long)]
        quota_group: Option<String>,
        /// Scope the report to this model; must match the agent's registered model.
        #[arg(help = "Report for the agent's registered model", long_help)]
        #[arg(long)]
        model: Option<String>,
    },
    /// Resume queued delivery after checking provider availability. Received
    /// input is not replayed, and existing uncertain-input protection remains.
    #[command(about = "Resume delivery after checking the provider", long_about)]
    Resume {
        /// Agent id/name, or the current AgentDocker session from the environment.
        #[arg(help = "Agent name or ID", long_help)]
        #[arg(env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
    },
    /// Start the session's bound input receiver again after the daemon gave
    /// up restarting it. The queue and the provider session are untouched.
    #[command(about = "Restart the session's input receiver", long_about)]
    Retry {
        /// Agent id/name, or the current AgentDocker session from the environment.
        #[arg(help = "Agent name or ID", long_help)]
        #[arg(env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
    },
}

pub async fn run(client: &Client, args: ProviderArgs) -> Result<()> {
    let name = match &args.command {
        ProviderCommand::Report { agent, .. }
        | ProviderCommand::Resume { agent }
        | ProviderCommand::Retry { agent } => agent,
    };
    let Response::Agent { agent } = client
        .call(&Request::Inspect {
            agent: name.clone(),
        })
        .await?
    else {
        anyhow::bail!("provider session was not found");
    };
    match args.command {
        ProviderCommand::Report {
            kind,
            reset_at,
            quota_group,
            model,
            ..
        } => {
            let kind = serde_json::from_value(Value::String(kind)).context("kind must be usage, rate, budget, billing, concurrency, context, authentication, transport or unknown")?;
            report(
                client,
                &agent,
                ProviderReport::Blocked {
                    issue: ProviderIssue {
                        kind,
                        reset_at,
                        quota_group,
                        model,
                    },
                },
            )
            .await?;
            println!("{}; accepted messages remain queued.", kind.label());
        }
        ProviderCommand::Resume { .. } => {
            let blocked = agent
                .provider_availability
                .as_ref()
                .filter(|s| s.issue.is_some())
                .context("this session has no recorded provider block")?;
            let response = client
                .call(&Request::ResumeProvider {
                    agent: agent.id.to_string(),
                    blocked_at: blocked.observed_at,
                })
                .await?;
            ensure!(
                matches!(response, Response::Ok),
                "provider resumption refused: {response:?}"
            );
            println!(
                "Queued delivery resumed; uncertain or previously received input is not replayed."
            );
        }
        ProviderCommand::Retry { .. } => {
            let response = client
                .call(&Request::RetryController {
                    agent: agent.id.to_string(),
                })
                .await?;
            ensure!(
                matches!(response, Response::Ok),
                "receiver retry refused: {response:?}"
            );
            println!(
                "The bound receiver will be started again within a second; queued input waits for it."
            );
        }
    }
    Ok(())
}

pub async fn report<B: Backend>(
    backend: &B,
    agent: &AgentRecord,
    report: ProviderReport,
) -> Result<()> {
    report_bound(backend, agent.id.as_str(), agent.process_started_at, report).await
}

pub async fn report_bound<B: Backend>(
    backend: &B,
    agent: &str,
    generation: Option<DateTime<Utc>>,
    report: ProviderReport,
) -> Result<()> {
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        backend.call(Request::ReportProvider {
            agent: agent.into(),
            process_started_at: generation.context("provider process identity is unavailable")?,
            observed_at: Utc::now(),
            report,
        }),
    )
    .await
    .context("provider status report timed out")??;
    ensure!(
        matches!(response, Response::Ok),
        "provider status report refused: {response:?}"
    );
    Ok(())
}

pub async fn recovered<B: Backend>(backend: &B, agent: &AgentRecord) -> Result<()> {
    let Some(state) = agent.provider_availability.as_ref() else {
        return Ok(());
    };
    // A standing block, or the daemon's lift of one for a retry that this
    // turn just proved went through: either way it is over, and the count
    // of retries with it. The report names that exact observation.
    let blocked_at = match state.standing() {
        agentdocker_core::ProviderStanding::Blocked { since, .. } => since,
        agentdocker_core::ProviderStanding::Retrying {
            blocked_at: Some(lifted),
            ..
        } => lifted,
        _ => return Ok(()),
    };
    report(backend, agent, ProviderReport::Recovered { blocked_at }).await?;
    Ok(())
}

/// Claude Code StopFailure supplies a typed failure code. Its current contract
/// supplies no reset timestamp. Do not guess one from a human-facing message.
pub fn claude(error: Option<&str>) -> ProviderIssue {
    ProviderIssue::local(match error {
        Some("rate_limit") => Kind::Rate,
        Some("billing_error") => Kind::Billing,
        Some("authentication_failed" | "oauth_org_not_allowed" | "cloud_credential_error") => {
            Kind::Authentication
        }
        Some("server_error" | "overloaded") => Kind::Transport,
        _ => Kind::Unknown,
    })
}

/// Codex 0.154 app-server's structured CodexErrorInfo, including providers
/// selected behind Codex. Unrecognized failures keep their uncertainty.
pub fn codex(error: &Value) -> ProviderIssue {
    let info = error
        .get("codexErrorInfo")
        .or_else(|| error.get("data").and_then(|d| d.get("codexErrorInfo")));
    ProviderIssue::local(match info.and_then(Value::as_str) {
        Some("contextWindowExceeded") => Kind::Context,
        Some("sessionBudgetExceeded") => Kind::Budget,
        Some("usageLimitExceeded") => Kind::Usage,
        Some("rateLimitExceeded") => Kind::Rate,
        Some("serverOverloaded") => Kind::Transport,
        Some("unauthorized") => Kind::Authentication,
        _ if info.is_some_and(|v| v.is_object()) => {
            let status = info
                .and_then(Value::as_object)
                .and_then(|m| m.values().next())
                .and_then(|v| v.get("httpStatusCode"))
                .and_then(Value::as_u64);
            match status {
                Some(429) => Kind::Rate,
                Some(401 | 403) => Kind::Authentication,
                Some(402) => Kind::Billing,
                Some(500..=599) => Kind::Transport,
                _ => Kind::Unknown,
            }
        }
        _ => Kind::Unknown,
    })
}

#[derive(Debug)]
pub struct Failure(pub ProviderIssue);
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.kind.label())
    }
}
impl std::error::Error for Failure {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_codes_are_normalized_without_inferring_scope_or_reset_from_text() {
        for (code, kind) in [
            ("usageLimitExceeded", Kind::Usage),
            ("rateLimitExceeded", Kind::Rate),
            ("sessionBudgetExceeded", Kind::Budget),
            ("contextWindowExceeded", Kind::Context),
            ("unauthorized", Kind::Authentication),
            ("newProviderError", Kind::Unknown),
        ] {
            let issue = codex(
                &serde_json::json!({"codexErrorInfo":code,"message":"private account; resets tomorrow"}),
            );
            assert_eq!(issue, ProviderIssue::local(kind));
        }
        assert_eq!(
            codex(
                &serde_json::json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":429}}})
            ),
            ProviderIssue::local(Kind::Rate)
        );
        assert_eq!(claude(Some("rate_limit")), ProviderIssue::local(Kind::Rate));
        assert_eq!(claude(None), ProviderIssue::local(Kind::Unknown));
    }
}
