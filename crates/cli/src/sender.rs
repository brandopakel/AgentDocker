//! A provider's shell commands must not silently speak as the human. Explicit
//! sender flags/environment remain authoritative; ordinary terminals keep the
//! human default. An inferred provider requires one exact live registry owner.
use crate::client::Client;
use agentdocker_core::{AgentRecord, Request, Response};
use agentdocker_host::procinfo::{self, Process};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

pub async fn resolve(client: &Client, explicit: Option<String>) -> Result<Option<String>> {
    if explicit.is_some() {
        return Ok(explicit);
    }
    let table =
        procinfo::processes().context("cannot determine the CLI sender's process ancestry")?;
    let parent = table
        .iter()
        .find(|process| process.pid == std::process::id())
        .context("CLI caller is missing from the process snapshot; specify the sender explicitly")?
        .ppid;
    let Some((process, runtime)) = provider_ancestor(parent, &table)? else {
        // No provider among the parents, but the environment says one is
        // there: never speak as the person on that.
        if let Some(variable) = provider_environment(|name| std::env::var_os(name)) {
            bail!(
                "this command runs inside a provider session ({variable} is set) whose process could not be found; pass your agent's id with --as"
            );
        }
        return Ok(None);
    };
    let born = procinfo::start_time(process.pid)
        .context("cannot verify the provider caller's birth time; specify the sender explicitly")?;
    let Response::Agents { agents, .. } = client
        .call(&Request::List {
            all: false,
            project: None,
            labels: BTreeMap::new(),
        })
        .await?
    else {
        bail!("daemon did not identify the provider caller; specify the sender explicitly");
    };
    let sender = select(&agents, process.pid, born, runtime, |agent| {
        agentdocker_host::provider_input::owns_codex_process(agent, process.pid, &table)
    })?;
    ensure!(
        procinfo::start_time(process.pid) == Some(born),
        "provider caller changed while resolving the sender"
    );
    Ok(Some(sender))
}

/// Offline counterpart to the daemon's `person_refusal` check: used when
/// `agentd` is positively absent (`presence::Reading::Vacant`) so an agent
/// running inside a provider session or passing `--as <agent>` can never run
/// a person-only offline operation such as `agentdocker repo clean`.
pub fn ensure_person_offline(explicit: Option<&str>) -> Result<()> {
    ensure_person_for(explicit, "clean a repository")
}

pub(crate) fn ensure_person_stop_agents() -> Result<()> {
    ensure_person_for(None, "stop all supervised sessions")
}

pub(crate) fn ensure_person_readback() -> Result<()> {
    ensure_person_for(None, "confirm a readback")
}

/// Check the connecting process itself as well as its parents. The
/// receiver cannot rely on the client having run its own CLI checks.
pub(crate) fn ensure_person_peer(pid: u32, table: &[Process]) -> Result<()> {
    ensure!(
        pid > 1 && provider_ancestor(pid, table)?.is_none(),
        "only the person may confirm a readback"
    );
    Ok(())
}

fn ensure_person_for(explicit: Option<&str>, action: &str) -> Result<()> {
    if let Some(who) = explicit
        && !who.is_empty()
        && who != agentdocker_core::HUMAN
    {
        bail!("only the person may {action}");
    }
    let table =
        procinfo::processes().context("cannot determine the CLI caller's process ancestry")?;
    check_person(action, std::process::id(), &table, |name| {
        std::env::var_os(name)
    })
}

