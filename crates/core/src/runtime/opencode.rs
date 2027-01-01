//! OpenCode's server is shared by many conversations. A contact belongs
//! to a single session and process generation. An MCP call proves nothing
//! about the availability of a server hook.
use super::{Capability, RuntimeInfo, Wiring};
use crate::{AdapterKind, AgentRecord};
use chrono::{DateTime, Utc};
use serde::Deserialize;

pub const TESTED: &str = "2.7.0";
pub const MISSING: &str = "opencode_missing";

fn numeric(version: &str) -> Option<[u32; 3]> {
    let mut fields = version.split('.');
    let parts = [
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    fields.next().is_none().then_some(parts)
}

fn version_text(version: Option<&str>) -> Option<&str> {
    let raw = version?.trim();
    let raw = raw.strip_prefix("opencode ").unwrap_or(raw);
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    (raw.len() <= 32 && numeric(raw).is_some()).then_some(raw)
}

pub fn other_major(version: Option<&str>) -> bool {
    version_text(version).is_some_and(|s| !s.starts_with("2."))
}

pub fn version_note(version: Option<&str>) -> Option<String> {
    let Some(found) = version_text(version) else {
        return Some(format!(
            "OpenCode version unknown. AgentDocker tested {TESTED}."
        ));
    };
    let reason = match numeric(found).cmp(&numeric(TESTED)) {
        std::cmp::Ordering::Less => "older",
        std::cmp::Ordering::Greater => "newer",
        std::cmp::Ordering::Equal => return None,
    };
    Some(format!(
        "OpenCode {found} is {reason} than tested. AgentDocker tested {TESTED}."
    ))
}

/// Only known names from the plug-in make it into a status line. Treat all
/// other reports, including overlong ones, as one unknown surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Surface {
    #[serde(rename = "prompt")]
    Prompt,
    #[serde(rename = "context")]
    Context,
    #[serde(rename = "execute.before")]
    Before,
    #[serde(rename = "execute.after")]
    After,
    #[serde(rename = "event.subscribe")]
    Events,
    #[serde(other)]
    Unknown,
}

impl Surface {
    fn name(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Context => "context",
            Self::Before => "execute.before",
            Self::After => "execute.after",
            Self::Events => "event.subscribe",
            Self::Unknown => "unknown",
        }
    }
}

pub fn label(missing: &[Surface]) -> String {
    if missing.len() > 5 {
        return "unknown".to_owned();
    }
    missing
        .iter()
        .map(|item| item.name())
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Gap {
    NoHooks,
    Missing(Vec<Surface>),
}

pub fn gap(agent: &AgentRecord, now: DateTime<Utc>) -> Option<Gap> {
    if agent.spec.runtime != "opencode" || !agent.status.is_live() {
        return None;
    }
    if let Some(names) = agent.spec.labels.get(MISSING).filter(|s| !s.is_empty()) {
        let missing = if names.len() > 80 || names.split(',').count() > 5 {
            vec![Surface::Unknown]
        } else {
            names
                .split(',')
                .map(|name| {
                    Surface::deserialize(
                        serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name),
                    )
                    .unwrap_or(Surface::Unknown)
                })
                .collect()
        };
        return Some(Gap::Missing(missing));
    }
    let born = agent.process_started_at?;
    let contact = agent
        .adapter_contacts
        .get(&AdapterKind::Hooks)
        .is_some_and(|c| c.process_started_at == born);
    let registered = agent.started_at.unwrap_or(agent.created_at).max(born);
    (!contact && now - registered >= crate::input::FIRST_CONTACT_GRACE).then_some(Gap::NoHooks)
}

impl Gap {
    pub fn apply(&self, runtime: &mut RuntimeInfo) {
        let lacks = |feature| match self {
            Self::NoHooks => true,
            Self::Missing(s) => s.contains(&feature) || s.contains(&Surface::Unknown),
        };
        for (cap, missing) in [
            (Capability::ModelReport, lacks(Surface::Events)),
            (Capability::EditLeases, lacks(Surface::Before)),
        ] {
            if missing && !runtime.missing_capabilities.contains(&cap) {
                runtime.missing_capabilities.push(cap);
            }
        }
    }

