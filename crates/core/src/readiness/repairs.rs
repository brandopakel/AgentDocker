//! Live repairs use a reference to the session, not its display label.
//! Conversation ids inside a launch command always stay whole.
use super::{AgentRecord, Fix, State};
use crate::identity::{plain_session_id, resumes_from_a_terminal};

/// Mirror Registry::resolve for a candidate live name or id prefix. Exact
/// ids outrank names. Even a finished record's name outranks a prefix.
pub(super) fn shadowed<'a>(
    agent: &AgentRecord,
    word: &str,
    records: impl Iterator<Item = &'a AgentRecord>,
) -> bool {
    let name = agent.spec.name == word;
    records.filter(|a| a.id != agent.id).any(|other| {
        other.id.as_str() == word
            || (other.spec.name == word && (!name || other.status.is_live()))
            || (!name && other.id.as_str().starts_with(word))
    })
}

pub(super) fn live_target<'a>(
    agent: &'a AgentRecord,
    shadowed: &dyn Fn(&str) -> bool,
) -> Option<&'a str> {
    let name = agent.spec.name.as_str();
    if plain_session_id(name) && !shadowed(name) {
        return Some(name);
    }
    let id = agent.id.as_str();
    if !plain_session_id(id) {
        return None;
    }
    // Only the complete id is guaranteed to win against names.
    Some(
        (agent.id.short().len()..id.len())
            .map(|n| &id[..n])
            .find(|word| !shadowed(word))
            .unwrap_or(id),
    )
}

fn owns_pty(agent: &AgentRecord) -> bool {
    agent
        .pty_channel
        .as_ref()
        .is_some_and(|p| p.for_generation(agent.process_started_at))
}

pub(super) fn live_channel(agent: &AgentRecord) -> Option<Fix> {
    if owns_pty(agent) {
        return None;
    }
    let command = crate::send_readiness::antigravity_resume_command(agent, cfg!(windows))?;
    resumes_from_a_terminal(agent).then(|| Fix::StartLiveChannel {
        command,
        standby_bound_secs: agent
            .standby
            .as_ref()
            .map(|s| s.bound_secs)
            .filter(|&n| n > 0),
    })
}

pub(super) fn valid_standby_command(command: &str) -> bool {
    command
        .strip_prefix("agentdocker standby ")
        .and_then(|s| s.strip_suffix(" 8h"))
        .is_some_and(plain_session_id)
}

/// Contact with MCP alone cannot prove the turn-end hook can listen.
/// An existing bound, even an explicit zero (off), is a choice to keep.
pub(super) fn can_offer_standby(agent: &AgentRecord, state: State, supported: bool) -> bool {
    supported
        && state == State::WaitsForPrompt
        && crate::runtime::spec(&agent.spec.runtime).is_some_and(|s| s.standby && s.hooks)
        && crate::identity::resumable(agent)
        && !owns_pty(agent)
        && agent.standby.is_none()
        && agent
            .adapter_contacts
            .get(&crate::AdapterKind::Hooks)
            .is_some_and(|hook| Some(hook.process_started_at) == agent.process_started_at)
}
