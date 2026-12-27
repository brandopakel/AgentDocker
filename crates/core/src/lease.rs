//! Leases: time-limited claims on shared resources.
//!
//! This is the primitive that prevents two agents from clobbering the same
//! file, branch, or task. A lease always has a TTL so a crashed agent can
//! never wedge the system; the daemon also releases every lease an agent
//! holds the moment it exits.

use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{AgentId, MessageId, ProjectId};

/// Something agents coordinate over. Keys are `kind:value`, for example
/// `path:/repo/src/main.rs`, `file:<project id>/src/main.rs`,
/// `branch:feature/login`, `task:ISSUE-42`.
///
/// `path` and `file` keys overlap hierarchically: a lease on a directory
/// covers every file and directory beneath it. A `file` key names a file by
/// project and project-relative path, so it is the same resource from a
/// linked worktree, a container mount, or another clone for logical analysis.
/// Daemon write claims resolve aliases into canonical physical `path` keys. All other kinds
/// only overlap when equal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceKey(String);

impl ResourceKey {
    pub fn new(key: impl Into<String>) -> Self {
        let mut key: String = key.into();
        let hierarchical = key.starts_with("path:") || key.starts_with("file:");
        if hierarchical && key.len() > "path:/".len() {
            while key.ends_with('/') {
                key.pop();
            }
        }
        Self(key)
    }

    /// A file or directory inside a project, by project-relative path; an
    /// empty path is the whole project.
    pub fn file(project: &ProjectId, relative: &Path) -> Self {
        let mut key = format!("file:{project}");
        for component in relative.components() {
            if let Component::Normal(name) = component {
                key.push('/');
                key.push_str(&name.to_string_lossy());
            }
        }
        Self::new(key)
    }

    /// Whether the kind nests: a key covers everything beneath its value.
    pub fn is_hierarchical(&self) -> bool {
        matches!(self.kind(), "path" | "file")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The part before the first `:`; `resource` when there is none.
    pub fn kind(&self) -> &str {
        self.0.split_once(':').map_or("resource", |(kind, _)| kind)
    }

    pub fn value(&self) -> &str {
        self.0.split_once(':').map_or(&self.0, |(_, value)| value)
    }

    pub fn overlaps(&self, other: &ResourceKey) -> bool {
        if self == other {
            return true;
        }
        if !self.is_hierarchical() || self.kind() != other.kind() {
            return false;
        }
        is_ancestor(self.value(), other.value()) || is_ancestor(other.value(), self.value())
    }
}

fn is_ancestor(parent: &str, child: &str) -> bool {
    let parent = parent.trim_end_matches('/');
    child.len() > parent.len()
        && child.starts_with(parent)
        && child.as_bytes()[parent.len()] == b'/'
}

impl fmt::Display for ResourceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    /// Nobody else may hold any lease on an overlapping resource.
    #[default]
    Exclusive,
    /// Others may also hold shared leases; blocks exclusive ones.
    Shared,
}

