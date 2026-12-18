//! One project for a review's Git, GitHub and daemon requests. A shell's
//! working directory is local to the CLI. An MCP service may serve several
//! sessions, none in the service's working directory.
use std::path::{Path, PathBuf};

use agentdocker_core::{
    AgentRecord, HUMAN, HUMAN_RUNTIME, ProjectId, ProjectRef, ProjectSource, Request, Response,
};
use agentdocker_host::project::discover;
use anyhow::{Context, Result, bail, ensure};

use crate::client::{Backend, into_result};
use crate::out::text::shown;

pub(crate) struct Target {
    pub dir: PathBuf,
    pub id: ProjectId,
    notice: Option<String>,
}

impl Target {
    /// Keep the two stdout lines a job reads in place.
    pub fn announce(&self) {
        if let Some(line) = &self.notice {
            eprintln!("{line}");
        }
    }

    /// An older daemon omits the project field. The request always sent
    /// the full, resolved ID, including for an empty list or a missing gate.
    pub fn answered(&self, project: Option<ProjectId>) -> Result<ProjectId> {
        let project = project.unwrap_or_else(|| self.id.clone());
        ensure!(
            project == self.id,
            "the daemon answered for another project"
        );
        Ok(project)
    }
}

async fn projects(backend: &impl Backend, selector: &str) -> Result<Vec<ProjectRef>> {
    let response = backend
        .call(Request::List {
            all: true,
            project: Some(selector.to_owned()),
            labels: Default::default(),
        })
        .await?;
    let Response::Agents { agents, .. } = into_result(response)? else {
        bail!("the daemon did not resolve project {}", shown(selector));
    };
    Ok(agents.into_iter().filter_map(|a| a.project).collect())
}

/// A daemon may remember a repository that used to be here. Conversely
/// an unregistered clone may belong to a known project. Ask the daemon
/// which ID the path resolves to, then verify the recorded fingerprint
/// still exists. Do not compute a new ID from today's HEAD.
async fn known_checkout(
    backend: &impl Backend,
    mut here: ProjectRef,
) -> Result<Option<ProjectRef>> {
    let records = projects(backend, &here.dir().to_string_lossy()).await?;
    let Some(record) = records.first() else {
        return Ok(None);
    };
    let matches = match record.fingerprint.as_deref() {
        Some(commit) => super::holds(here.dir(), Some(commit)),
        None => records.iter().any(|r| r.root == here.root),
    };
    if !matches {
        return Ok(None);
    }
    here.fingerprint = record.fingerprint.clone();
    Ok(Some(here))
}