    pub fn words(&self, runtime: Option<&RuntimeInfo>) -> String {
        let reason = match self {
            Self::NoHooks => "OpenCode has not reported its hooks. Edits are not checked and messages stay queued.".to_owned(),
            Self::Missing(missing) => {
                let effects = [
                    (Surface::Before, "Edits are not checked"),
                    (Surface::After, "Completed file operations are not recorded"),
                    (Surface::Events, "This session's model is not reported, and its automatic holds on files last until they expire instead of ending with its turn"),
                    (Surface::Prompt, "Prompts are not reported"),
                    (Surface::Context, "Session context is not supplied"),
                    (Surface::Unknown, "Edit checks and model reports are unverified"),
                ];
                effects.into_iter()
                    .filter(|(surface, _)| missing.contains(surface))
                    .map(|(surface, effect)| format!("{effect}: this OpenCode lacks something AgentDocker's plug-in needs ({}).", surface.name()))
                    .collect::<Vec<_>>().join(" ")
            }
        };
        let fix = if matches!(self, Self::NoHooks)
            && runtime
                .is_none_or(|r| r.hooks != Wiring::Wired && !other_major(r.version.as_deref()))
        {
            "Run agentdocker setup opencode, then restart OpenCode so it loads AgentDocker's plug-in.".to_owned()
        } else if matches!(self, Self::NoHooks)
            && runtime.is_some_and(|r| {
                numeric(TESTED) < version_text(r.version.as_deref()).and_then(numeric)
            })
        {
            "This OpenCode is newer than AgentDocker's plug-in was tested with. `agentdocker runtimes` names the tested version. Update AgentDocker when a newer one is out.".to_owned()
        } else if matches!(self, Self::NoHooks)
            && runtime
                .is_some_and(|r| r.hooks == Wiring::Wired && !other_major(r.version.as_deref()))
        {
            "Restart OpenCode so it loads AgentDocker's plug-in. If OpenCode still hasn't reported its hooks, run `agentdocker setup opencode`.".to_owned()
        } else {
            format!("Update AgentDocker if a newer one is out, or use OpenCode {TESTED}.")
        };
        format!("{reason} {fix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AdapterContact, AgentSpec, AgentStatus};

    #[test]
    fn opencode_versions_are_not_an_exact_release_gate() {
        assert_eq!(version_note(Some("opencode v2.7.0")), None);
        for (version, expected) in [
            ("1.1.0", "older"),
            ("2.6.9", "older"),
            ("2.10.0", "newer"),
            ("3.0.0", "newer"),
        ] {
            let note = version_note(Some(version)).unwrap();
            assert!(note.contains(expected) && note.contains(TESTED));
            assert_eq!(other_major(Some(version)), !version.starts_with("2."));
        }
        assert_eq!(version_note(Some("untrusted\ntext")), version_note(None));
    }

    #[test]
    fn opencode_wired_without_contact_suggests_restart_before_setup() {
        for version in [Some(TESTED), Some("2.6.0"), None] {
            let installed = RuntimeInfo {
                hooks: Wiring::Wired,
                version: version.map(str::to_owned),
                ..Default::default()
            };
            let words = Gap::NoHooks.words(Some(&installed));
            let (before, after) = words.split_once("Restart OpenCode").unwrap();
            assert!(!before.contains("setup"), "{words}");
            assert!(after.contains("agentdocker setup opencode"), "{words}");
            assert!(!words.contains("Update AgentDocker"), "{words}");
        }
        let events = Gap::Missing(vec![Surface::Events]).words(None);
        assert!(events.contains("automatic holds on files last until they expire"));
    }

    #[test]
    fn opencode_hook_evidence_is_generation_bound_and_missing_surfaces_are_independent() {
        let now = Utc::now();
        let born = now - crate::input::FIRST_CONTACT_GRACE;
        let mut a = AgentRecord::new(
            AgentSpec {
                runtime: "opencode".into(),
                ..Default::default()
            },
            false,
            born,
        );
        a.started_at = Some(born);
        a.process_started_at = Some(born);
        a.status = AgentStatus::Running;
        a.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: born,
                observed_at: now,
            },
        );
        a.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: born - chrono::Duration::minutes(1),
                observed_at: now,
            },
        );
        assert!(gap(&a, born).is_none());
        let absent = gap(&a, now).unwrap();
        assert_eq!(absent, Gap::NoHooks);
        assert!(absent.words(None).contains("setup opencode"));
        let installed = RuntimeInfo {
            hooks: Wiring::Wired,
            version: Some("2.9.0".into()),
            ..Default::default()
        };
        assert!(
            absent
                .words(Some(&installed))
                .contains("Update AgentDocker")
        );
        a.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: born,
                observed_at: now,
            },
        );
        assert!(gap(&a, now).is_none());
        for (name, cap) in [
            ("execute.before", Capability::EditLeases),
            ("event.subscribe", Capability::ModelReport),
        ] {
            a.spec.labels.insert(MISSING.into(), name.into());
            let issue = gap(&a, now).unwrap();
            let mut runtime = RuntimeInfo::default();
            issue.apply(&mut runtime);
            assert_eq!(runtime.missing_capabilities, vec![cap]);
            assert!(issue.words(None).contains(name));
            assert!(!issue.words(None).contains("setup opencode"));
        }
        for raw in [
            "not-a-hook\nsecret".to_owned(),
            "secret".repeat(80),
            "secret,".repeat(8),
        ] {
            a.spec.labels.insert(MISSING.into(), raw);
            let words = gap(&a, now).unwrap().words(None);
            assert!(words.contains("unknown"));
            assert!(!words.contains("secret"));
        }
    }
}