impl fmt::Display for LeaseMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exclusive => f.write_str("exclusive"),
            Self::Shared => f.write_str("shared"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseId(String);

impl LeaseId {
    pub fn generate() -> Self {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        Self(raw[..12].to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for LeaseId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl fmt::Display for LeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: LeaseId,
    pub resource: ResourceKey,
    pub holder: AgentId,
    pub mode: LeaseMode,
    pub acquired_at: DateTime<Utc>,
    /// When its current holder took it, when that is not `acquired_at`:
    /// the moment a handoff passed it on, which keeps `acquired_at`, so
    /// the recipient is never taken to have held it before it accepted.
    /// Absent from a lease its holder claimed, and from leases written
    /// before it was kept; [`Lease::held_since`] reads either as
    /// `acquired_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<DateTime<Utc>>,
    /// Last ledger sequence at acquisition; absent for legacy leases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_seq: Option<u64>,
    pub expires_at: DateTime<Utc>,
    /// Free text for humans and other agents: what the holder is doing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How much of a `quota:` resource this lease takes. Zero for every
    /// other kind, which is what makes a quota's arithmetic ignore them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub amount: u64,
    /// Taken by an adapter for the edit in hand, not asked for by the
    /// agent: released when the turn ends. Absent in stored leases from
    /// before this field, which were all deliberate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
    /// Who inside the holder's session owns it, where the session is
    /// several agents in one process: a Claude Code in-process teammate,
    /// by its id in the team. Part of the lease's ownership — another
    /// agent of the same session is blocked by it as another agent would
    /// be — and named in a refusal. Absent for a lease the session holds
    /// as itself (its lead), which is also how a lease stored before this
    /// field reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// How long a release request waits for the holder's answer before the
/// daemon drops it: a day, so a holder that never answers does not keep
/// the request on the books for ever.
pub const RELEASE_REQUEST_TTL_SECS: i64 = 24 * 60 * 60;

/// How long a reason or summary on a release request may be: enough to
/// say why, not a document.
pub const RELEASE_REQUEST_TEXT_CHARS: usize = 400;

/// An agent asking another to let go of a resource it holds.
///
/// The hooks adapters and the git pre-commit hook refuse an edit or a
/// commit over a path somebody else holds; this is how the refused agent
/// asks for the path instead of waiting the lease out. The daemon sends
/// the holder a `release_request` message, keeps the request as a
/// document until it is answered or [`RELEASE_REQUEST_TTL_SECS`] pass,
/// and on an accept releases the named leases on the holder's behalf,
/// journaled with the summary they give.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseRequest {
    /// The `release_request` message's id, which the answer names.
    pub message: MessageId,
    pub requester: AgentId,
    pub holder: AgentId,
    /// What was asked for, as the requester named it (canonical).
    pub resource: ResourceKey,
    /// The holder's leases overlapping it when the request was made.
    pub leases: Vec<LeaseId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Filled when the holder has answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<ReleaseAnswer>,
}

impl ReleaseRequest {
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.answer.is_none() && self.expires_at <= now
    }
}

/// The holder's answer to a [`ReleaseRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAnswer {
    pub accepted: bool,
    /// The summary that went to the journal on an accept; the reason on a
    /// decline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub at: DateTime<Utc>,
    /// The leases the daemon released on the holder's behalf: those of
    /// the request's that were still held when it was accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub released: Vec<LeaseId>,
}

impl LeaseTable {
    /// How much of a quota is currently spoken for, across every live
    /// holder of it.
    ///
    /// Exact rather than overlapping: a quota is a name and a number,
    /// not a path, so `quota:tokens` and `quota:tokens/backend` are two
    /// budgets rather than one containing the other.
    pub fn committed(&self, resource: &ResourceKey) -> u64 {
        self.all()
            .into_iter()
            .filter(|lease| lease.resource == *resource)
            .map(|lease| lease.amount)
            .sum()
    }
}

impl Lease {
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }

    /// When its current holder took it: at the claim, or when it was
    /// handed over to it.
    pub fn held_since(&self) -> DateTime<Utc> {
        self.held_since.unwrap_or(self.acquired_at)
    }

    /// Whether `holder`, acting as `actor` inside its session, owns this
    /// lease. A lease is owned by its holder and actor together; no actor
    /// is the session itself.
    pub fn is_owned_by(&self, holder: &AgentId, actor: Option<&str>) -> bool {
        self.holder == *holder && self.actor.as_deref() == actor
    }

    /// Would this lease stop `requester`, acting as `actor`, from taking
    /// `mode` on `resource`? The same owner never blocks itself; any other
    /// — another agent, or another agent inside the same session — is
    /// blocked as another agent would be, on the same resource or an
    /// overlapping one.
    fn blocks(
        &self,
        requester: &AgentId,
        actor: Option<&str>,
        mode: LeaseMode,
        resource: &ResourceKey,
    ) -> bool {
        !self.is_owned_by(requester, actor) && self.conflicts(mode, resource)
    }

    /// Whether this lease and a claim of `mode` on `resource` cannot both
    /// stand, whoever makes the claim: they overlap, and one of them is
    /// exclusive.
    fn conflicts(&self, mode: LeaseMode, resource: &ResourceKey) -> bool {
        self.resource.overlaps(resource)
            && (self.mode == LeaseMode::Exclusive || mode == LeaseMode::Exclusive)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LeaseError {
    #[error("{resource} is held by {}", describe_holders(held_by))]
    Conflict {
        resource: ResourceKey,
        held_by: Vec<Lease>,
    },
    #[error("lease {0} not found")]
    NotFound(LeaseId),
    #[error("lease {lease} belongs to {holder}, not {requester}")]
    NotHolder {
        lease: LeaseId,
        holder: AgentId,
        requester: AgentId,
    },
}

fn describe_holders(leases: &[Lease]) -> String {
    leases
        .iter()
        .map(|l| format!("{} ({} on {})", l.holder.short(), l.mode, l.resource))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Result of a successful claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claimed {
    New(Lease),
    /// The holder already had this exact lease; its expiry was extended.
    Renewed(Lease),
}

impl Claimed {
    pub fn lease(&self) -> &Lease {
        match self {
            Self::New(l) | Self::Renewed(l) => l,
        }
    }

    pub fn into_lease(self) -> Lease {
        match self {
            Self::New(l) | Self::Renewed(l) => l,
        }
    }
}

/// What a claim asks for: the lease to make, before the table says
/// whether it can.
#[derive(Clone, Debug)]
pub struct ClaimRequest {
    pub resource: ResourceKey,
    pub holder: AgentId,
    /// Who inside the holder's session claims it ([`Lease::actor`]): the
    /// lease is owned by the holder and actor together. None is the
    /// session itself.
    pub actor: Option<String>,
    pub mode: LeaseMode,
    pub ttl: Duration,
    pub note: Option<String>,
    /// An adapter's automatic lease, not one the agent asked for.
    pub automatic: bool,
    /// Only a new lease will do: nothing is renewed. While fewer than
    /// `max_holders` conflicting live leases stand on the resource (and no
    /// shared lease blocks an exclusive claim), a fresh claim grants a new
    /// lease with its own id, even when the holder already holds another
    /// slot; once all `max_holders` slots are held, every conflicting lease
    /// (the holder's own included) is in the way. At `max_holders == 1`,
    /// this keeps two workers of one agent from sharing one hold.
    pub fresh: bool,
    /// Maximum concurrent exclusive holders allowed on a non-hierarchical
    /// resource (`1` for ordinary exclusive locks; `> 1` for a multi-slot
    /// machine resource such as `task:local-cargo-campaign`). Values below
    /// `1` are treated as `1`.
    pub max_holders: usize,
}

#[derive(Clone, Debug, Default)]
pub struct LeaseTable {
    leases: HashMap<LeaseId, Lease>,
}

impl LeaseTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a lease, or learn who is in the way. Claiming a resource you
    /// already hold in the same mode renews it instead of failing, unless
    /// the claim asks for a fresh lease ([`ClaimRequest::fresh`]).
    pub fn claim(
        &mut self,
        resource: ResourceKey,
        holder: AgentId,
        mode: LeaseMode,
        ttl: Duration,
        note: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<Claimed, LeaseError> {
        self.claim_as(
            ClaimRequest {
                resource,
                holder,
                actor: None,
                mode,
                ttl,
                note,
                automatic: false,
                fresh: false,
                max_holders: 1,
            },
            now,
        )
    }

    /// [`Self::claim`], with the lease marked as an adapter's automatic one
    /// when the request says so.
    pub fn claim_as(
        &mut self,
        request: ClaimRequest,
        now: DateTime<Utc>,
    ) -> Result<Claimed, LeaseError> {
        let ClaimRequest {
            resource,
            holder,
            actor,
            mode,
            ttl,
            note,
            automatic,
            fresh,
            max_holders,
        } = request;
        self.expire(now);

        let slots = if !resource.is_hierarchical() && mode == LeaseMode::Exclusive {
            max_holders.max(1)
        } else {
            1
        };

        if fresh {
            // Every live lease in the way, the holder's own among them:
            // with `slots > 1`, a fresh claim never renews and takes a
            // separate lease while live leases are below `slots`.
            let mut held_by: Vec<Lease> = self
                .leases
                .values()
                .filter(|l| l.conflicts(mode, &resource))
                .cloned()
                .collect();
            let shared_blocker =
                mode == LeaseMode::Exclusive && held_by.iter().any(|l| l.mode == LeaseMode::Shared);
            if shared_blocker || held_by.len() >= slots {
                held_by.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
                return Err(LeaseError::Conflict { resource, held_by });
            }
        } else if let Some(existing) = self
            .leases
            .values_mut()
            .filter(|l| {
                l.is_owned_by(&holder, actor.as_deref()) && l.resource == resource && l.mode == mode
            })
            .min_by(|a, b| {
                a.acquired_at
                    .cmp(&b.acquired_at)
                    .then_with(|| a.id.as_str().cmp(b.id.as_str()))
            })
        {
            existing.expires_at = now + ttl;
            if note.is_some() {
                existing.note = note;
            }
            // A deliberate claim of what an adapter held automatically
            // makes it the agent's; an automatic re-claim never takes a
            // deliberate lease back from it.
            existing.automatic = existing.automatic && automatic;
            return Ok(Claimed::Renewed(existing.clone()));
        } else if slots > 1 {
            // Non-fresh claim on a slotted exclusive resource where this
            // owner does not already hold one: count every live lease on
            // the resource.
            let mut held_by: Vec<Lease> = self
                .leases
                .values()
                .filter(|l| l.conflicts(mode, &resource))
                .cloned()
                .collect();
            let shared_blocker = held_by.iter().any(|l| l.mode == LeaseMode::Shared);
            if shared_blocker || held_by.len() >= slots {
                held_by.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
                return Err(LeaseError::Conflict { resource, held_by });
            }
        } else {
            let held_by: Vec<Lease> = self
                .leases
                .values()
                .filter(|l| l.blocks(&holder, actor.as_deref(), mode, &resource))
                .cloned()
                .collect();
            if !held_by.is_empty() {
                return Err(LeaseError::Conflict { resource, held_by });
            }
        }

        let lease = Lease {
            id: LeaseId::generate(),
            resource,
            holder,
            mode,
            acquired_at: now,
            held_since: None,
            change_seq: None,
            expires_at: now + ttl,
            note,
            amount: 0,
            automatic,
            actor,
        };
        self.leases.insert(lease.id.clone(), lease.clone());
        Ok(Claimed::New(lease))
    }

    /// Put back a lease loaded from durable storage, without conflict
    /// checks: it was valid when it was saved. Expiry still applies.
    pub fn restore(&mut self, lease: Lease) {
        self.leases.insert(lease.id.clone(), lease);
    }

    pub fn renew(
        &mut self,
        id: &LeaseId,
        holder: &AgentId,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> Result<Lease, LeaseError> {
        self.expire(now);
        let lease = self.owned_mut(id, holder)?;
        lease.expires_at = now + ttl;
        Ok(lease.clone())
    }

    pub fn release(&mut self, id: &LeaseId, holder: &AgentId) -> Result<Lease, LeaseError> {
        self.owned_mut(id, holder)?;
        Ok(self.leases.remove(id).expect("checked above"))
    }

    /// Drop every lease held by `holder`; used when an agent exits.
    pub fn release_all(&mut self, holder: &AgentId) -> Vec<Lease> {
        self.release_held(holder, false)
    }

    /// Drop the holder's leases: every one, or with `only_automatic` just
    /// those an adapter took for an edit, leaving what the agent asked
    /// for — a worktree, a branch, a build campaign — in its hands.
    pub fn release_held(&mut self, holder: &AgentId, only_automatic: bool) -> Vec<Lease> {
        let ids: Vec<LeaseId> = self
            .leases
            .values()
            .filter(|l| l.holder == *holder && (!only_automatic || l.automatic))
            .map(|l| l.id.clone())
            .collect();
        ids.iter().filter_map(|id| self.leases.remove(id)).collect()
    }

    /// Move every live lease of `from` to `to` in one step: what a handoff
    /// does at acceptance. Returns the leases as they now are, oldest
    /// first. Nothing is checked for conflicts: one holder may hold
    /// overlapping leases. The receiver holds them as itself: an actor of
    /// the giver's session is nobody in the receiver's.
    pub fn transfer(&mut self, from: &AgentId, to: &AgentId, now: DateTime<Utc>) -> Vec<Lease> {
        self.expire(now);
        let mut moved: Vec<Lease> = self
            .leases
            .values_mut()
            .filter(|l| l.holder == *from)
            .map(|l| {
                l.holder = to.clone();
                l.actor = None;
                l.held_since = Some(now);
                l.clone()
            })
            .collect();
        moved.sort_by(|a, b| {
            a.acquired_at
                .cmp(&b.acquired_at)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        moved
    }

    /// Transfer only still-live leases explicitly offered in a handoff. Expiry
    /// remains the daemon's own event/persistence transition.
    pub fn transfer_selected(
        &mut self,
        from: &AgentId,
        to: &AgentId,
        ids: &std::collections::HashSet<LeaseId>,
        now: DateTime<Utc>,
    ) -> Vec<Lease> {
        let mut moved: Vec<_> = self
            .leases
            .values_mut()
            .filter(|lease| {
                lease.holder == *from && ids.contains(&lease.id) && !lease.is_expired(now)
            })
            .map(|lease| {
                lease.holder = to.clone();
                lease.actor = None;
                lease.held_since = Some(now);
                lease.clone()
            })
            .collect();
        moved.sort_by(|a, b| {
            a.acquired_at
                .cmp(&b.acquired_at)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        moved
    }

    /// Remove and return every lease whose TTL has passed.
    pub fn expire(&mut self, now: DateTime<Utc>) -> Vec<Lease> {
        let ids: Vec<LeaseId> = self
            .leases
            .values()
            .filter(|l| l.is_expired(now))
            .map(|l| l.id.clone())
            .collect();
        ids.iter().filter_map(|id| self.leases.remove(id)).collect()
    }

    pub fn get(&self, id: &LeaseId) -> Option<&Lease> {
        self.leases.get(id)
    }

    /// Every lease overlapping `resource`.
    pub fn holders_of(&self, resource: &ResourceKey) -> Vec<&Lease> {
        self.sorted(|l| l.resource.overlaps(resource))
    }

    pub fn by_holder(&self, holder: &AgentId) -> Vec<&Lease> {
        self.sorted(|l| l.holder == *holder)
    }

    pub fn all(&self) -> Vec<&Lease> {
        self.sorted(|_| true)
    }

    pub fn len(&self) -> usize {
        self.leases.len()
    }

    pub fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }

    fn sorted(&self, keep: impl Fn(&Lease) -> bool) -> Vec<&Lease> {
        let mut leases: Vec<&Lease> = self.leases.values().filter(|l| keep(l)).collect();
        leases.sort_by(|a, b| {
            a.acquired_at
                .cmp(&b.acquired_at)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        leases
    }

    fn owned_mut(&mut self, id: &LeaseId, holder: &AgentId) -> Result<&mut Lease, LeaseError> {
        let lease = self
            .leases
            .get_mut(id)
            .ok_or_else(|| LeaseError::NotFound(id.clone()))?;
        if lease.holder != *holder {
            return Err(LeaseError::NotHolder {
                lease: id.clone(),
                holder: lease.holder.clone(),
                requester: holder.clone(),
            });
        }
        Ok(lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an adapter took for an edit goes back at the turn's end; what
    /// the agent asked for stays until it says so. A deliberate claim of
    /// something held automatically makes it deliberate; an automatic
    /// re-claim never takes a deliberate lease back.
    #[test]
    fn a_turns_end_releases_only_the_automatic_leases() {
        let now = chrono::Utc::now();
        let mut table = LeaseTable::default();
        let me = AgentId::from("me");
        let ttl = Duration::seconds(300);
        for (resource, automatic) in [
            ("path:/repo/src/a.rs", true),
            ("path:/repo/src/b.rs", true),
            ("path:/tmp/worktree", false),
            ("branch:feature", false),
            ("task:local-cargo-campaign", false),
        ] {
            table
                .claim_as(
                    ClaimRequest {
                        actor: None,
                        resource: ResourceKey::new(resource),
                        holder: me.clone(),
                        mode: LeaseMode::Exclusive,
                        ttl,
                        note: None,
                        automatic,
                        fresh: false,
                        max_holders: 1,
                    },
                    now,
                )
                .unwrap();
        }
        let released = table.release_held(&me, true);
        let mut gone: Vec<String> = released.iter().map(|l| l.resource.to_string()).collect();
        gone.sort();
        assert_eq!(gone, ["path:/repo/src/a.rs", "path:/repo/src/b.rs"]);
        let mut kept: Vec<String> = table
            .by_holder(&me)
            .iter()
            .map(|l| l.resource.to_string())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                "branch:feature",
                "path:/tmp/worktree",
                "task:local-cargo-campaign"
            ]
        );
        // Deliberately claiming what was automatic makes it deliberate.
        table
            .claim_as(
                ClaimRequest {
                    actor: None,
                    resource: ResourceKey::new("path:/repo/src/c.rs"),
                    holder: me.clone(),
                    mode: LeaseMode::Exclusive,
                    ttl,
                    note: None,
                    automatic: true,
                    fresh: false,
                    max_holders: 1,
                },
                now,
            )
            .unwrap();
        table
            .claim_as(
                ClaimRequest {
                    actor: None,
                    resource: ResourceKey::new("path:/repo/src/c.rs"),
                    holder: me.clone(),
                    mode: LeaseMode::Exclusive,
                    ttl,
                    note: None,
                    automatic: false,
                    fresh: false,
                    max_holders: 1,
                },
                now,
            )
            .unwrap();
        // An automatic re-claim of a deliberate lease leaves it deliberate.
        table
            .claim_as(
                ClaimRequest {
                    actor: None,
                    resource: ResourceKey::new("branch:feature"),
                    holder: me.clone(),
                    mode: LeaseMode::Exclusive,
                    ttl,
                    note: None,
                    automatic: true,
                    fresh: false,
                    max_holders: 1,
                },
                now,
            )
            .unwrap();
        assert!(
            table.release_held(&me, true).is_empty(),
            "nothing automatic is left"
        );
        assert_eq!(
            table.release_all(&me).len(),
            4,
            "the session's end gives everything back"
        );
    }

    fn agent(name: &str) -> AgentId {
        AgentId::from(name)
    }

    fn key(s: &str) -> ResourceKey {
        ResourceKey::new(s)
    }

    /// A request expires only unanswered, and at its deadline, not before.
    #[test]
    fn a_release_request_expires_only_unanswered_and_at_its_deadline() {
        let now = Utc::now();
        let mut request = ReleaseRequest {
            message: MessageId::from("m1".to_owned()),
            requester: agent("a"),
            holder: agent("b"),
            resource: key("branch:main"),
            leases: Vec::new(),
            reason: None,
            at: now - Duration::hours(1),
            expires_at: now + Duration::seconds(1),
            answer: None,
        };
        assert!(!request.expired(now), "not yet due");
        request.expires_at = now;
        assert!(request.expired(now), "due at its deadline");
        request.expires_at = now - Duration::seconds(1);
        assert!(request.expired(now), "past due");
        request.answer = Some(ReleaseAnswer {
            accepted: false,
            text: None,
            at: now,
            released: Vec::new(),
        });
        assert!(!request.expired(now), "answered: nothing to drop");
    }

    #[test]
    fn selected_transfer_keeps_unoffered_and_expired_leases_for_their_own_transitions() {
        let now = Utc::now();
        let mut table = LeaseTable::default();
        let mut ids = Vec::new();
        for (resource, holder, seconds) in [
            ("task:offered", "a", 60),
            ("task:later", "a", 60),
            ("task:expired", "a", 1),
            ("task:peer", "c", 60),
        ] {
            ids.push(
                table
                    .claim(
                        key(resource),
                        agent(holder),
                        LeaseMode::Exclusive,
                        Duration::seconds(seconds),
                        None,
                        now,
                    )
                    .unwrap()
                    .into_lease()
                    .id,
            );
        }
        let selected = [ids[0].clone(), ids[2].clone(), ids[3].clone()]
            .into_iter()
            .collect();
        let moved = table.transfer_selected(
            &agent("a"),
            &agent("b"),
            &selected,
            now + Duration::seconds(5),
        );
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, ids[0]);
        assert_eq!(table.get(&ids[1]).unwrap().holder, agent("a"));
        assert_eq!(table.get(&ids[2]).unwrap().holder, agent("a"));
        assert_eq!(table.get(&ids[3]).unwrap().holder, agent("c"));
    }

    fn ttl() -> Duration {
        Duration::seconds(60)
    }

    #[test]
    fn resource_key_parts() {
        let k = key("path:/repo/src");
        assert_eq!(k.kind(), "path");
        assert_eq!(k.value(), "/repo/src");
        assert_eq!(key("ISSUE-1").kind(), "resource");
        assert_eq!(key("ISSUE-1").value(), "ISSUE-1");
        assert_eq!(key("path:/repo/src/").as_str(), "path:/repo/src");
        assert_eq!(key("path:/").as_str(), "path:/");
    }

    #[test]
    fn file_keys_overlap_within_a_project_only() {
        let alpha = ProjectId::from("aaaa");
        let beta = ProjectId::from("bbbb");
        let lib = ResourceKey::file(&alpha, Path::new("src/lib.rs"));
        assert_eq!(lib.as_str(), "file:aaaa/src/lib.rs");
        assert_eq!(lib.kind(), "file");
        assert!(lib.is_hierarchical());
        assert!(ResourceKey::file(&alpha, Path::new("src")).overlaps(&lib));
        assert!(ResourceKey::file(&alpha, Path::new("")).overlaps(&lib));
        assert_eq!(
            ResourceKey::file(&alpha, Path::new("")).as_str(),
            "file:aaaa"
        );
        assert!(!ResourceKey::file(&beta, Path::new("src/lib.rs")).overlaps(&lib));
        assert!(!ResourceKey::file(&alpha, Path::new("src/lib")).overlaps(&lib));
        assert!(
            !key("path:/repo/src/lib.rs").overlaps(&lib),
            "kinds never mix"
        );
        assert_eq!(
            ResourceKey::file(&alpha, Path::new("./src/../src/x/")).as_str(),
            "file:aaaa/src/src/x",
            "only normal components are kept; the daemon canonicalises first"
        );
        assert_eq!(key("file:aaaa/src/").as_str(), "file:aaaa/src");
    }

    #[test]
    fn path_keys_overlap_hierarchically() {
        assert!(key("path:/repo").overlaps(&key("path:/repo/src/main.rs")));
        assert!(key("path:/repo/src/main.rs").overlaps(&key("path:/repo")));
        assert!(key("path:/").overlaps(&key("path:/anything")));
        assert!(!key("path:/repo").overlaps(&key("path:/repository")));
        assert!(!key("path:/repo/a").overlaps(&key("path:/repo/b")));
        assert!(!key("branch:main").overlaps(&key("branch:main/x")));
        assert!(key("branch:main").overlaps(&key("branch:main")));
        assert!(!key("path:/repo").overlaps(&key("branch:/repo")));
    }

    #[test]
    fn exclusive_blocks_everyone_else() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim(
            key("task:1"),
            agent("a"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();

        let err = t
            .claim(
                key("task:1"),
                agent("b"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now,
            )
            .unwrap_err();
        assert!(matches!(err, LeaseError::Conflict { ref held_by, .. } if held_by.len() == 1));

        let err = t
            .claim(
                key("task:1"),
                agent("b"),
                LeaseMode::Shared,
                ttl(),
                None,
                now,
            )
            .unwrap_err();
        assert!(matches!(err, LeaseError::Conflict { .. }));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn shared_allows_shared_but_not_exclusive() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim(
            key("task:1"),
            agent("a"),
            LeaseMode::Shared,
            ttl(),
            None,
            now,
        )
        .unwrap();
        t.claim(
            key("task:1"),
            agent("b"),
            LeaseMode::Shared,
            ttl(),
            None,
            now,
        )
        .unwrap();
        assert_eq!(t.len(), 2);

        let err = t
            .claim(
                key("task:1"),
                agent("c"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now,
            )
            .unwrap_err();
        assert!(matches!(err, LeaseError::Conflict { ref held_by, .. } if held_by.len() == 2));
    }

    #[test]
    fn directory_lease_covers_files_within() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim(
            key("path:/repo/src"),
            agent("a"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        assert!(
            t.claim(
                key("path:/repo/src/lib.rs"),
                agent("b"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now
            )
            .is_err()
        );
        assert!(
            t.claim(
                key("path:/repo/docs"),
                agent("b"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now
            )
            .is_ok()
        );
        assert_eq!(t.holders_of(&key("path:/repo/src/lib.rs")).len(), 1);
        assert_eq!(t.holders_of(&key("path:/repo")).len(), 2);
    }

    #[test]
    fn reclaim_by_same_holder_renews() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let first = t
            .claim(
                key("task:1"),
                agent("a"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now,
            )
            .unwrap();
        let later = now + Duration::seconds(30);
        let second = t
            .claim(
                key("task:1"),
                agent("a"),
                LeaseMode::Exclusive,
                ttl(),
                Some("still on it".into()),
                later,
            )
            .unwrap();
        let Claimed::Renewed(renewed) = second else {
            panic!("expected renewal")
        };
        assert_eq!(renewed.id, first.lease().id);
        assert_eq!(renewed.expires_at, later + ttl());
        assert_eq!(renewed.note.as_deref(), Some("still on it"));
        assert_eq!(t.len(), 1);
    }

    /// A fresh claim does not count a lease its holder already has: it is
    /// refused as anybody else's claim would be, names that lease as the
    /// one in the way, and renews nothing. Two workers claiming as one
    /// agent are then never both told they hold the resource. Once it is
    /// released, a fresh claim takes it, as a new lease.
    #[test]
    fn a_fresh_claim_is_not_answered_with_a_lease_the_holder_already_has() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let fresh = |note: &str| ClaimRequest {
            actor: None,
            resource: key("task:slot"),
            holder: agent("a"),
            mode: LeaseMode::Exclusive,
            ttl: ttl(),
            note: Some(note.to_owned()),
            automatic: false,
            fresh: true,
            max_holders: 1,
        };
        let Claimed::New(first) = t.claim_as(fresh("first worker"), now).unwrap() else {
            panic!("nothing held it")
        };
        let later = now + Duration::seconds(30);
        let Err(LeaseError::Conflict { held_by, .. }) = t.claim_as(fresh("second worker"), later)
        else {
            panic!("the holder's own lease is in the way")
        };
        assert_eq!(held_by, std::slice::from_ref(&first));
        let kept = t.get(&first.id).unwrap();
        assert_eq!(kept.expires_at, now + ttl(), "not renewed");
        assert_eq!(kept.note.as_deref(), Some("first worker"), "nor renamed");
        assert_eq!(t.len(), 1);
        // Somebody else's fresh claim is the ordinary conflict.
        let other = ClaimRequest {
            actor: None,
            holder: agent("b"),
            ..fresh("another agent")
        };
        assert!(matches!(
            t.claim_as(other, later),
            Err(LeaseError::Conflict { .. })
        ));
        t.release(&first.id, &agent("a")).unwrap();
        let Claimed::New(second) = t.claim_as(fresh("second worker"), later).unwrap() else {
            panic!("free again")
        };
        assert_ne!(second.id, first.id);
    }

    /// A fresh claim is stopped by any lease of its holder that would stop
    /// another agent: one over or under the resource, and one in the other
    /// mode. Two shared holds do not conflict, for one holder as for two.
    #[test]
    fn a_fresh_claim_meets_its_holders_overlapping_leases_and_other_modes() {
        let now = Utc::now();
        let ask = |resource: &str, mode: LeaseMode, fresh: bool| ClaimRequest {
            actor: None,
            resource: key(resource),
            holder: agent("a"),
            mode,
            ttl: ttl(),
            note: None,
            automatic: false,
            fresh,
            max_holders: 1,
        };
        let refused = |held: (&str, LeaseMode), wanted: (&str, LeaseMode)| {
            let mut t = LeaseTable::new();
            let first = t.claim_as(ask(held.0, held.1, true), now).unwrap();
            let answer = t.claim_as(ask(wanted.0, wanted.1, true), now);
            assert_eq!(t.len(), usize::from(answer.is_ok()) + 1);
            match answer {
                Err(LeaseError::Conflict { held_by, .. }) => {
                    assert_eq!(held_by, std::slice::from_ref(first.lease()));
                    true
                }
                Ok(Claimed::New(_)) => false,
                other => panic!("{other:?}"),
            }
        };
        use LeaseMode::{Exclusive, Shared};
        // Under and over an exclusive hold.
        assert!(refused(
            ("path:/repo/src", Exclusive),
            ("path:/repo/src/main.rs", Exclusive)
        ));
        assert!(refused(
            ("path:/repo/src/main.rs", Exclusive),
            ("path:/repo/src", Exclusive)
        ));
        // The other mode on the same resource, either way round.
        assert!(refused(("task:slot", Exclusive), ("task:slot", Shared)));
        assert!(refused(("task:slot", Shared), ("task:slot", Exclusive)));
        // Shared beside shared stands, as it does for two agents.
        assert!(!refused(("task:slot", Shared), ("task:slot", Shared)));
        // Something else entirely is free.
        assert!(!refused(
            ("task:slot", Exclusive),
            ("task:other", Exclusive)
        ));
        // A plain claim is unchanged: the holder's own leases do not stop it.
        let mut t = LeaseTable::new();
        t.claim_as(ask("path:/repo/src", Exclusive, false), now)
            .unwrap();
        assert!(matches!(
            t.claim_as(ask("path:/repo/src/main.rs", Exclusive, false), now),
            Ok(Claimed::New(_))
        ));
    }

    #[test]
    fn slotted_claims_grant_up_to_max_holders_and_keep_fresh_holds_separate() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let req = |who: &str, fresh: bool, max_holders: usize| ClaimRequest {
            actor: None,
            resource: key("task:local-cargo-campaign"),
            holder: agent(who),
            mode: LeaseMode::Exclusive,
            ttl: ttl(),
            note: None,
            automatic: false,
            fresh,
            max_holders,
        };

        // Two fresh claims by the same agent take two separate leases when N = 2.
        let Claimed::New(a1) = t.claim_as(req("a", true, 2), now).unwrap() else {
            panic!("slot 1")
        };
        let Claimed::New(a2) = t
            .claim_as(req("a", true, 2), now + Duration::seconds(1))
            .unwrap()
        else {
            panic!("slot 2")
        };
        assert_ne!(a1.id, a2.id);
        assert_eq!(t.len(), 2);

        // At capacity (2/2), another fresh claim by `a` or `b` conflicts naming both holds.
        let Err(LeaseError::Conflict { held_by, .. }) = t.claim_as(req("a", true, 2), now) else {
            panic!("full for a")
        };
        assert_eq!(held_by.len(), 2);
        let Err(LeaseError::Conflict { held_by, .. }) = t.claim_as(req("b", true, 2), now) else {
            panic!("full for b")
        };
        assert_eq!(held_by.len(), 2);

        // Plain claim renews the oldest own lease deterministically without taking a third slot.
        let Claimed::Renewed(renewed) = t
            .claim_as(req("a", false, 2), now + Duration::seconds(5))
            .unwrap()
        else {
            panic!("plain claim renews")
        };
        assert_eq!(renewed.id, a1.id);
        assert_eq!(t.len(), 2);

        // Releasing one leaves the other intact, and `b` can take the freed slot.
        t.release(&a1.id, &agent("a")).unwrap();
        assert!(t.get(&a2.id).is_some());
        let Claimed::New(b1) = t.claim_as(req("b", true, 2), now).unwrap() else {
            panic!("b takes freed slot")
        };
        assert_eq!(t.len(), 2);

        // Lowering max_holders to 1 while 2 are live leaves live holds alone and blocks new claims
        // until live count drops below 1.
        assert!(matches!(
            t.claim_as(req("c", true, 1), now),
            Err(LeaseError::Conflict { held_by, .. }) if held_by.len() == 2
        ));
        t.release(&a2.id, &agent("a")).unwrap();
        assert!(matches!(
            t.claim_as(req("c", true, 1), now),
            Err(LeaseError::Conflict { held_by, .. }) if held_by.len() == 1
        ));
        t.release(&b1.id, &agent("b")).unwrap();
        assert!(matches!(
            t.claim_as(req("c", true, 1), now),
            Ok(Claimed::New(_))
        ));
    }

    #[test]
    fn leases_expire() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim(
            key("task:1"),
            agent("a"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        assert!(t.expire(now + Duration::seconds(59)).is_empty());
        let expired = t.expire(now + Duration::seconds(60));
        assert_eq!(expired.len(), 1);
        assert!(t.is_empty());

        t.claim(
            key("task:1"),
            agent("a"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        // A conflicting claim after expiry succeeds because claim() expires first.
        assert!(
            t.claim(
                key("task:1"),
                agent("b"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now + Duration::seconds(61)
            )
            .is_ok()
        );
    }

    #[test]
    fn only_the_holder_can_release_or_renew() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let lease = t
            .claim(
                key("task:1"),
                agent("a"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now,
            )
            .unwrap()
            .into_lease();
        assert!(matches!(
            t.release(&lease.id, &agent("b")),
            Err(LeaseError::NotHolder { .. })
        ));
        assert!(matches!(
            t.renew(&lease.id, &agent("b"), ttl(), now),
            Err(LeaseError::NotHolder { .. })
        ));
        let renewed = t
            .renew(&lease.id, &agent("a"), ttl(), now + Duration::seconds(10))
            .unwrap();
        assert_eq!(renewed.expires_at, now + Duration::seconds(70));
        t.release(&lease.id, &agent("a")).unwrap();
        assert!(matches!(
            t.release(&lease.id, &agent("a")),
            Err(LeaseError::NotFound(_))
        ));
    }

    #[test]
    fn restored_leases_behave_like_claimed_ones() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.restore(Lease {
            id: LeaseId::from("saved"),
            resource: key("task:1"),
            holder: agent("a"),
            mode: LeaseMode::Exclusive,
            acquired_at: now,
            held_since: None,
            change_seq: None,
            expires_at: now + ttl(),
            note: None,
            amount: 0,
            automatic: false,
            actor: None,
        });
        assert!(
            t.claim(
                key("task:1"),
                agent("b"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now
            )
            .is_err()
        );
        assert_eq!(t.expire(now + ttl()).len(), 1);
    }

    #[test]
    fn release_all_on_exit() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim(
            key("task:1"),
            agent("a"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        t.claim(
            key("task:2"),
            agent("a"),
            LeaseMode::Shared,
            ttl(),
            None,
            now,
        )
        .unwrap();
        t.claim(
            key("task:3"),
            agent("b"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        assert_eq!(t.release_all(&agent("a")).len(), 2);
        assert_eq!(t.by_holder(&agent("a")).len(), 0);
        assert_eq!(t.all().len(), 1);
    }

    /// A lease is owned by its holder and actor together: two agents of
    /// one session (a lead and its in-process teammates) are refused by
    /// each other's leases on the same resource or an overlapping one, as
    /// two agents would be; the same pair renews; shared leases share; and
    /// a lease stored before actors reads as its holder's own.
    #[test]
    fn a_lease_is_owned_by_its_holder_and_actor_together() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let lead = agent("lead");
        let claim = |t: &mut LeaseTable, actor: Option<&str>, resource: &str, mode| {
            t.claim_as(
                ClaimRequest {
                    resource: key(resource),
                    holder: lead.clone(),
                    actor: actor.map(str::to_owned),
                    mode,
                    ttl: ttl(),
                    note: None,
                    automatic: true,
                    fresh: false,
                    max_holders: 1,
                },
                now,
            )
        };
        let picker = Some("picker@vineyard");
        let packer = Some("packer@vineyard");
        let first = claim(&mut t, picker, "path:/r/src/lib.rs", LeaseMode::Exclusive)
            .unwrap()
            .into_lease();
        assert_eq!(first.actor.as_deref(), picker);
        // Another teammate of the same session, on the same path and on an
        // overlapping one: refused, naming the owner's lease.
        for resource in ["path:/r/src/lib.rs", "path:/r/src", "path:/r"] {
            match claim(&mut t, packer, resource, LeaseMode::Exclusive) {
                Err(LeaseError::Conflict { held_by, .. }) => {
                    assert_eq!(held_by.len(), 1, "{resource}");
                    assert_eq!(held_by[0].id, first.id);
                    assert_eq!(held_by[0].actor.as_deref(), picker);
                }
                other => panic!("{resource}: {other:?}"),
            }
        }
        // The lead itself is another owner too, either way round.
        assert!(matches!(
            claim(&mut t, None, "path:/r/src/lib.rs", LeaseMode::Exclusive),
            Err(LeaseError::Conflict { .. })
        ));
        let lead_own = claim(&mut t, None, "path:/r/docs", LeaseMode::Exclusive)
            .unwrap()
            .into_lease();
        assert!(matches!(
            claim(
                &mut t,
                picker,
                "path:/r/docs/guide.md",
                LeaseMode::Exclusive
            ),
            Err(LeaseError::Conflict { .. })
        ));
        // The same pair renews, keeping the lease and its owner.
        match claim(&mut t, picker, "path:/r/src/lib.rs", LeaseMode::Exclusive) {
            Ok(Claimed::Renewed(lease)) => {
                assert_eq!(lease.id, first.id);
                assert_eq!(lease.actor.as_deref(), picker);
            }
            other => panic!("{other:?}"),
        }
        match claim(&mut t, None, "path:/r/docs", LeaseMode::Exclusive) {
            Ok(Claimed::Renewed(lease)) => assert_eq!(lease.id, lead_own.id),
            other => panic!("{other:?}"),
        }
        // Shared leases of two owners share.
        assert!(claim(&mut t, picker, "task:review", LeaseMode::Shared).is_ok());
        assert!(matches!(
            claim(&mut t, packer, "task:review", LeaseMode::Shared),
            Ok(Claimed::New(_))
        ));
        assert!(matches!(
            claim(&mut t, None, "task:review", LeaseMode::Exclusive),
            Err(LeaseError::Conflict { .. })
        ));
        // Another holder is refused by an actor's lease as by any.
        assert!(matches!(
            t.claim(
                key("path:/r/src/lib.rs"),
                agent("codex"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now
            ),
            Err(LeaseError::Conflict { .. })
        ));
        // A lease stored before actors is its holder's own.
        let mut stored = serde_json::to_value(&lead_own).unwrap();
        stored.as_object_mut().unwrap().remove("actor");
        let read: Lease = serde_json::from_value(stored).unwrap();
        assert_eq!(read.actor, None);
        assert!(read.is_owned_by(&lead, None));
        assert!(!read.is_owned_by(&lead, picker));
        assert!(
            serde_json::to_value(&lead_own)
                .unwrap()
                .get("actor")
                .is_none(),
            "an absent actor is written as absent"
        );
    }

    /// A handoff gives the receiver the leases as its own.
    #[test]
    fn a_handoff_gives_the_receiver_its_givers_leases_as_its_own() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        t.claim_as(
            ClaimRequest {
                resource: key("path:/r/a"),
                holder: agent("lead"),
                actor: Some("picker@vineyard".into()),
                mode: LeaseMode::Exclusive,
                ttl: ttl(),
                note: None,
                automatic: true,
                fresh: false,
                max_holders: 1,
            },
            now,
        )
        .unwrap();
        let moved = t.transfer(&agent("lead"), &agent("next"), now);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].actor, None);
        assert!(matches!(
            t.claim(
                key("path:/r/a"),
                agent("next"),
                LeaseMode::Exclusive,
                ttl(),
                None,
                now
            ),
            Ok(Claimed::Renewed(_))
        ));
    }

    #[test]
    fn transfer_moves_live_leases_to_the_new_holder() {
        let mut t = LeaseTable::new();
        let now = Utc::now();
        let kept = t
            .claim(
                key("path:/r/a"),
                agent("a"),
                LeaseMode::Exclusive,
                ttl(),
                Some("x".into()),
                now,
            )
            .unwrap()
            .into_lease();
        t.claim(
            key("task:2"),
            agent("a"),
            LeaseMode::Shared,
            Duration::seconds(1),
            None,
            now,
        )
        .unwrap();
        t.claim(
            key("task:3"),
            agent("c"),
            LeaseMode::Exclusive,
            ttl(),
            None,
            now,
        )
        .unwrap();
        let later = now + Duration::seconds(5);
        let moved = t.transfer(&agent("a"), &agent("b"), later);
        assert_eq!(moved.len(), 1, "the expired one is gone, not moved");
        assert_eq!(moved[0].id, kept.id);
        assert_eq!(moved[0].holder, agent("b"));
        assert_eq!(
            moved[0].note.as_deref(),
            Some("x"),
            "everything but the holder and its start survives"
        );
        assert_eq!(moved[0].acquired_at, kept.acquired_at);
        assert_eq!(
            kept.held_since(),
            kept.acquired_at,
            "a claim holds from its acquisition"
        );
        assert_eq!(
            moved[0].held_since(),
            later,
            "the recipient holds it from the hand-over"
        );
        let selected = t.transfer_selected(
            &agent("b"),
            &agent("a"),
            &[kept.id.clone()].into_iter().collect(),
            later + Duration::seconds(1),
        );
        assert_eq!(selected[0].held_since(), later + Duration::seconds(1));
        assert_eq!(selected[0].acquired_at, kept.acquired_at);
        let back = t.transfer(&agent("a"), &agent("b"), later);
        assert_eq!(back.len(), 1);
        assert!(t.by_holder(&agent("a")).is_empty());
        assert_eq!(t.by_holder(&agent("b")).len(), 1);
        assert_eq!(t.by_holder(&agent("c")).len(), 1);
        // Absent from the stored form until a hand-over sets it.
        let stored = serde_json::to_value(&kept).unwrap();
        assert!(stored.get("held_since").is_none());
        let read: Lease = serde_json::from_value(stored).unwrap();
        assert_eq!(read.held_since(), kept.acquired_at);
        assert!(
            t.release(&kept.id, &agent("a")).is_err(),
            "the old holder no longer may"
        );
        assert!(t.release(&kept.id, &agent("b")).is_ok());
        assert!(t.transfer(&agent("nobody"), &agent("b"), later).is_empty());
    }
}