/// Resolve a project prefix without guessing among clones. A history
/// listing by branch only needs the ID, so it works with a missing clone.
pub(super) async fn named(
    backend: &impl Backend,
    selector: &str,
    here: Option<ProjectRef>,
    needs_repo: bool,
) -> Result<ProjectRef> {
    let records = projects(backend, selector).await?;
    let first = records.first().context("no record names that project")?;
    if !needs_repo {
        return Ok(first.clone());
    }
    let id = first.id();
    if let Some(here) = here
        && let Some(known) = known_checkout(backend, here).await?
        && known.id() == id
    {
        return Ok(known);
    }
    let mut roots: Vec<_> = records
        .iter()
        .filter(|r| super::still_there(r))
        .map(|r| &r.root)
        .collect();
    roots.sort();
    roots.dedup();
    ensure!(
        roots.len() < 2,
        "project {id} has several repositories here. Pass one as --project or run this from one ({})",
        roots
            .iter()
            .map(|p| shown(&p.to_string_lossy()).into_owned())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let root = roots.pop().with_context(|| {
        format!("no record here gives project {id}'s repository as it is now. Pass the project's root as --project")
    })?;
    Ok(ProjectRef {
        root: root.clone(),
        worktree: None,
        ..first.clone()
    })
}

fn describe(asker: Option<&AgentRecord>) -> String {
    match asker {
        None => "the person".into(),
        Some(a) => {
            let own = a
                .project
                .as_ref()
                .map(|p| format!("{} ({})", shown(&p.name()), p.id().short()))
                .unwrap_or_else(|| "no project".into());
            format!("{} of {own}", shown(&a.spec.name))
        }
    }
}

pub(crate) enum Location<'a> {
    Cli(&'a Path),
    Session,
}

/// Use the session's physical checkout for MCP, including a linked
/// worktree. The registration already accounts for hosts that start the
/// server in their configuration directory.
pub(crate) async fn select(
    backend: &impl Backend,
    agent: &str,
    selector: Option<&str>,
    location: Location<'_>,
    needs_repo: bool,
) -> Result<Target> {
    let asker = if agent == HUMAN {
        None
    } else {
        let Response::Agent { agent } = into_result(
            backend
                .call(Request::Inspect {
                    agent: agent.to_owned(),
                })
                .await?,
        )?
        else {
            bail!("the daemon did not say who is asking");
        };
        (agent.spec.runtime != HUMAN_RUNTIME).then_some(agent)
    };
    let own = asker.as_ref().and_then(|a| a.project.as_ref());
    let base = match location {
        Location::Cli(dir) => Some(dir),
        Location::Session => own.map(ProjectRef::dir),
    };
    let here = base
        .map(discover)
        .filter(|p| p.source == ProjectSource::Git);
    let checkout_root = here.as_ref().map(|p| p.root.clone());
    let selected = match selector {
        Some(raw) if raw != "." && !raw.contains('/') => {
            named(backend, raw, here, needs_repo).await?
        }
        None if here.is_none() => {
            let project =
                own.context("outside a checkout, name a project with --project <id|path>")?;
            ensure!(
                !needs_repo || super::still_there(project),
                "the repository for {} is unavailable. Pass --project <path>",
                shown(&project.name())
            );
            ProjectRef {
                worktree: None,
                ..project.clone()
            }
        }
        _ => {
            let checkout = match selector {
                None | Some(".") => here.context(
                    "outside a checkout, pass --project <id|path> instead of --project .",
                )?,
                Some(path) => {
                    let dir = if Path::new(path).is_absolute() {
                        PathBuf::from(path)
                    } else {
                        base.context("name an absolute path with --project")?
                            .join(path)
                    };
                    ensure!(
                        dir.is_dir(),
                        "no such project directory {}",
                        shown(&dir.to_string_lossy())
                    );
                    discover(&dir)
                }
            };
            let root = checkout.dir().to_owned();
            let known = if let Some(own) = own.filter(|p| {
                p.root == checkout.root && super::holds(checkout.dir(), p.fingerprint.as_deref())
            }) {
                Some(ProjectRef {
                    fingerprint: own.fingerprint.clone(),
                    ..checkout
                })
            } else {
                known_checkout(backend, checkout).await?
            };
            known.filter(|p| !needs_repo || p.source == ProjectSource::Git).with_context(|| format!(
                "No known project for checkout {}. You are {}. Pass --project <known project id or root>.",
                shown(&root.to_string_lossy()), describe(asker.as_ref())))?
        }
    };
    let id = selected.id();
    let notice = asker
        .as_ref()
        .filter(|_| own.is_none_or(|p| p.id() != id))
        .map(|a| {
            let source = if checkout_root.as_ref() == Some(&selected.root) {
                "the project of this checkout"
            } else {
                "the selected project"
            };
            format!(
                "Answering for {} ({}), {source}; you are {}.",
                shown(&selected.name()),
                id.short(),
                describe(Some(a))
            )
        });
    Ok(Target {
        dir: selected.dir().to_owned(),
        id,
        notice,
    })
}

/// MCP sends literal commit IDs, never revision expressions. Keep the
/// identity from tagged_request, and resolve the checkout from that session.
pub(crate) async fn for_tool(
    backend: &impl Backend,
    agent: &str,
    request: &mut Request,
) -> Result<Target> {
    let (project, head, from) = match request {
        Request::CodeVerdict {
            project,
            head,
            from,
            ..
        } => (project, head, from.as_deref()),
        Request::ReviewGate { project, head, .. } => (project, head, None),
        _ => bail!("expected a review request"),
    };
    let selected = select(backend, agent, project.as_deref(), Location::Session, true).await?;
    for commit in std::iter::once(head.as_str()).chain(from) {
        ensure!(
            agentdocker_core::gate::full_commit(commit),
            "a review names a full commit id (40 or 64 lowercase hex digits)"
        );
        super::commit_in(&selected.dir, commit)?;
    }
    *project = Some(selected.id.to_string());
    Ok(selected)
}