fn check_person(
    action: &str,
    pid: u32,
    table: &[Process],
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<()> {
    if let Some(agent_id) = get("AGENTDOCKER_AGENT_ID")
        && !agent_id.is_empty()
        && agent_id != agentdocker_core::HUMAN
    {
        bail!("only the person may {action}");
    }
    let parent = table
        .iter()
        .find(|process| process.pid == pid)
        .context("CLI caller is missing from the process snapshot; cannot verify person caller")?
        .ppid;
    if let Some((_, runtime)) = provider_ancestor(parent, table)? {
        bail!("only the person may {action} (this command runs inside a {runtime} session)");
    }
    if let Some(variable) = provider_environment(get) {
        bail!(
            "only the person may {action} (this command runs inside a provider session; {variable} is set)"
        );
    }
    Ok(())
}

/// The variable a provider sets in every command it runs, if one is set:
/// Claude Code's `CLAUDECODE` and `CLAUDE_CODE_SESSION_ID`, Codex's
/// `CODEX_THREAD_ID`, the Antigravity CLI's `ANTIGRAVITY_CONVERSATION_ID`.
pub(crate) fn provider_environment(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<&'static str> {
    [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "ANTIGRAVITY_CONVERSATION_ID",
    ]
    .into_iter()
    .find(|name| get(name).is_some_and(|value| !value.is_empty()))
}

fn provider_ancestor(mut pid: u32, table: &[Process]) -> Result<Option<(&Process, &'static str)>> {
    let mut visited = BTreeSet::new();
    for _ in 0..64 {
        if pid <= 1 {
            return Ok(None);
        }
        ensure!(
            visited.insert(pid),
            "cyclic CLI process ancestry; specify the sender explicitly"
        );
        let process = table
            .iter()
            .find(|p| p.pid == pid)
            .context("incomplete CLI process ancestry; specify the sender explicitly")?;
        if let Some(runtime) = procinfo::session_runtime_of(&process.argv) {
            return Ok(Some((process, runtime)));
        }
        // Codex 0.162+ runs a terminal conversation's commands in an
        // app-server several conversations share: it is none of them, so a
        // command under it cannot be told from its conversation, and must
        // never fall through to speaking as the person.
        if procinfo::is_codex_binary(&process.argv) {
            bail!(
                "this command runs inside a Codex server that several conversations share, so who sent it cannot be told; pass your agent's id with --as"
            );
        }
        pid = process.ppid;
    }
    bail!("CLI process ancestry exceeds its bound; specify the sender explicitly")
}

fn select(
    agents: &[AgentRecord],
    pid: u32,
    born: DateTime<Utc>,
    runtime: &str,
    owns_provider: impl Fn(&AgentRecord) -> bool,
) -> Result<String> {
    let records: Vec<&AgentRecord> = agents
        .iter()
        .filter(|agent| {
            agent.status.is_live()
                && agent.container.is_none()
                && agent.spec.runtime == runtime
                && ((agent.pid == Some(pid) && agent.process_started_at == Some(born))
                    || owns_provider(agent))
        })
        .collect();
    // One provider session the daemon still holds twice (a hook from a
    // moved shell once registered it again, and nothing folds the second
    // while both live) is one caller: the record that stays speaks for it,
    // as it answers the session's registrations.
    if let [first, rest @ ..] = records.as_slice()
        && !rest.is_empty()
        && rest
            .iter()
            .all(|other| agentdocker_core::identity::same_live_session(first, other))
        && let Some(kept) = agentdocker_core::identity::keeper(records.iter().copied(), |_| false)
    {
        return Ok(kept.id.to_string());
    }
    let owners: BTreeSet<_> = records.iter().map(|agent| agent.id.to_string()).collect();
    ensure!(
        owners.len() == 1,
        "provider caller has no unique live registered identity; use its bound MCP tools or specify the sender explicitly"
    );
    Ok(owners.into_iter().next().expect("one owner checked"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_s_environment_is_a_session_even_without_its_process() {
        let set = |names: &'static [&'static str]| {
            move |name: &str| names.contains(&name).then(|| std::ffi::OsString::from("x"))
        };
        assert_eq!(provider_environment(set(&[])), None);
        assert_eq!(
            provider_environment(set(&["CODEX_THREAD_ID"])),
            Some("CODEX_THREAD_ID")
        );
        assert_eq!(
            provider_environment(set(&["CLAUDECODE"])),
            Some("CLAUDECODE")
        );
        assert_eq!(
            provider_environment(set(&["CLAUDE_CODE_SESSION_ID"])),
            Some("CLAUDE_CODE_SESSION_ID")
        );
        assert_eq!(
            provider_environment(|_| Some(std::ffi::OsString::new())),
            None,
            "empty is unset"
        );
    }
    use agentdocker_core::{AgentSpec, AgentStatus};

    fn process(pid: u32, ppid: u32, program: &str) -> Process {
        Process {
            pid,
            ppid,
            argv: vec![program.into()],
        }
    }

    #[test]
    fn readback_rejects_agent_clients_and_peers_even_when_nested() {
        assert!(ensure_person_for(Some("agent"), "confirm a readback").is_err());
        let mut table = [
            process(10, 20, "agentdocker"),
            process(20, 30, "zsh"),
            process(30, 1, "codex"),
        ];
        let client = |processes: &[Process], variable: &str| {
            check_person("confirm a readback", 10, processes, |name| {
                (name == variable).then(|| "agent".into())
            })
        };
        assert!(client(&table, "").is_err());
        assert!(ensure_person_peer(10, &table).is_err());
        assert!(ensure_person_peer(30, &table).is_err());
        assert!(ensure_person_peer(10, &table[..2]).is_err());
        table[2] = process(30, 1, "terminal");
        assert!(ensure_person_peer(10, &table).is_ok());
        assert!(client(&table, "").is_ok());
        assert!(client(&table, "AGENTDOCKER_AGENT_ID").is_err());
        assert!(client(&table, "CODEX_THREAD_ID").is_err());
    }

    #[test]
    fn nested_providers_use_the_nearest_caller_and_unknown_ancestry_never_becomes_human() {
        let table = [
            process(10, 20, "zsh"),
            process(20, 30, "claude"),
            process(30, 1, "codex"),
        ];
        let (caller, runtime) = provider_ancestor(10, &table).unwrap().unwrap();
        assert_eq!((caller.pid, runtime), (20, "claude-code"));
        assert!(
            provider_ancestor(10, &[process(10, 1, "zsh")])
                .unwrap()
                .is_none()
        );
        assert!(provider_ancestor(10, &[process(10, 20, "zsh")]).is_err());
        assert!(provider_ancestor(10, &[process(10, 10, "zsh")]).is_err());
    }

    #[test]
    fn a_command_inside_a_shared_codex_server_never_speaks_as_the_person() {
        let server = Process {
            pid: 20,
            ppid: 1,
            argv: [
                "codex",
                "app-server",
                "--listen",
                "unix://",
                "--managed-daemon",
            ]
            .map(str::to_owned)
            .to_vec(),
        };
        let table = [process(10, 20, "zsh"), server];
        let refused = provider_ancestor(10, &table).unwrap_err();
        assert!(refused.to_string().contains("--as"), "{refused:#}");
    }

    #[test]
    fn sender_selection_refuses_recycled_missing_or_ambiguous_provider_records() {
        let born = Utc::now();
        let mut agent = AgentRecord::new(
            AgentSpec {
                runtime: "claude-code".into(),
                ..Default::default()
            },
            false,
            born,
        );
        agent.pid = Some(20);
        agent.process_started_at = Some(born);
        agent.status = AgentStatus::Running;
        assert_eq!(
            select(
                std::slice::from_ref(&agent),
                20,
                born,
                "claude-code",
                |_| false
            )
            .unwrap(),
            agent.id.to_string()
        );
        assert!(
            select(
                std::slice::from_ref(&agent),
                20,
                born + chrono::Duration::seconds(1),
                "claude-code",
                |_| false
            )
            .is_err()
        );
        assert!(select(std::slice::from_ref(&agent), 20, born, "codex", |_| false).is_err());
        let mut duplicate = AgentRecord::new(agent.spec.clone(), false, born);
        duplicate.pid = agent.pid;
        duplicate.process_started_at = agent.process_started_at;
        duplicate.status = AgentStatus::Running;
        assert!(
            select(
                &[agent.clone(), duplicate.clone()],
                20,
                born,
                "claude-code",
                |_| false
            )
            .is_err()
        );
        // The same named session held twice is one caller, the record that
        // stays (the first registered); two sessions in one process are not.
        let named = |record: &AgentRecord, session: &str| {
            let mut record = record.clone();
            record
                .spec
                .labels
                .insert("session_id".into(), session.into());
            record
        };
        let first = named(&agent, "c960824c");
        let mut second = named(&duplicate, "c960824c");
        second.created_at = born + chrono::Duration::minutes(35);
        for order in [
            [first.clone(), second.clone()],
            [second.clone(), first.clone()],
        ] {
            assert_eq!(
                select(&order, 20, born, "claude-code", |_| false).unwrap(),
                first.id.to_string()
            );
        }
        let other = named(&duplicate, "another-session");
        assert!(select(&[first, other], 20, born, "claude-code", |_| false).is_err());
        agent.status = AgentStatus::Exited { code: Some(0) };
        assert!(select(&[agent], 20, born, "claude-code", |_| false).is_err());
        assert!(select(&[], 20, born, "claude-code", |_| false).is_err());
    }

    #[test]
    fn an_owned_provider_may_use_its_verified_controller_identity() {
        let born = Utc::now();
        let mut owner = AgentRecord::new(
            AgentSpec {
                runtime: "codex".into(),
                ..Default::default()
            },
            true,
            born,
        );
        owner.pid = Some(30);
        owner.process_started_at = Some(born);
        owner.status = AgentStatus::Running;
        assert!(select(std::slice::from_ref(&owner), 40, born, "codex", |_| false).is_err());
        assert_eq!(
            select(std::slice::from_ref(&owner), 40, born, "codex", |_| true).unwrap(),
            owner.id.to_string()
        );
    }
}
