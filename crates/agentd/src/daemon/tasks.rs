//! The board of work: cards in lanes, pulled by agents one at a time.
//! The rules are core's (`agentdocker_core::task` and `board`); the
//! daemon's part is to hold every card under its one mutex — which is
//! what makes a pull atomic — to keep cards, boards, comments and each
//! card's history as documents, and to say what changed.
use super::*;
use agentdocker_core::board::{self, Board, Lane, rank};
use agentdocker_core::hold::{Claim, Evidence, Hold, Presence, Step};
use agentdocker_core::protocol::{BatchCard, TASKS_LIMIT, TASKS_LIMIT_MAX, TASKS_PAGE_BYTES};
use agentdocker_core::task::{
    Comment, NewTask, PullRequestUrl, Task, TaskAction, TaskEdit, TaskEntry, TaskError, TaskId,
};
use agentdocker_core::{CardTimes, Column, HUMAN, LeaseMode, ResourceKey};
use chrono::DateTime;

#[cfg(test)]
mod board_tests;
mod catalog;
mod crew;
#[cfg(test)]
mod hold_tests;
mod memory;
mod memory_mirror;
mod plans;
mod roles;
mod rules;
pub(in crate::daemon) mod verdicts;

pub(in crate::daemon) use memory::MemorySearchArgs;
pub(in crate::daemon) use plans::FilePutArgs;
pub(in crate::daemon) use roles::RoleSaveArgs;

const DOCUMENT: &str = crate::store::TASK_DOCUMENT;
const BOARD: &str = "board";
const COMMENT: &str = "task_comment";
const ENTRY: &str = "task_entry";
/// The most lines of a card's history its timing is folded from: its
/// newest that say where it was. A card with more is said to be
/// incomplete rather than folded from a part as if it were all.
const TIMING_LINES: usize = 10_000;
/// The history a card's detail carries: its last hundred lines.
const HISTORY_SHOWN: usize = 100;
/// At most this many cards of one project are read at once, for a pull
/// with no card named, a filtered list, or a lane's order.
const PROJECT_CARDS: usize = 20_000;

/// How long a pull holds a card without a word from its holder. Long
/// enough for a working session, short enough that a card whose agent
/// silently went away comes back to the board the same day; `renew`
/// extends it, and an exit releases it at once.
pub(super) const TASK_LEASE_SECS: u64 = 4 * 60 * 60;

/// The lease a pull takes: the holding itself, so `leases` shows who
/// has which card and every lease rule — expiry, release on exit,
/// refusal of a second claimant — applies to cards too.
fn task_resource(task: &Task) -> ResourceKey {
    ResourceKey::new(format!("task:{}", task.id))
}

/// Who is acting on a card: an agent by its record, or the person — by
/// their record, or as the bare `user` a shell speaks as.
pub(in crate::daemon) struct Actor {
    pub(in crate::daemon) id: String,
    pub(in crate::daemon) human: bool,
    pub(in crate::daemon) project: Option<ProjectId>,
}

/// A document a change writes beside its card: (kind, id, JSON).
type Doc = (&'static str, String, String);

fn doc<T: serde::Serialize>(kind: &'static str, id: String, value: &T) -> Doc {
    (
        kind,
        id,
        serde_json::to_string(value).expect("board documents serialize"),
    )
}

fn board_doc(board: &Board) -> Doc {
    doc(BOARD, format!("{}/{}", board.project, board.slug), board)
}

fn entry_doc(entry: &TaskEntry) -> Doc {
    doc(ENTRY, entry.id.clone(), entry)
}

fn comment_doc(comment: &Comment) -> Doc {
    doc(COMMENT, comment.id.to_string(), comment)
}

fn board_error(error: board::BoardError) -> Box<Response> {
    let details = match &error {
        board::BoardError::NoLane { lanes, .. } => Some(serde_json::json!({ "lanes": lanes })),
        board::BoardError::Invalid(_) => None,
    };
    Box::new(Response::Error {
        code: ErrorCode::Invalid,
        message: error.to_string(),
        details,
    })
}

/// A lane's cards in board order.
fn in_lane<'c>(cards: &'c [Task], board: &Board, lane: &str) -> Vec<&'c Task> {
    let mut cards: Vec<&Task> = cards
        .iter()
        .filter(|t| {
            t.archived_at.is_none()
                && t.board.as_deref().unwrap_or(board::MAIN) == board.slug
                && board.lane_of(t).slug == lane
        })
        .collect();
    cards.sort_by(|a, b| board::order(a, b));
    cards
}

/// A rank at the end of a lane.
fn rank_last(cards: &[Task], board: &Board, lane: &str, skip: &TaskId) -> String {
    let last = in_lane(cards, board, lane)
        .into_iter()
        .rfind(|t| &t.id != skip)
        .map(|t| t.rank.clone())
        .filter(|r| !r.is_empty());
    rank::between(last.as_deref(), None)
}

impl State {
    /// A card by its key (`AD-12`), id or a unique prefix of its id.
    fn resolve_task(&mut self, reference: &str) -> Result<Task, Box<Response>> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(Box::new(Response::invalid("name a card by its key or id")));
        }
        if let Some((prefix, number)) = reference.split_once('-')
            && !prefix.is_empty()
            && prefix.chars().all(|c| c.is_ascii_alphabetic())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
        {
            let key = format!("{}-{number}", prefix.to_ascii_uppercase());
            let found = self.store_read("task by key", |store| {
                store.documents_where::<Task>(DOCUMENT, "key", &key, 2)
            });
            let Some(found) = found else {
                return Err(Box::new(self.storage_failure().unwrap_or_else(|| {
                    Response::error(ErrorCode::StorageUnavailable, "the board could not be read")
                })));
            };
            let mut found = found.into_iter();
            return match (found.next(), found.next()) {
                (Some(task), None) => Ok(task),
                (None, _) => Err(Box::new(Response::not_found(format!("no card is {key}")))),
                (Some(_), Some(_)) => Err(Box::new(Response::error(
                    ErrorCode::Ambiguous,
                    format!("more than one project has a card {key}; give its id"),
                ))),
            };
        }
        if !reference.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Box::new(Response::not_found(format!(
                "no card matches {reference}"
            ))));
        }
        // Two is enough to tell one match from several, and no more of
        // the board is read for a lookup.
        let Some(matching) = self.store_read("task lookup", |store| {
            store.documents_with_prefix::<Task>(DOCUMENT, reference, 2)
        }) else {
            return Err(Box::new(self.storage_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "the board could not be read")
            })));
        };
        let mut matching = matching.into_iter();
        match (matching.next(), matching.next()) {
            (Some(task), None) => Ok(task),
            (None, _) => Err(Box::new(Response::not_found(format!(
                "no card matches {reference}"
            )))),
            (Some(_), Some(_)) => Err(Box::new(Response::error(
                ErrorCode::Ambiguous,
                format!("more than one card matches {reference}; give more of the id"),
            ))),
        }
    }

    pub(in crate::daemon) fn actor(&mut self, reference: &str) -> Result<Actor, Box<Response>> {
        match self.registry.resolve(reference) {
            Ok(id) => {
                let record = self.registry.get(&id).cloned();
                Ok(Actor {
                    human: record.as_ref().is_some_and(super::humans::is_human),
                    project: record.and_then(|r| r.project.as_ref().map(ProjectRef::id)),
                    id: id.to_string(),
                })
            }
            Err(_) if reference == HUMAN => Ok(Actor {
                id: HUMAN.to_owned(),
                human: true,
                project: None,
            }),
            Err(err) => Err(Box::new(registry_error(err))),
        }
    }

    /// What a project is called, for its display keys: the name an agent
    /// in it has for it, else its id.
    pub(super) fn project_name(&self, project: &ProjectId) -> String {
        self.registry
            .all()
            .filter_map(|a| a.project.as_ref())
            .find(|p| &p.id() == project)
            .map(ProjectRef::name)
            .unwrap_or_else(|| project.as_str().to_owned())
    }

    /// A project's boards: its main board (the classic lanes until
    /// somebody shapes it) first, then the others by slug.
    fn project_boards(&mut self, project: &ProjectId) -> Result<Vec<Board>, Box<Response>> {
        let Some(mut boards) = self.store_read("boards", |store| {
            store.documents_where::<Board>(BOARD, "project", project.as_str(), 64)
        }) else {
            return Err(Box::new(self.storage_failure().unwrap_or_else(|| {
                Response::error(
                    ErrorCode::StorageUnavailable,
                    "the boards could not be read",
                )
            })));
        };
        if !boards.iter().any(|b| b.slug == board::MAIN) {
            boards.push(Board::main(
                project.clone(),
                &self.project_name(project),
                Utc::now(),
            ));
        }
        boards.sort_by(|a, b| {
            (a.slug != board::MAIN)
                .cmp(&(b.slug != board::MAIN))
                .then(a.slug.cmp(&b.slug))
        });
        Ok(boards)
    }

    /// One of a project's boards, by slug or name; its main board when
    /// none is named.
    fn project_board(
        &mut self,
        project: &ProjectId,
        selector: Option<&str>,
    ) -> Result<Board, Box<Response>> {
        let boards = self.project_boards(project)?;
        let wanted = selector.map(str::trim).filter(|s| !s.is_empty());
        let found = match wanted {
            None => boards.iter().find(|b| b.slug == board::MAIN),
            Some(words) => boards.iter().find(|b| {
                b.slug == words
                    || b.name.eq_ignore_ascii_case(words)
                    || b.slug == board::slug_of(words)
            }),
        };
        found.cloned().ok_or_else(|| {
            let names: Vec<String> = boards.iter().map(|b| b.slug.clone()).collect();
            Box::new(Response::Error {
                code: ErrorCode::NotFound,
                message: format!(
                    "no board is called {}; the project's boards are {}",
                    wanted.unwrap_or(board::MAIN),
                    names.join(", ")
                ),
                details: Some(serde_json::json!({ "boards": names })),
            })
        })
    }

    pub(super) fn board_of(&mut self, task: &Task) -> Result<Board, Box<Response>> {
        self.project_board(&task.project, task.board.as_deref())
    }

    /// Every card of a project, archived ones too.
    pub(super) fn project_cards(
        &mut self,
        project: &ProjectId,
    ) -> Result<Vec<Task>, Box<Response>> {
        self.store_read("project cards", |store| {
            store.documents_where::<Task>(DOCUMENT, "project", project.as_str(), PROJECT_CARDS)
        })
        .ok_or_else(|| {
            Box::new(self.storage_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "the board could not be read")
            }))
        })
    }

    pub(super) fn card_comments(&mut self, task: &TaskId) -> Vec<Comment> {
        let mut comments = self
            .store_read("card comments", |store| {
                store.documents_where::<Comment>(COMMENT, "task", task.as_str(), 2000)
            })
            .unwrap_or_default();
        comments.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        comments
    }

    fn card_history(&mut self, task: &TaskId) -> Vec<TaskEntry> {
        let mut entries = self
            .store_read("card history", |store| {
                store.documents_where::<TaskEntry>(ENTRY, "task", task.as_str(), 10_000)
            })
            .unwrap_or_default();
        entries.sort_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
        let skip = entries.len().saturating_sub(HISTORY_SHOWN);
        entries.split_off(skip)
    }

    /// Each card's time in its lanes, folded from the lines of its history
    /// that say where it was: the newest [`TIMING_LINES`] of them, a card
    /// with more said to be incomplete. A history that cannot be read is
    /// the request's failure, never a card with no history.
    fn card_times(
        &mut self,
        cards: &[Task],
        now: DateTime<Utc>,
    ) -> Result<Vec<CardTimes>, Box<Response>> {
        cards
            .iter()
            .map(|task| {
                let (history, more) = self.read_store("card history", |store| {
                    store.card_moves(task.id.as_str(), TIMING_LINES)
                })?;
                Ok(agentdocker_core::timing::card_times(
                    task, &history, !more, now,
                ))
            })
            .collect()
    }

    /// The cards of a page with their timing summaries, as many as fit in
    /// `budget` bytes of cards and summaries together; whether any were
    /// left for the next page.
    fn timed_page(
        &mut self,
        mut tasks: Vec<Task>,
        now: DateTime<Utc>,
        budget: usize,
    ) -> Result<(Vec<Task>, Vec<CardTimes>, bool), Box<Response>> {
        let times = self.card_times(&tasks, now)?;
        let mut size = 0usize;
        let mut kept = Vec::with_capacity(times.len());
        for (task, times) in tasks.iter().zip(times) {
            let summary = times.summary();
            let bytes = serde_json::to_vec(task).map_or(0, |b| b.len())
                + serde_json::to_vec(&summary).map_or(0, |b| b.len());
            // A page always holds its first card.
            if !kept.is_empty() && size + bytes > budget {
                break;
            }
            size += bytes;
            kept.push(summary);
        }
        let cut = kept.len() < tasks.len();
        tasks.truncate(kept.len());
        Ok((tasks, kept, cut))
    }

    /// A card in full, with the lease a pull took.
    fn card_detail(&mut self, task: Task, lease: Option<Lease>) -> Response {
        let board = match self.board_of(&task) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        let comments = self.card_comments(&task.id);
        let history = self.card_history(&task.id);
        let cards = self.project_cards(&task.project).unwrap_or_default();
        let blockers = cards
            .iter()
            .filter(|t| task.blocked_by.contains(&t.id))
            .cloned()
            .collect();
        let children = cards
            .iter()
            .filter(|t| t.parent.as_ref() == Some(&task.id) && t.archived_at.is_none())
            .cloned()
            .collect();
        let plan = task
            .plan
            .as_deref()
            .and_then(|id| self.plan_by_id(id).ok())
            .map(|p| p.summary());
        let files = self.card_files(&task.id);
        let times = match self.card_times(std::slice::from_ref(&task), Utc::now()) {
            Ok(mut times) => times
                .pop()
                .map(|t| t.newest(agentdocker_core::timing::DETAIL_STAYS)),
            Err(response) => return *response,
        };
        let usage = self
            .store_read("card usage", |store| store.usage_card_row(task.id.as_str()))
            .flatten();
        Response::TaskDetail {
            task,
            board,
            comments,
            history,
            blockers,
            children,
            lease,
            plan,
            files,
            times,
            usage,
        }
    }

    /// What a card's hold is derived from, as the card stands: the leases
    /// on its `task:` resource, and the presence of the agent it names now,
    /// from the registry. Read again whenever the card's assignee changes.
    pub(super) fn evidence_of(&self, task: &Task) -> CardEvidence {
        let presence = match task
            .assignee
            .as_ref()
            .map(|holder| self.registry.get(holder))
        {
            Some(Some(record)) if record.status.is_live() => Presence::Live,
            Some(Some(_)) => Presence::Ended,
            Some(None) => Presence::Forgotten,
            None => Presence::Unknown,
        };
        CardEvidence {
            leases: self.task_holds(task),
            holder: task.assignee.clone(),
            presence,
        }
    }

    /// Every live lease on a card: its holder's, and any taken by hand.
    fn task_holds(&self, task: &Task) -> Vec<Lease> {
        self.leases
            .holders_of(&task_resource(task))
            .into_iter()
            .cloned()
            .collect()
    }

    /// Take the card's lease for `holder`, or renew the one it has,
    /// with the leases the same transition ends already out of the
    /// way; the lease is not in memory or the store until the
    /// transition commits.
    fn take_hold(
        &mut self,
        task: &Task,
        holder: &AgentId,
        released: &[Lease],
        now: DateTime<Utc>,
    ) -> Result<Lease, Box<Response>> {
        let mut table = self.leases.clone();
        for lease in released {
            let _ = table.release(&lease.id, &lease.holder);
        }
        let claimed = table
            .claim(
                task_resource(task),
                holder.clone(),
                LeaseMode::Exclusive,
                ttl(TASK_LEASE_SECS),
                Some(task.title.clone()),
                now,
            )
            .map_err(|error| Box::new(lease_error(error)))?;
        let mut lease = claimed.into_lease();
        lease.change_seq =
            self.store_read("lease ledger boundary", |store| store.change_watermark());
        Ok(lease)
    }

    /// Write the card, the lease it took or renewed, the leases it ended,
    /// the documents beside it and every event, as one commit; then move
    /// memory and announce. Nothing changes in memory unless the store
    /// took all of it.
    fn commit_task(
        &mut self,
        task: &Task,
        holder: Option<AgentId>,
        claimed: Option<Lease>,
        released: Vec<Lease>,
        kinds: Vec<EventKind>,
        documents: Vec<Doc>,
    ) -> Option<Response> {
        self.commit_task_journaled(
            task,
            holder,
            claimed,
            released,
            kinds,
            documents,
            Vec::new(),
        )
    }

    /// [`Self::commit_task`], with the journal's lines for the change in
    /// the same commit: each gets its place in the project's journal and
    /// its `journal_appended` event here, and none of it lands without
    /// the card.
    #[allow(clippy::too_many_arguments)]
    fn commit_task_journaled(
        &mut self,
        task: &Task,
        holder: Option<AgentId>,
        claimed: Option<Lease>,
        released: Vec<Lease>,
        mut kinds: Vec<EventKind>,
        documents: Vec<Doc>,
        journal: Vec<JournalEntry>,
    ) -> Option<Response> {
        let previous_seq = self.journal_seq.clone();
        let journal: Vec<JournalEntry> = journal
            .into_iter()
            .map(|mut entry| {
                entry.seq = self.next_journal_seq(&entry.project);
                entry
            })
            .collect();
        kinds.extend(journal.iter().map(|entry| EventKind::JournalAppended {
            entry: entry.clone(),
        }));
        let now = task.updated_at;
        let record = holder.as_ref().map(|id| {
            let mut record = self
                .registry
                .get(id)
                .expect("holder identity retained")
                .clone();
            record.last_seen = now;
            record
        });
        let events: Vec<Event> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, now))
            .collect();
        let ended: Vec<LeaseId> = released.iter().map(|l| l.id.clone()).collect();
        let committed = self.commit(
            "task",
            events,
            |store, events| {
                let transition = crate::store::TaskTransition {
                    holder: record.as_ref(),
                    claimed: claimed.as_ref(),
                    released: &ended,
                    kind: DOCUMENT,
                    id: task.id.as_str(),
                    documents: &documents,
                    journal: &journal,
                    events,
                };
                store.task_transition(&transition, task)
            },
            |state, _, ()| {
                if let (Some(id), Some(record)) = (&holder, &record) {
                    *state
                        .registry
                        .get_mut(id)
                        .expect("holder identity retained") = record.clone();
                }
                for lease in &released {
                    let _ = state.leases.release(&lease.id, &lease.holder);
                }
                if let Some(lease) = &claimed {
                    state.leases.restore(lease.clone());
                }
                for entry in &journal {
                    state.cache_journal(entry.clone());
                }
            },
        );
        if committed != Persisted::Committed {
            // The journal's places were taken for lines that were not kept.
            self.journal_seq = previous_seq;
            return Some(self.write_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "the card was not recorded")
            }));
        }
        None
    }

    /// Write documents that are not a card — a comment changed, a board
    /// reshaped — with their events, as one commit.
    fn commit_documents(
        &mut self,
        what: &'static str,
        documents: Vec<Doc>,
        kinds: Vec<EventKind>,
    ) -> Option<Response> {
        let now = Utc::now();
        let events: Vec<Event> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, now))
            .collect();
        let committed = self.commit(
            what,
            events,
            |store, events| store.documents_with_events(&documents, events),
            |_, _, ()| {},
        );
        if committed != Persisted::Committed {
            return Some(self.write_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "the change was not recorded")
            }));
        }
        None
    }

    /// Write some documents and delete others with their events, as one
    /// commit.
    fn commit_change(
        &mut self,
        what: &'static str,
        put: Vec<Doc>,
        delete: Vec<(&'static str, String)>,
        kinds: Vec<EventKind>,
    ) -> Option<Response> {
        let now = Utc::now();
        let events: Vec<Event> = kinds
            .into_iter()
            .map(|kind| Event::new(kind, now))
            .collect();
        let committed = self.commit(
            what,
            events,
            |store, events| store.documents_change(&put, &delete, events),
            |_, _, ()| {},
        );
        if committed != Persisted::Committed {
            return Some(self.write_failure().unwrap_or_else(|| {
                Response::error(ErrorCode::StorageUnavailable, "the change was not recorded")
            }));
        }
        None
    }

    /// Tell an agent about a card somebody else did something to: the
    /// person handed it to them or said something on it, or anybody
    /// moved it while they held it.
    /// The card goes with it as a link; nothing is sent to the person.
    fn tell_holder(&mut self, from: &str, to: &AgentId, task: &Task, text: String) {
        if self.registry.get(to).is_none_or(super::humans::is_human) {
            return;
        }
        let mut envelope = Envelope::new(
            from.to_owned(),
            Destination::Agent(to.clone()),
            "task".to_owned(),
            serde_json::json!({ "text": text }),
            None,
            Utc::now(),
        );
        envelope.links = vec![agentdocker_core::Link {
            kind: agentdocker_core::LinkKind::Task,
            target: task.id.to_string(),
            note: (!task.key.is_empty()).then(|| task.key.clone()),
        }];
        let _ = self.publish(envelope);
    }

    /// The cards a card would wait on or be part of, resolved to ids;
    /// refused when one is unknown or the edges would close a loop.
    fn card_edges(
        &mut self,
        task: &TaskId,
        cards: &[Task],
        parent: Option<&str>,
        blocked_by: &[String],
    ) -> Result<(Option<TaskId>, Vec<TaskId>), Box<Response>> {
        // Only the project's own cards, the batch being filed among them:
        // an edge to another project's card would be one nothing else
        // (cycles, detail, readiness) ever looks at, and a card not yet
        // committed is in no store to look it up in.
        let resolve = |reference: &str| -> Result<TaskId, Box<Response>> {
            let words = reference.trim();
            if let Some(found) = cards.iter().find(|t| {
                t.id.as_str() == words || (!t.key.is_empty() && t.key.eq_ignore_ascii_case(words))
            }) {
                return Ok(found.id.clone());
            }
            let matches: Vec<&Task> = cards
                .iter()
                .filter(|t| words.len() >= 4 && t.id.as_str().starts_with(words))
                .collect();
            match matches.as_slice() {
                [one] => Ok(one.id.clone()),
                [] => Err(Box::new(Response::not_found(format!(
                    "no card of this project matches {words}"
                )))),
                _ => Err(Box::new(Response::error(
                    ErrorCode::Ambiguous,
                    format!("more than one card matches {words}; give more of the id"),
                ))),
            }
        };
        let parent = match parent.map(str::trim).filter(|p| !p.is_empty()) {
            Some(reference) => Some(resolve(reference)?),
            None => None,
        };
        let mut blockers = Vec::new();
        for reference in blocked_by {
            let id = resolve(reference)?;
            if !blockers.contains(&id) {
                blockers.push(id);
            }
        }
        let edges_of = |id: &TaskId| -> Vec<TaskId> {
            cards
                .iter()
                .find(|t| &t.id == id)
                .map(|t| {
                    t.parent
                        .iter()
                        .chain(t.blocked_by.iter())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        let all: Vec<TaskId> = parent.iter().chain(blockers.iter()).cloned().collect();
        if agentdocker_core::task::closes_cycle(task, &all, edges_of) {
            return Err(refused(TaskError::Cycle).into());
        }
        Ok((parent, blockers))
    }
}

/// What a card's hold is derived from in the daemon ([`State::evidence_of`]).
pub(super) struct CardEvidence {
    leases: Vec<Lease>,
    holder: Option<AgentId>,
    presence: Presence,
}

impl CardEvidence {
    pub(super) fn at(&self, now: DateTime<Utc>) -> Evidence<'_> {
        Evidence {
            leases: &self.leases,
            holder: self.holder.as_ref(),
            presence: self.presence,
            now,
        }
    }
}

fn refused(error: TaskError) -> Response {
    refused_with(error, None)
}

/// A refusal by the card's rule. A card somebody holds says the hold it
/// found and the step past it: `details` keeps `assignee` and `column`,
/// says `hold` only where it is true (`live` while the named holder's
/// exclusive lease is live, `lapsed` while a worked card names a holder
/// without one), and adds the claim's `state`, its `holder` and `until`,
/// and the `step`. `hold` is the card's as the refusing operation derived
/// it; a plain pull that met a lapsed hold is told to name the holder.
fn refused_with(error: TaskError, hold: Option<(&Hold, Lapse)>) -> Response {
    let code = match &error {
        TaskError::Invalid(_) | TaskError::Cycle => ErrorCode::Invalid,
        TaskError::NotCarried => ErrorCode::NotFound,
        TaskError::Taken { .. } => ErrorCode::Conflict,
        TaskError::NotYours => ErrorCode::Forbidden,
        TaskError::Archived => ErrorCode::Invalid,
    };
    let (message, details) = match &error {
        TaskError::Taken {
            assignee,
            column,
            claim,
            step,
        } => {
            let mut details = serde_json::json!({
                "assignee": assignee,
                "column": column,
            });
            if let Some(word) = hold.and_then(|(hold, _)| hold.lease_word()) {
                details["hold"] = serde_json::json!(word);
            }
            claim_details(&mut details, claim, step);
            let lapsed = hold
                .filter(|(_, lapse)| *lapse == Lapse::Hint)
                .and_then(|(hold, _)| hold.lapsed());
            let message = match lapsed {
                Some(holder) => format!(
                    "{error}, whose hold has lapsed; to take it over, pull again with take_over_from naming {holder}"
                ),
                None => format!("{error}; {}", step.sentence()),
            };
            (message, Some(details))
        }
        TaskError::Cycle => (
            error.to_string(),
            Some(serde_json::json!({ "cycle": true })),
        ),
        TaskError::Archived => {
            let mut details = serde_json::json!({});
            let claim = hold
                .map(|(hold, _)| hold.claim.clone())
                .unwrap_or(Claim::Archived { holder: None });
            claim_details(&mut details, &claim, &Step::Unarchive);
            (
                format!("{error}; {}", Step::Unarchive.sentence()),
                Some(details),
            )
        }
        _ => (error.to_string(), None),
    };
    Response::Error {
        code,
        message,
        details,
    }
}

/// The refusal of a pull request `other` already carries: it names that
/// card, and for an archived one the person's way to free it.
fn pull_request_elsewhere(state: &State, url: &str, other: &Task) -> Response {
    let card = format!("{} ({})", other.handle(), other.title);
    let message = if other.archived_at.is_some() {
        format!(
            "{url} is on {card}, which is archived: a pull request is on one card at a time, so the person can free it by unarchiving that card (agentdocker task unarchive {handle}), removing it there (agentdocker task pr {handle} {url} --remove) and archiving the card again",
            handle = other.handle()
        )
    } else {
        let held = other
            .assignee
            .as_ref()
            .map(|holder| {
                let name = state
                    .registry
                    .get(state.registry.canonical_id(holder))
                    .map_or_else(|| holder.to_string(), |record| record.spec.name.clone());
                format!(", held by {name}")
            })
            .unwrap_or_default();
        format!(
            "{url} is on {card}{held}: a pull request is on one card at a time, so take it off there first (agentdocker task pr {} {url} --remove)",
            other.handle()
        )
    };
    Response::Error {
        code: ErrorCode::Conflict,
        message,
        details: Some(serde_json::json!({
            "task": other.id,
            "key": other.key,
            "archived": other.archived_at.is_some(),
        })),
    }
}

/// Whether a refusal of a lapsed hold says how to take it over: a plain
/// pull is told, a take-over that named the wrong holder is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lapse {
    Hint,
    Quiet,
}

/// The claim a refusal found and the step past it, added to its details.
fn claim_details(details: &mut serde_json::Value, claim: &Claim, step: &Step) {
    details["state"] = serde_json::json!(claim.word());
    if let Some(holder) = claim.holder() {
        details["holder"] = serde_json::json!(holder);
    }
    if let Claim::Held { until, .. } = claim {
        details["until"] = serde_json::json!(until);
    }
    details["step"] = serde_json::json!(step.word());
}

/// An agent's change to a card it no longer holds: the lease lapsed.
fn hold_lapsed(task: &Task, hold: &Hold) -> Response {
    let mut details = serde_json::json!({
        "assignee": task.assignee,
        "column": task.column,
        "hold": "lapsed",
    });
    let step = Step::past(&hold.claim);
    claim_details(&mut details, &hold.claim, &step);
    Response::Error {
        code: ErrorCode::Forbidden,
        message: "your hold on the card has lapsed; pull it again with take_over_from naming yourself before moving it".to_string(),
        details: Some(details),
    }
}

/// What filing a card takes, from `TaskCreate` or a batch.
pub(super) struct Filing {
    pub from: String,
    pub project: Option<String>,
    pub board: Option<String>,
    /// The lane a card goes to unless it names its own.
    pub lane: Option<String>,
    /// The category whose first lane a card goes to when no lane is said.
    pub column: Option<Column>,
    /// Tags every card gets.
    pub tags: Vec<String>,
    pub cards: Vec<BatchCard>,
}

/// Where a card goes: a lane, a holder, a place in the lane, and a word
/// about why.
pub(super) struct TaskMoveArgs<'a> {
    pub column: Option<Column>,
    pub to: Option<&'a str>,
    pub after: Option<&'a str>,
    pub before: Option<&'a str>,
    pub comment: Option<&'a str>,
}

/// What a board update changes; a field left `None` keeps what the board
/// has.
pub(super) struct BoardChange {
    pub name: Option<String>,
    pub lanes: Option<Vec<Lane>>,
    pub pull_source: Option<String>,
    pub pull_target: Option<String>,
}

impl Daemon {
    /// File one card or a batch, all or none. A batch's cards may name
    /// each other by `ref` as the card they are part of or wait on; every
    /// problem is listed at once.
    pub(super) async fn task_file(self: &Arc<Self>, filing: Filing, batch: bool) -> Response {
        let named = match &filing.project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        if filing.cards.is_empty() {
            return Response::error(ErrorCode::Invalid, "file at least one card");
        }
        if filing.cards.len() > agentdocker_core::task::BATCH_MAX {
            return Response::error(ErrorCode::Invalid, "a batch is at most fifty cards");
        }
        let mut state = lock(&self.state);
        let actor = match state.actor(&filing.from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        let Some(project) = named.or(actor.project.clone()) else {
            return Response::error(ErrorCode::Invalid, "the caller is in no project; name one");
        };
        let mut board = match state.project_board(&project, filing.board.as_deref()) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        // Keys are the project's: one counter, on its main board.
        let mut keys = if board.slug == board::MAIN {
            None
        } else {
            match state.project_board(&project, None) {
                Ok(main) => Some(main),
                Err(response) => return *response,
            }
        };
        let existing = match state.project_cards(&project) {
            Ok(cards) => cards,
            Err(response) => return *response,
        };
        let now = Utc::now();
        let mut problems: Vec<String> = Vec::new();
        let mut filed: Vec<Task> = Vec::new();
        let mut refs: BTreeMap<String, String> = BTreeMap::new();
        let mut ids: BTreeMap<String, TaskId> = BTreeMap::new();
        let mut last_rank: BTreeMap<String, String> = BTreeMap::new();
        for (index, card) in filing.cards.iter().enumerate() {
            let label = card
                .reference
                .clone()
                .unwrap_or_else(|| format!("card {}", index + 1));
            let lane = match card.lane.as_deref().or(filing.lane.as_deref()) {
                Some(words) => match board.resolve(words) {
                    Ok(lane) => lane.clone(),
                    Err(error) => {
                        problems.push(format!("{label}: {error}"));
                        continue;
                    }
                },
                None => filing
                    .column
                    .and_then(|c| board.first(c))
                    .or_else(|| board.first(Column::Backlog))
                    .unwrap_or(&board.lanes[0])
                    .clone(),
            };
            let mut tags = filing.tags.clone();
            tags.extend(card.tags.iter().cloned());
            let mut task = match Task::file(
                project.clone(),
                NewTask {
                    title: card.title.clone(),
                    acceptance: card.acceptance.clone(),
                    description: card.description.clone(),
                    column: Some(lane.category),
                    lane: Some(lane.slug.clone()),
                    priority: card.priority.unwrap_or_default(),
                    size: card.size,
                    due: card.due,
                    external_blocker: card.external_blocker.clone(),
                    parent: None,
                    blocked_by: Vec::new(),
                    tags,
                    links: card.links.clone(),
                    plan: None,
                },
                &actor.id,
                now,
            ) {
                Ok(task) => task,
                Err(error) => {
                    problems.push(format!("{label}: {error}"));
                    continue;
                }
            };
            if let Some(words) = card.plan.as_deref().filter(|w| !w.trim().is_empty()) {
                match state.resolve_plan(&project, words) {
                    Ok(plan) => task.plan = Some(plan.id),
                    Err(response) => {
                        let message = match *response {
                            Response::Error { message, .. } => message,
                            _ => "no such plan".to_owned(),
                        };
                        problems.push(format!("{label}: {message}"));
                        continue;
                    }
                }
            }
            task.key = match keys.as_mut() {
                Some(main) => main.take_key(),
                None => board.take_key(),
            };
            if board.slug != board::MAIN {
                task.board = Some(board.slug.clone());
            }
            let before = last_rank.get(&lane.slug).cloned().or_else(|| {
                in_lane(&existing, &board, &lane.slug)
                    .last()
                    .map(|t| t.rank.clone())
                    .filter(|r| !r.is_empty())
            });
            task.rank = rank::between(before.as_deref(), None);
            last_rank.insert(lane.slug.clone(), task.rank.clone());
            if let Some(reference) = &card.reference {
                if ids.contains_key(reference) {
                    problems.push(format!("{label}: two cards in the batch use this ref"));
                }
                ids.insert(reference.clone(), task.id.clone());
                refs.insert(reference.clone(), task.key.clone());
            }
            filed.push(task);
        }
        // References, once every card has an id: a ref in the batch first,
        // else a card already on the board.
        let mut everything = existing.clone();
        everything.extend(filed.iter().cloned());
        for (index, card) in filing.cards.iter().enumerate() {
            let Some(task) = filed.get(index).filter(|_| problems.is_empty()) else {
                continue;
            };
            let id = task.id.clone();
            let to_reference = |words: &str| -> String {
                ids.get(words)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| words.to_owned())
            };
            let parent = card.parent.as_deref().map(to_reference);
            let blocked: Vec<String> = card.blocked_by.iter().map(|b| to_reference(b)).collect();
            match state.card_edges(&id, &everything, parent.as_deref(), &blocked) {
                Ok((parent, blocked_by)) => {
                    let task = filed.iter_mut().find(|t| t.id == id).expect("filed");
                    task.parent = parent;
                    task.blocked_by = blocked_by;
                    if let Some(row) = everything.iter_mut().find(|t| t.id == id) {
                        row.parent = task.parent.clone();
                        row.blocked_by = task.blocked_by.clone();
                    }
                }
                Err(response) => {
                    let label = card
                        .reference
                        .clone()
                        .unwrap_or_else(|| format!("card {}", index + 1));
                    let message = match *response {
                        Response::Error { message, .. } => message,
                        _ => "cannot be filed".to_owned(),
                    };
                    problems.push(format!("{label}: {message}"));
                }
            }
        }
        if !problems.is_empty() {
            return Response::Error {
                code: ErrorCode::Invalid,
                message: problems.join("; "),
                details: Some(serde_json::json!({ "problems": problems })),
            };
        }
        // Tags the project does not have: the person's become tags with the
        // cards; an agent's refuse the filing.
        let wanted: Vec<String> = filed.iter().flat_map(|t| t.tags.iter().cloned()).collect();
        let new_tags = match state.tags_for(&project, &actor, &wanted, now) {
            Ok(docs) => docs,
            Err(response) => return *response,
        };
        let mut kinds = Vec::new();
        let mut documents = vec![board_doc(&board)];
        if let Some(main) = &keys {
            documents.push(board_doc(main));
        }
        documents.extend(new_tags);
        for task in &filed {
            kinds.push(EventKind::TaskCreated {
                task: task.id.clone(),
                project: task.project.clone(),
                by: actor.id.clone(),
                title: task.title.clone(),
            });
            documents.push(entry_doc(&TaskEntry::new(
                task,
                &actor.id,
                TaskAction::Created {
                    lane: task.lane.clone().unwrap_or_default(),
                },
                now,
            )));
        }
        for task in filed.iter().skip(1) {
            documents.push(doc(DOCUMENT, task.id.to_string(), task));
        }
        if let Some(error) = state.commit_task(&filed[0], None, None, Vec::new(), kinds, documents)
        {
            return error;
        }
        // Rules on the lanes the cards came into act on them now.
        let mut starts = Vec::new();
        for task in &filed {
            let lane = task.lane.clone().unwrap_or_default();
            starts.extend(state.rules_on_enter(task, &lane));
        }
        drop(state);
        self.spawn_starts(starts);
        if batch {
            Response::TaskBatch { tasks: filed, refs }
        } else {
            Response::Task {
                task: filed.remove(0),
            }
        }
    }

    /// A pull takes the card and the `task:<id>` lease in one commit.
    /// The lease is the holding: while the holder's lease lives nobody
    /// else may take the card, and a pull of one's own held card renews
    /// it. Once the hold has lapsed — expired, released, or its agent
    /// exited — the card is taken over only by name: `take_over_from`
    /// says whom the caller expects to take it from, and a card that
    /// names somebody else, or whose hold is live after all, is refused.
    /// With no card named it takes the first ready one, or says there is
    /// none.
    pub(super) async fn task_pull(
        self: &Arc<Self>,
        reference: &str,
        task: Option<&str>,
        take_over_from: Option<&str>,
        project: Option<&str>,
        board_selector: Option<&str>,
        unblock: Option<&str>,
    ) -> Response {
        // Saying a wait is over is about one card, taken afresh.
        if unblock.is_some() && (task.is_none() || take_over_from.is_some()) {
            return Response::error(
                ErrorCode::Invalid,
                "name the card whose wait is over; a take-over takes a card already in progress, which waits on nothing to start",
            );
        }
        let named_project = match project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let agent = match state.resolve(reference) {
            Ok(id) => id,
            Err(response) => return *response,
        };
        let Some(record) = state
            .registry
            .get(&agent)
            .filter(|a| a.status.is_live() && !super::humans::is_human(a))
            .cloned()
        else {
            return Response::error(
                ErrorCode::Invalid,
                "a running agent pulls a card; the person assigns one with task_update",
            );
        };
        // Paused: nothing new is taken, as with any lease.
        if let Some(pause) = state.pause_holding(&agent) {
            return super::pause_refusal(pause);
        }
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        state.expire_leases_at(now);
        if let Some(error) = state.write_failure() {
            return error;
        }
        // A card named is taken from wherever it sits, when nobody holds
        // it; one looked for comes only from the pull source.
        let named = task.is_some();
        let mut task = match task {
            Some(reference) => match state.resolve_task(reference) {
                Ok(task) => task,
                Err(response) => return *response,
            },
            None => {
                let Some(project) =
                    named_project.or_else(|| record.project.as_ref().map(ProjectRef::id))
                else {
                    return Response::error(
                        ErrorCode::Invalid,
                        "the caller is in no project; name one or a card",
                    );
                };
                let board = match state.project_board(&project, board_selector) {
                    Ok(board) => board,
                    Err(response) => return *response,
                };
                let cards = match state.project_cards(&project) {
                    Ok(cards) => cards,
                    Err(response) => return *response,
                };
                let open = |id: &TaskId| cards.iter().any(|t| &t.id == id && t.open());
                let on_board: Vec<Task> = cards
                    .iter()
                    .filter(|t| t.board.as_deref().unwrap_or(board::MAIN) == board.slug)
                    .cloned()
                    .collect();
                let claim_of = |card: &Task| Hold::of(card, &state.evidence_of(card).at(now)).claim;
                let pick = board.next_ready(&on_board, &agent, claim_of, open);
                match pick.card {
                    Some(card) => card.clone(),
                    None => {
                        return Response::NothingReady {
                            project,
                            board: board.slug.clone(),
                            source: board.pull_source.clone(),
                            total: pick.total,
                            held: pick.held,
                            blocked: pick.blocked,
                        };
                    }
                }
            }
        };
        let board = match state.board_of(&task) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        // A waiting card still naming an agent that has ended, as one its
        // holder moved back before leaving does: named, it is free, and the
        // pull says whom it was taken from. A working card keeps its holder
        // until a take-over names them. First, so a wait declared over
        // finds it free; what follows reads the card as it then stands.
        let ended = task.free_if_left(named, &state.evidence_of(&task).at(now));
        let evidence = state.evidence_of(&task);
        let hold = Hold::of(&task, &evidence.at(now));
        let held = hold.holder_lease().cloned();
        // A lease held by somebody the card does not name — a claim made
        // by hand — keeps it as any lease keeps a resource.
        let by_hand: Vec<Lease> = hold
            .leases
            .iter()
            .filter(|l| l.holder != agent && Some(&l.holder) != task.assignee.as_ref())
            .cloned()
            .collect();
        if !by_hand.is_empty() {
            return lease_error(LeaseError::Conflict {
                resource: task_resource(&task),
                held_by: by_hand,
            });
        }
        let from_lane = task.lane_on(&board).slug.clone();
        // What the card waited on, and what the taker says happened.
        let mut unblocked: Option<(String, String)> = None;
        let from = match take_over_from {
            None => {
                if task.assignee.as_ref() == Some(&agent)
                    && held.is_some()
                    && unblock.is_some()
                    && !task.external_blocker.trim().is_empty()
                {
                    // Its own held card that still waits: its holder says
                    // so on the card itself, not by taking it again.
                    return Response::error(
                        ErrorCode::Invalid,
                        "you hold this card: say what it waits on with task update (`--blocker \"\"` clears it)",
                    );
                }
                if task.assignee.as_ref() == Some(&agent) && held.is_some() {
                    // Its own held card: the pull is a renewal, so a
                    // retry after an uncertain reply changes nothing.
                    let lease = match state.take_hold(&task, &agent, &[], now) {
                        Ok(lease) => lease,
                        Err(response) => return *response,
                    };
                    let kind = EventKind::LeaseRenewed {
                        lease: lease.clone(),
                    };
                    task.updated_at = now;
                    if let Some(error) = state.commit_task(
                        &task,
                        Some(agent),
                        Some(lease.clone()),
                        Vec::new(),
                        vec![kind],
                        Vec::new(),
                    ) {
                        return error;
                    }
                    return state.card_detail(task, Some(lease));
                }
                // A card that waits on an open card is not taken yet.
                if !task.blocked_by.is_empty() {
                    let cards = state.project_cards(&task.project).unwrap_or_default();
                    let open: Vec<String> = cards
                        .iter()
                        .filter(|t| task.blocked_by.contains(&t.id) && t.open())
                        .map(Task::handle)
                        .collect();
                    if !open.is_empty() {
                        return Response::Error {
                            code: ErrorCode::Conflict,
                            message: format!("the card waits on {}", open.join(", ")),
                            details: Some(serde_json::json!({ "blocked_by": open })),
                        };
                    }
                }
                // What the card waited on off the board has happened, says
                // whoever takes it: any agent of the card's project, since
                // the one that filed it is a session that ends. Cleared on
                // this copy only; nothing is kept unless the pull is.
                if let Some(reason) = unblock {
                    if record.project.as_ref().map(ProjectRef::id).as_ref() != Some(&task.project)
                    {
                        return Response::error(
                            ErrorCode::Forbidden,
                            "an agent says a card's wait is over in its own project",
                        );
                    }
                    match task.unblock(reason, &evidence.at(now)) {
                        Ok(was) => unblocked = Some((was, reason.trim().to_owned())),
                        Err(error) => return refused_with(error, Some((&hold, Lapse::Hint))),
                    }
                }
                if let Err(error) = task.pull(&agent, &board, named, &evidence.at(now), now) {
                    return refused_with(error, Some((&hold, Lapse::Hint)));
                }
                None
            }
            Some(named) => {
                let from = match state.resolve(named) {
                    Ok(id) => id,
                    Err(response) => return *response,
                };
                // The hold is live, or the card names somebody else, or
                // sits where a take-over does not apply: refused, without
                // the lapsed hint a plain pull is given.
                if let Err(error) = task.take_over(&agent, &from, &evidence.at(now), now) {
                    return refused_with(error, Some((&hold, Lapse::Quiet)));
                }
                Some(from)
            }
        }
        .or(ended);
        if task.rank.is_empty() || task.lane.as_deref() != Some(from_lane.as_str()) {
            let cards = state.project_cards(&task.project).unwrap_or_default();
            let lane = task.lane_on(&board).slug.clone();
            task.rank = rank_last(&cards, &board, &lane, &task.id);
        }
        let lease = match state.take_hold(&task, &agent, &[], now) {
            Ok(lease) => lease,
            Err(response) => return *response,
        };
        let mut kinds = vec![
            EventKind::LeaseClaimed {
                lease: lease.clone(),
            },
            EventKind::TaskPulled {
                task: task.id.clone(),
                project: task.project.clone(),
                agent: agent.clone(),
                from: from.clone(),
                lease: lease.id.clone(),
            },
        ];
        let entry = TaskEntry::new(
            &task,
            agent.as_str(),
            TaskAction::Pulled {
                lane: task.lane.clone().unwrap_or_default(),
                from: from.map(|f| f.to_string()),
            },
            now,
        );
        let mut documents = vec![entry_doc(&entry)];
        let mut journal = Vec::new();
        // A wait declared over is kept where the next reader looks: on the
        // card, as a comment with what it waited on and what happened; in
        // the journal; and as an event. All of it with the pull, or none.
        if let Some((was, reason)) = unblocked {
            let body = format!(
                "Took the card and said its wait is over.\nIt waited on: {was}\nWhat happened: {reason}"
            );
            let comment = match Comment::new(&task, agent.as_str(), &body, None, now) {
                Ok(comment) => comment,
                Err(error) => return refused(error),
            };
            documents.push(comment_doc(&comment));
            documents.push(entry_doc(&TaskEntry::new(
                &task,
                agent.as_str(),
                TaskAction::Commented {
                    comment: comment.id.clone(),
                },
                now,
            )));
            kinds.push(EventKind::TaskCommented {
                task: task.id.clone(),
                project: task.project.clone(),
                by: agent.to_string(),
                comment: comment.id.clone(),
            });
            journal.extend(state.plain_entry(
                &record,
                JournalKind::Note,
                format!(
                    "took {} and said its wait is over: it waited on \"{}\"; {reason}",
                    task.handle(),
                    agentdocker_core::memory::headline(&was)
                ),
                SummarySource::Synthesised,
            ));
            kinds.push(EventKind::TaskUnblocked {
                task: task.id.clone(),
                project: task.project.clone(),
                by: agent.to_string(),
                was,
                reason,
            });
        }
        if let Some(error) = state.commit_task_journaled(
            &task,
            Some(agent),
            Some(lease.clone()),
            Vec::new(),
            kinds,
            documents,
            journal,
        ) {
            return error;
        }
        state.card_detail(task, Some(lease))
    }

    /// An agent's change to a card it holds requires the hold to be
    /// live while the card is being worked: a lapsed lease is told so,
    /// and the card is pulled again by name before it moves. A card that
    /// has ended, or waits, holds no lease to lapse. The person needs no
    /// hold.
    fn agent_hold(
        state: &State,
        task: &Task,
        actor: &Actor,
        now: DateTime<Utc>,
    ) -> Result<(), Box<Response>> {
        if actor.human {
            return Ok(());
        }
        // The caller's own claim, whatever else holds a lease on the card.
        let hold = Hold::of(task, &state.evidence_of(task).at(now));
        let holder = AgentId::from(actor.id.clone());
        if hold.lapsed() == Some(&holder) {
            return Err(Box::new(hold_lapsed(task, &hold)));
        }
        Ok(())
    }

    /// The leases a card's new state ends: whoever it named and no
    /// longer does, and everybody's once it leaves the working columns
    /// or the board — a hand's old holder, a release, done, archived.
    fn holds_ended(state: &State, before: &Task, after: &Task) -> Vec<Lease> {
        let working = after.column.working() && after.archived_at.is_none();
        state
            .task_holds(before)
            .into_iter()
            .filter(|l| !working || Some(&l.holder) != after.assignee.as_ref())
            .collect()
    }

    pub(super) fn task_move(
        self: &Arc<Self>,
        reference: &str,
        task: &str,
        args: TaskMoveArgs<'_>,
    ) -> Response {
        let TaskMoveArgs {
            column,
            to,
            after,
            before,
            comment,
        } = args;
        let mut state = lock(&self.state);
        let actor = match state.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        state.expire_leases_at(now);
        let mut task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        // Anybody in the card's project moves it, whoever holds it; an
        // agent of another project does not.
        if !actor.human && actor.project.as_ref() != Some(&task.project) {
            return Response::error(
                ErrorCode::Forbidden,
                "an agent moves cards in its own project",
            );
        }
        if let Err(response) = Self::agent_hold(&state, &task, &actor, now) {
            return *response;
        }
        let board = match state.board_of(&task) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        let neighbour = |state: &mut State, words: Option<&str>| match words {
            Some(words) => state.resolve_task(words).map(Some),
            None => Ok(None),
        };
        let after = match neighbour(&mut state, after) {
            Ok(card) => card,
            Err(response) => return *response,
        };
        let before_card = match neighbour(&mut state, before) {
            Ok(card) => card,
            Err(response) => return *response,
        };
        // Where to: a lane named, a category, or beside a card named.
        let lane = match (to, column, after.as_ref().or(before_card.as_ref())) {
            (Some(words), _, _) => match board.resolve(words) {
                Ok(lane) => lane.clone(),
                Err(error) => return *board_error(error),
            },
            (None, Some(column), _) => match board.first(column) {
                Some(lane) => lane.clone(),
                None => {
                    return *board_error(board::BoardError::NoLane {
                        asked: column.as_str().to_owned(),
                        lanes: board.lanes.iter().map(|l| l.slug.clone()).collect(),
                    });
                }
            },
            (None, None, Some(beside)) => board.lane_of(beside).clone(),
            (None, None, None) => {
                return Response::error(
                    ErrorCode::Invalid,
                    "say where: a lane, or a card to sit beside",
                );
            }
        };
        let previous = task.clone();
        let from_lane = previous.lane_on(&board).slug.clone();
        let moved = match task.move_to(&actor.id, actor.human, &lane, now) {
            Ok(moved) => moved,
            Err(error) => return refused(error),
        };
        // Its place in the lane: beside the card named, else the end of a
        // lane it has just come into.
        let cards = state.project_cards(&task.project).unwrap_or_default();
        let order: Vec<&Task> = in_lane(&cards, &board, &lane.slug)
            .into_iter()
            .filter(|t| t.id != task.id)
            .collect();
        let rank_now = if let Some(after) = &after {
            let at = order.iter().position(|t| t.id == after.id);
            let next = at.and_then(|i| order.get(i + 1)).map(|t| t.rank.as_str());
            Some(rank::between(Some(after.rank.as_str()), next))
        } else if let Some(before) = &before_card {
            let at = order.iter().position(|t| t.id == before.id);
            let previous = at
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| order.get(i))
                .map(|t| t.rank.as_str());
            Some(rank::between(previous, Some(before.rank.as_str())))
        } else if moved || task.rank.is_empty() {
            Some(rank_last(&cards, &board, &lane.slug, &task.id))
        } else {
            None
        };
        let reranked = rank_now.as_ref().is_some_and(|r| *r != task.rank);
        if let Some(rank) = rank_now {
            task.rank = rank;
        }
        let words = comment.map(str::trim).filter(|c| !c.is_empty());
        if !moved && !reranked && words.is_none() {
            // Where it was asked to go is where it is: nothing changes.
            return Response::Task { task };
        }
        if reranked || moved {
            task.updated_at = now;
        }
        let released = Self::holds_ended(&state, &previous, &task);
        let mut kinds = Vec::new();
        let mut documents = Vec::new();
        if moved || reranked {
            kinds.push(EventKind::TaskMoved {
                task: task.id.clone(),
                project: task.project.clone(),
                by: actor.id.clone(),
                column: lane.category,
                lane: Some(lane.slug.clone()),
            });
        }
        if moved {
            documents.push(entry_doc(&TaskEntry::new(
                &task,
                &actor.id,
                TaskAction::Moved {
                    from: from_lane.clone(),
                    to: lane.slug.clone(),
                },
                now,
            )));
        }
        if let Some(words) = words {
            let note = match Comment::new(&task, &actor.id, words, None, now) {
                Ok(note) => note,
                Err(error) => return refused(error),
            };
            kinds.push(EventKind::TaskCommented {
                task: task.id.clone(),
                project: task.project.clone(),
                by: actor.id.clone(),
                comment: note.id.clone(),
            });
            documents.push(entry_doc(&TaskEntry::new(
                &task,
                &actor.id,
                TaskAction::Commented {
                    comment: note.id.clone(),
                },
                now,
            )));
            documents.push(comment_doc(&note));
        }
        kinds.extend(released.iter().map(|lease| EventKind::LeaseReleased {
            lease: lease.clone(),
        }));
        if let Some(error) = state.commit_task(&task, None, None, released, kinds, documents) {
            return error;
        }
        // Somebody else moved a card an agent held, or sent it back: the
        // agent hears where it went and why.
        if moved
            && let Some(holder) = previous.assignee.clone()
            && holder.as_str() != actor.id
        {
            let mut text = format!("{} {} → {}", task.handle(), task.title, lane.name);
            if let Some(words) = words {
                text.push_str(&format!(": {words}"));
            }
            state.tell_holder(&actor.id, &holder, &task, text);
        }
        // Rules on the lane it came into act on it now.
        let starts = if moved {
            state.rules_on_enter(&task, &lane.slug)
        } else {
            Vec::new()
        };
        drop(state);
        self.spawn_starts(starts);
        Response::Task { task }
    }

    pub(super) fn task_update(
        self: &Arc<Self>,
        reference: &str,
        task: &str,
        change: TaskChange,
    ) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        state.expire_leases_at(now);
        let mut task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        if let Err(response) = Self::agent_hold(&state, &task, &actor, now) {
            return *response;
        }
        // An edit made against an older reading never writes over a newer one.
        if change
            .expected_updated_at
            .is_some_and(|seen| seen != task.updated_at)
        {
            return Response::error(
                ErrorCode::Conflict,
                format!(
                    "{} changed since it was read (it was updated at {}); read it again and redo the edit",
                    if task.key.is_empty() {
                        task.id.as_str()
                    } else {
                        task.key.as_str()
                    },
                    task.updated_at.to_rfc3339()
                ),
            );
        }
        // A holder named by id, name or prefix, or `me`; the empty string
        // takes the card away from whoever holds it.
        let assignee = match change.assignee.as_deref().map(str::trim) {
            None => None,
            Some("") | Some("none") => Some(None),
            Some("me") if !actor.human => Some(Some(AgentId::from(actor.id.clone()))),
            Some(who) => match state.resolve(who) {
                Ok(id) => Some(Some(id)),
                Err(response) => return *response,
            },
        };
        let size = match change.size.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(words) => match agentdocker_core::Size::parse(words) {
                Some(size) => Some(Some(size)),
                None => return Response::error(ErrorCode::Invalid, "a size is s, m or l"),
            },
        };
        let due = match change.due.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(words) => match chrono::NaiveDate::parse_from_str(words, "%Y-%m-%d") {
                Ok(day) => Some(Some(day)),
                Err(_) => return Response::error(ErrorCode::Invalid, "a due day is YYYY-MM-DD"),
            },
        };
        let (parent, blocked_by) = if change.parent.is_some() || change.blocked_by.is_some() {
            let cards = match state.project_cards(&task.project) {
                Ok(cards) => cards,
                Err(response) => return *response,
            };
            let parent_words = change.parent.as_deref();
            let blocked = change.blocked_by.clone().unwrap_or_default();
            let (parent, blockers) = match state.card_edges(
                &task.id,
                &cards,
                parent_words.or(task.parent.as_ref().map(TaskId::as_str)),
                &if change.blocked_by.is_some() {
                    blocked
                } else {
                    task.blocked_by.iter().map(TaskId::to_string).collect()
                },
            ) {
                Ok(edges) => edges,
                Err(response) => return *response,
            };
            (
                change.parent.as_ref().map(|words| {
                    if words.trim().is_empty() {
                        None
                    } else {
                        parent
                    }
                }),
                change.blocked_by.as_ref().map(|_| blockers),
            )
        } else {
            (None, None)
        };
        let new_tags = match change.tags.as_deref() {
            Some(tags) => match state.tags_for(&task.project, &actor, tags, now) {
                Ok(docs) => docs,
                Err(response) => return *response,
            },
            None => Vec::new(),
        };
        let plan = match change.plan.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(words) => match state.resolve_plan(&task.project, words) {
                Ok(plan) => Some(Some(plan.id)),
                Err(response) => return *response,
            },
        };
        let previous = task.clone();
        let fields = match task.update(
            &actor.id,
            actor.human,
            TaskEdit {
                title: change.title.as_deref(),
                acceptance: change.acceptance.as_deref(),
                description: change.description.as_deref(),
                assignee,
                links: change.links,
                priority: change.priority,
                size,
                due,
                external_blocker: change.external_blocker.as_deref(),
                parent,
                blocked_by,
                tags: change.tags,
                plan,
            },
            now,
        ) {
            Ok(fields) => fields,
            Err(error) => return refused(error),
        };
        if fields.is_empty() {
            return Response::Task { task };
        }
        let released = Self::holds_ended(&state, &previous, &task);
        // A hand to a running agent is its hold from now: the person's
        // confirmed reassignment takes the lease for them. Handed to an
        // agent that is not running, the card waits for it to pull by
        // name.
        let handed_to = task
            .assignee
            .clone()
            .filter(|a| previous.assignee.as_ref() != Some(a));
        let handed = handed_to.clone().filter(|a| {
            task.column.working()
                && state
                    .registry
                    .get(a)
                    .is_some_and(|r| r.status.is_live() && !super::humans::is_human(r))
        });
        let claimed = match handed.as_ref() {
            Some(holder) => match state.take_hold(&task, holder, &released, now) {
                Ok(lease) => Some(lease),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut kinds = vec![EventKind::TaskUpdated {
            task: task.id.clone(),
            project: task.project.clone(),
            by: actor.id.clone(),
            fields: fields.iter().map(|f| (*f).to_owned()).collect(),
        }];
        kinds.extend(released.iter().map(|lease| EventKind::LeaseReleased {
            lease: lease.clone(),
        }));
        if let Some(lease) = &claimed {
            kinds.push(EventKind::LeaseClaimed {
                lease: lease.clone(),
            });
        }
        let mut documents = vec![entry_doc(&TaskEntry::new(
            &task,
            &actor.id,
            TaskAction::Updated {
                fields: fields.iter().map(|f| (*f).to_owned()).collect(),
            },
            now,
        ))];
        documents.extend(new_tags);
        if fields.contains(&"assignee") {
            documents.push(entry_doc(&TaskEntry::new(
                &task,
                &actor.id,
                TaskAction::Assigned {
                    to: task.assignee.as_ref().map(ToString::to_string),
                },
                now,
            )));
        }
        if let Some(error) = state.commit_task(&task, handed, claimed, released, kinds, documents) {
            return error;
        }
        // The person handed it to an agent: the agent hears so.
        if actor.human
            && let Some(holder) = handed_to
        {
            let text = format!("{} {} is yours", task.handle(), task.title);
            state.tell_holder(&actor.id, &holder, &task, text);
        }
        Response::Task { task }
    }

    /// Attach a pull request to a card, or take it off
    /// ([`Task::pull_request`]), holding that no other card of the
    /// project carries it, archived ones included.
    pub(super) fn task_pull_request(
        self: &Arc<Self>,
        reference: &str,
        task: &str,
        url: &str,
        remove: bool,
    ) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        state.expire_leases_at(now);
        let mut task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        if let Err(response) = Self::agent_hold(&state, &task, &actor, now) {
            return *response;
        }
        // Whether the change is the caller's to make comes before what
        // another card carries, which only then is said.
        match task.pull_request(&actor.id, actor.human, url, remove, now) {
            Ok(true) => {}
            Ok(false) => return Response::Task { task },
            Err(error) => return refused(error),
        }
        if !remove {
            let named = PullRequestUrl::parse(url).expect("just read");
            let cards = match state.project_cards(&task.project) {
                Ok(cards) => cards,
                Err(response) => return *response,
            };
            if let Some(other) = cards
                .iter()
                .find(|other| other.id != task.id && other.carries(&named))
            {
                return pull_request_elsewhere(&state, url, other);
            }
        }
        let kinds = vec![EventKind::TaskPullRequestChanged {
            task: task.id.clone(),
            project: task.project.clone(),
            by: actor.id.clone(),
            url: url.to_owned(),
            added: !remove,
        }];
        let documents = vec![entry_doc(&TaskEntry::new(
            &task,
            &actor.id,
            TaskAction::Updated {
                fields: vec!["pull_requests".to_owned()],
            },
            now,
        ))];
        if let Some(error) = state.commit_task(&task, None, None, Vec::new(), kinds, documents) {
            return error;
        }
        Response::Task { task }
    }

    pub(super) fn task_archive(self: &Arc<Self>, reference: &str, task: &str) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        state.expire_leases_at(now);
        let mut task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        if let Err(response) = Self::agent_hold(&state, &task, &actor, now) {
            return *response;
        }
        let already = task.archived_at.is_some();
        let before = task.clone();
        if let Err(error) = task.archive(&actor.id, actor.human, now) {
            return refused(error);
        }
        if already {
            return Response::Ok;
        }
        let released = Self::holds_ended(&state, &before, &task);
        let mut kinds = vec![EventKind::TaskArchived {
            task: task.id.clone(),
            project: task.project.clone(),
            by: actor.id.clone(),
        }];
        kinds.extend(released.iter().map(|lease| EventKind::LeaseReleased {
            lease: lease.clone(),
        }));
        let entry = TaskEntry::new(&task, &actor.id, TaskAction::Archived, now);
        if let Some(error) =
            state.commit_task(&task, None, None, released, kinds, vec![entry_doc(&entry)])
        {
            return error;
        }
        Response::Ok
    }

    pub(super) fn task_unarchive(self: &Arc<Self>, reference: &str, task: &str) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(reference) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let now = Utc::now();
        let mut task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        let was = task.archived_at.is_some();
        if let Err(error) = task.unarchive(actor.human, now) {
            return refused(error);
        }
        if !was {
            return Response::Task { task };
        }
        let kinds = vec![EventKind::TaskUnarchived {
            task: task.id.clone(),
            project: task.project.clone(),
            by: actor.id.clone(),
        }];
        let entry = TaskEntry::new(&task, &actor.id, TaskAction::Unarchived, now);
        if let Some(error) = state.commit_task(
            &task,
            None,
            None,
            Vec::new(),
            kinds,
            vec![entry_doc(&entry)],
        ) {
            return error;
        }
        Response::Task { task }
    }

    /// Every card in a lane off the board, the person's to do.
    pub(super) async fn task_archive_lane(
        self: &Arc<Self>,
        from: &str,
        project: Option<&str>,
        board_selector: Option<&str>,
        lane: &str,
    ) -> Response {
        let named = match project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let actor = match state.actor(from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if !actor.human {
            return refused(TaskError::NotYours);
        }
        let Some(project) = named.or(actor.project.clone()) else {
            return Response::error(ErrorCode::Invalid, "name the project");
        };
        let board = match state.project_board(&project, board_selector) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        let lane = match board.resolve(lane) {
            Ok(lane) => lane.clone(),
            Err(error) => return *board_error(error),
        };
        let cards = match state.project_cards(&project) {
            Ok(cards) => cards,
            Err(response) => return *response,
        };
        let now = Utc::now();
        state.expire_leases_at(now);
        let going: Vec<Task> = in_lane(&cards, &board, &lane.slug)
            .into_iter()
            .cloned()
            .collect();
        if going.is_empty() {
            return Response::Archived { count: 0 };
        }
        let mut kinds = Vec::new();
        let mut documents = Vec::new();
        let mut released = Vec::new();
        let mut archived = Vec::new();
        for card in going {
            let mut task = card.clone();
            if task.archive(&actor.id, true, now).is_err() {
                continue;
            }
            released.extend(Self::holds_ended(&state, &card, &task));
            kinds.push(EventKind::TaskArchived {
                task: task.id.clone(),
                project: task.project.clone(),
                by: actor.id.clone(),
            });
            documents.push(entry_doc(&TaskEntry::new(
                &task,
                &actor.id,
                TaskAction::Archived,
                now,
            )));
            archived.push(task);
        }
        kinds.extend(released.iter().map(|lease| EventKind::LeaseReleased {
            lease: lease.clone(),
        }));
        for task in archived.iter().skip(1) {
            documents.push(doc(DOCUMENT, task.id.to_string(), task));
        }
        let count = archived.len();
        if let Some(error) = state.commit_task(&archived[0], None, None, released, kinds, documents)
        {
            return error;
        }
        Response::Archived { count }
    }

    pub(super) fn task_get(self: &Arc<Self>, task: &str) -> Response {
        let mut state = lock(&self.state);
        let task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        state.card_detail(task, None)
    }

    /// Words on a card, from an agent or the person; a reply hangs under
    /// the comment it answers, one level deep. The person's words reach
    /// the agent holding the card.
    pub(super) fn task_comment(
        self: &Arc<Self>,
        from: &str,
        task: &str,
        body: &str,
        reply_to: Option<&str>,
    ) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let task = match state.resolve_task(task) {
            Ok(task) => task,
            Err(response) => return *response,
        };
        let reply_to = match reply_to.map(str::trim).filter(|r| !r.is_empty()) {
            Some(id) => {
                let thread = state.card_comments(&task.id);
                match thread.iter().find(|c| c.id.as_str() == id) {
                    // One level: a reply to a reply hangs under its root.
                    Some(found) => Some(found.reply_to.clone().unwrap_or_else(|| found.id.clone())),
                    None => {
                        return Response::error(
                            ErrorCode::NotFound,
                            format!("no comment {id} on the card"),
                        );
                    }
                }
            }
            None => None,
        };
        let now = Utc::now();
        let comment = match Comment::new(&task, &actor.id, body, reply_to, now) {
            Ok(comment) => comment,
            Err(error) => return refused(error),
        };
        let mut touched = task.clone();
        touched.updated_at = now;
        let kinds = vec![EventKind::TaskCommented {
            task: task.id.clone(),
            project: task.project.clone(),
            by: actor.id.clone(),
            comment: comment.id.clone(),
        }];
        let documents = vec![
            comment_doc(&comment),
            entry_doc(&TaskEntry::new(
                &task,
                &actor.id,
                TaskAction::Commented {
                    comment: comment.id.clone(),
                },
                now,
            )),
        ];
        if let Some(error) = state.commit_task(&touched, None, None, Vec::new(), kinds, documents) {
            return error;
        }
        if actor.human
            && let Some(holder) = task.assignee.clone()
        {
            let text = format!("{} {}: {}", task.handle(), task.title, comment.body);
            state.tell_holder(&actor.id, &holder, &task, text);
        }
        Response::Comment { comment }
    }

    /// Its author rewrites a comment, or its author or the person deletes
    /// it (`body: None`).
    pub(super) fn task_comment_change(
        self: &Arc<Self>,
        from: &str,
        comment: &str,
        body: Option<&str>,
    ) -> Response {
        let mut state = lock(&self.state);
        let actor = match state.actor(from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if let Some(error) = state.write_failure() {
            return error;
        }
        let found = state.store_read("comment", |store| {
            store.document::<Comment>(COMMENT, comment.trim())
        });
        let Some(Some(mut comment)) = found else {
            return Response::error(ErrorCode::NotFound, format!("no comment {comment}"));
        };
        let now = Utc::now();
        let outcome = match body {
            Some(body) => comment.edit(&actor.id, body, now),
            None => comment.delete(&actor.id, actor.human, now),
        };
        if let Err(error) = outcome {
            return refused(error);
        }
        let kinds = vec![EventKind::TaskCommentChanged {
            task: comment.task.clone(),
            project: comment.project.clone(),
            by: actor.id.clone(),
            comment: comment.id.clone(),
            deleted: body.is_none(),
        }];
        if let Some(error) = state.commit_documents("comment", vec![comment_doc(&comment)], kinds) {
            return error;
        }
        match body {
            Some(_) => Response::Comment { comment },
            None => Response::Ok,
        }
    }

    pub(super) async fn boards(
        self: &Arc<Self>,
        project: Option<&str>,
        agent: Option<&str>,
    ) -> Response {
        let named = match project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let caller = agent
            .and_then(|a| state.actor(a).ok())
            .and_then(|a| a.project);
        let Some(project) = named.or(caller) else {
            return Response::error(ErrorCode::Invalid, "name the project");
        };
        match state.project_boards(&project) {
            Ok(boards) => Response::Boards { boards },
            Err(response) => *response,
        }
    }

    pub(super) async fn board_create(
        self: &Arc<Self>,
        from: &str,
        project: Option<&str>,
        name: &str,
        template: &str,
    ) -> Response {
        let named = match project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let actor = match state.actor(from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if !actor.human {
            return refused(TaskError::NotYours);
        }
        let Some(project) = named.or(actor.project.clone()) else {
            return Response::error(ErrorCode::Invalid, "name the project");
        };
        let boards = match state.project_boards(&project) {
            Ok(boards) => boards,
            Err(response) => return *response,
        };
        let base = board::slug_of(name);
        let mut slug = base.clone();
        let mut n = 2;
        while boards.iter().any(|b| b.slug == slug) {
            slug = format!("{base}-{n}");
            n += 1;
        }
        let prefix = boards
            .iter()
            .find(|b| b.slug == board::MAIN)
            .map(|b| b.key_prefix.clone())
            .unwrap_or_else(|| board::key_prefix(&state.project_name(&project)));
        let board =
            match Board::from_template(project.clone(), &slug, name, template, &prefix, Utc::now())
            {
                Ok(board) => board,
                Err(error) => return *board_error(error),
            };
        let kinds = vec![EventKind::BoardChanged {
            project: project.clone(),
            board: board.slug.clone(),
            by: actor.id.clone(),
        }];
        if let Some(error) = state.commit_documents("board", vec![board_doc(&board)], kinds) {
            return error;
        }
        Response::Board { board }
    }

    pub(super) async fn board_update(
        self: &Arc<Self>,
        from: &str,
        project: Option<&str>,
        selector: &str,
        change: BoardChange,
    ) -> Response {
        let BoardChange {
            name,
            lanes,
            pull_source,
            pull_target,
        } = change;
        let named = match project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let mut state = lock(&self.state);
        let actor = match state.actor(from) {
            Ok(actor) => actor,
            Err(response) => return *response,
        };
        if !actor.human {
            return refused(TaskError::NotYours);
        }
        let Some(project) = named.or(actor.project.clone()) else {
            return Response::error(ErrorCode::Invalid, "name the project");
        };
        let mut board = match state.project_board(&project, Some(selector)) {
            Ok(board) => board,
            Err(response) => return *response,
        };
        if let Some(name) = name {
            board.name = name.trim().to_owned();
        }
        if let Some(lanes) = lanes {
            board.lanes = lanes;
        }
        if let Some(source) = pull_source {
            board.pull_source = source;
        }
        if let Some(target) = pull_target {
            board.pull_target = target;
        }
        board.updated_at = Utc::now();
        if let Err(error) = board.check() {
            return *board_error(error);
        }
        let kinds = vec![EventKind::BoardChanged {
            project: project.clone(),
            board: board.slug.clone(),
            by: actor.id.clone(),
        }];
        if let Some(error) = state.commit_documents("board", vec![board_doc(&board)], kinds) {
            return error;
        }
        Response::Board { board }
    }

    pub(super) async fn tasks(self: &Arc<Self>, query: TaskQuery) -> Response {
        let project = match &query.project {
            Some(selector) => match self.resolve_project(selector).await {
                Ok(id) => Some(id),
                Err(response) => return *response,
            },
            None => None,
        };
        let limit = if query.limit == 0 {
            TASKS_LIMIT
        } else {
            query.limit.min(TASKS_LIMIT_MAX)
        };
        let mut state = lock(&self.state);
        let filtered = query.board.is_some()
            || query.lane.is_some()
            || query.assignee.is_some()
            || query.open
            || query.query.is_some()
            || query.tag.is_some()
            || query.pull_request.is_some();
        if !filtered {
            let page = state.store_read("tasks", |store| {
                store.tasks_page(
                    project.as_ref().map(ProjectId::as_str),
                    query.column.map(|c| c.as_str()),
                    query.archived,
                    query.offset,
                    limit,
                    TASKS_PAGE_BYTES,
                )
            });
            return match page {
                Some((tasks, more)) => {
                    match state.timed_page(tasks, Utc::now(), TASKS_PAGE_BYTES) {
                        Ok((tasks, times, cut)) => Response::Tasks {
                            tasks,
                            more: more || cut,
                            times,
                        },
                        Err(response) => *response,
                    }
                }
                None => state.storage_failure().unwrap_or_else(|| {
                    Response::error(ErrorCode::StorageUnavailable, "the board could not be read")
                }),
            };
        }
        let cards = match &project {
            Some(project) => match state.project_cards(project) {
                Ok(cards) => cards,
                Err(response) => return *response,
            },
            None => state
                .store_read("all cards", |store| store.documents::<Task>(DOCUMENT, None))
                .unwrap_or_default(),
        };
        let board = match (
            &project,
            query
                .board
                .as_deref()
                .or(query.lane.as_ref().map(|_| board::MAIN)),
        ) {
            (Some(project), Some(selector)) => match state.project_board(project, Some(selector)) {
                Ok(board) => Some(board),
                Err(response) => return *response,
            },
            _ => None,
        };
        let lane = match (&board, query.lane.as_deref()) {
            (Some(board), Some(words)) => match board.resolve(words) {
                Ok(lane) => Some(lane.slug.clone()),
                Err(error) => return *board_error(error),
            },
            _ => None,
        };
        let me = query
            .agent
            .as_deref()
            .and_then(|a| state.actor(a).ok())
            .map(|a| a.id);
        let assignee = match query.assignee.as_deref().map(str::trim) {
            None => Holder::Anyone,
            Some("none") | Some("") => Holder::Nobody,
            Some("me") => match &me {
                Some(me) => Holder::One(me.clone()),
                None => {
                    return Response::error(
                        ErrorCode::Invalid,
                        "say who you are to ask for your cards",
                    );
                }
            },
            // The person's cards and their agents': for the person, or a
            // reader who names nobody (as an unsigned answer is the
            // person's). An agent asking means its own, as `me` does.
            Some("mine") => match query.agent.as_deref() {
                None => Holder::Persons,
                Some(reader) => match state.actor(reader) {
                    Ok(actor) if actor.human => Holder::Persons,
                    Ok(actor) => Holder::One(actor.id),
                    Err(response) => return *response,
                },
            },
            Some(who) => match state.resolve(who) {
                Ok(id) => Holder::One(id.to_string()),
                Err(response) => return *response,
            },
        };
        let words = query.query.as_deref().map(str::to_lowercase);
        let tag = query.tag.as_deref().map(agentdocker_core::task::tag_of);
        let pull_request = match query.pull_request.as_deref().map(PullRequestUrl::parse) {
            None => None,
            Some(Ok(named)) => Some(named),
            Some(Err(why)) => return Response::error(ErrorCode::Invalid, why),
        };
        let mut matching: Vec<Task> = cards
            .into_iter()
            // The card that carries a pull request is its card, archived
            // or not.
            .filter(|t| pull_request.as_ref().is_none_or(|named| t.carries(named)))
            .filter(|t| query.archived || pull_request.is_some() || t.archived_at.is_none())
            .filter(|t| !query.open || t.open())
            .filter(|t| query.column.is_none_or(|c| t.column == c))
            .filter(|t| {
                board.as_ref().is_none_or(|b| {
                    t.board.as_deref().unwrap_or(board::MAIN) == b.slug
                        && lane.as_ref().is_none_or(|l| &b.lane_of(t).slug == l)
                })
            })
            .filter(|t| match &assignee {
                Holder::Anyone => true,
                Holder::Nobody => t.assignee.is_none(),
                Holder::One(who) => t.assignee.as_ref().is_some_and(|a| a.as_str() == who),
                // By the holder's record as it stands (a retired id by the
                // record it became); a holder the registry no longer has
                // is nobody's in particular.
                Holder::Persons => t.assignee.as_ref().is_some_and(|a| {
                    let registry = &state.registry;
                    registry
                        .get(registry.canonical_id(a))
                        .is_some_and(AgentRecord::persons)
                }),
            })
            .filter(|t| tag.as_ref().is_none_or(|tag| t.tags.contains(tag)))
            .filter(|t| {
                words.as_ref().is_none_or(|w| {
                    t.key.to_lowercase() == *w
                        || t.title.to_lowercase().contains(w.as_str())
                        || t.description.to_lowercase().contains(w.as_str())
                        || t.acceptance.to_lowercase().contains(w.as_str())
                })
            })
            .collect();
        matching.sort_by(|a, b| {
            Column::CATEGORIES
                .iter()
                .position(|c| *c == a.column)
                .cmp(&Column::CATEGORIES.iter().position(|c| *c == b.column))
                .then(board::order(a, b))
        });
        let mut page = Vec::new();
        let mut more = false;
        let mut size = 0usize;
        for task in matching.into_iter().skip(query.offset) {
            let bytes = serde_json::to_string(&task).map_or(0, |j| j.len());
            if page.len() >= limit || (!page.is_empty() && size + bytes > TASKS_PAGE_BYTES) {
                more = true;
                break;
            }
            size += bytes;
            page.push(task);
        }
        match state.timed_page(page, Utc::now(), TASKS_PAGE_BYTES) {
            Ok((tasks, times, cut)) => Response::Tasks {
                tasks,
                more: more || cut,
                times,
            },
            Err(response) => *response,
        }
    }
}

/// What an update asks to change, as the request says it.
#[derive(Default)]
pub(super) struct TaskChange {
    /// When given, the card must not have changed since this moment.
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub title: Option<String>,
    pub acceptance: Option<String>,
    pub assignee: Option<String>,
    pub links: Option<Vec<agentdocker_core::Link>>,
    pub description: Option<String>,
    pub priority: Option<agentdocker_core::Priority>,
    pub size: Option<String>,
    pub due: Option<String>,
    pub external_blocker: Option<String>,
    pub parent: Option<String>,
    pub blocked_by: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub plan: Option<String>,
}

/// What a listing asks for.
pub(super) struct TaskQuery {
    pub project: Option<String>,
    pub column: Option<Column>,
    pub archived: bool,
    pub offset: usize,
    pub limit: usize,
    pub board: Option<String>,
    pub lane: Option<String>,
    pub assignee: Option<String>,
    pub agent: Option<String>,
    pub open: bool,
    pub query: Option<String>,
    pub tag: Option<String>,
    pub pull_request: Option<String>,
}

/// Whose cards a listing keeps.
enum Holder {
    Anyone,
    Nobody,
    /// This agent's, by id.
    One(String),
    /// The person's and those of the agents they launched
    /// ([`AgentRecord::persons`]).
    Persons,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pull answers the card in full; these tests read the card.
    fn as_card(response: Response) -> Response {
        match response {
            Response::TaskDetail { task, .. } => Response::Task { task },
            other => other,
        }
    }
    use tempfile::TempDir;

    fn open(dir: &TempDir) -> Arc<Daemon> {
        let home = dir.path().to_path_buf();
        Arc::new(Daemon::open(home.clone(), home.join("sock")).unwrap())
    }

    async fn register(daemon: &Arc<Daemon>, name: &str, workdir: &std::path::Path) -> AgentRecord {
        match daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: name.to_owned(),
                    workdir: Some(workdir.to_owned()),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await
        {
            Response::Agent { agent } => agent,
            other => panic!("{other:?}"),
        }
    }

    /// A pull request is on one card of a project at a time, in any
    /// spelling, archived cards included: another card's is refused naming
    /// it, and for an archived one how the person frees it; removal frees
    /// it; each change is one event and attaching one carried is none; a
    /// listing by pull request finds its card, archived or not.
    #[tokio::test]
    async fn a_pull_request_is_on_one_card_of_a_project_at_a_time() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let create = |title: &str| {
            let daemon = daemon.clone();
            let request = Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: title.to_owned(),
                acceptance: String::new(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            };
            async move {
                match daemon.handle(request).await {
                    Response::Task { task } => task,
                    other => panic!("{other:?}"),
                }
            }
        };
        let first = create("Carries it").await;
        let second = create("Wants it").await;
        let pr = |task: &Task, url: &str, remove: bool| {
            daemon.handle(Request::TaskPullRequest {
                agent: HUMAN.to_owned(),
                task: task.id.to_string(),
                url: url.to_owned(),
                remove,
            })
        };
        let carried = |response: Response| match response {
            Response::Task { task } => task
                .pull_requests
                .iter()
                .map(|carried| carried.url.clone())
                .collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        let refusal = |response: Response| match response {
            Response::Error {
                code,
                message,
                details,
            } => (code, message, details.unwrap_or_default()),
            other => panic!("{other:?}"),
        };
        let listed = |url: &str| {
            let request = Request::Tasks {
                project: Some(work.display().to_string()),
                column: None,
                archived: false,
                offset: 0,
                limit: 0,
                board: None,
                lane: None,
                assignee: None,
                agent: None,
                open: false,
                query: None,
                tag: None,
                pull_request: Some(url.to_owned()),
            };
            let daemon = daemon.clone();
            async move {
                match daemon.handle(request).await {
                    Response::Tasks { tasks, .. } => {
                        tasks.into_iter().map(|t| t.id).collect::<Vec<_>>()
                    }
                    other => panic!("{other:?}"),
                }
            }
        };
        let url = "https://github.com/Owner/Repo/pull/608";
        assert_eq!(carried(pr(&first, url, false).await), [url]);
        assert_eq!(
            carried(pr(&first, "https://github.com/owner/repo/pull/608", false).await),
            [url],
            "another spelling of one it carries changes nothing"
        );
        let (code, message, details) =
            refusal(pr(&second, "https://www.github.com/OWNER/repo/pull/608", false).await);
        assert_eq!(code, ErrorCode::Conflict);
        assert!(message.contains(&first.handle()), "{message}");
        assert!(message.contains("--remove"), "{message}");
        assert_eq!(details["archived"], false);
        assert_eq!(
            listed("https://github.com/owner/REPO/pull/608").await,
            std::slice::from_ref(&first.id)
        );
        assert!(
            listed("https://github.com/owner/repo/pull/609")
                .await
                .is_empty()
        );

        // On an archived card it still is, and the refusal says how the
        // person frees it.
        assert!(matches!(
            daemon
                .handle(Request::TaskArchive {
                    agent: HUMAN.to_owned(),
                    task: first.id.to_string(),
                })
                .await,
            Response::Ok
        ));
        let (code, message, details) = refusal(pr(&second, url, false).await);
        assert_eq!(code, ErrorCode::Conflict);
        assert!(message.contains("archived"), "{message}");
        assert!(
            message.contains(&format!("agentdocker task unarchive {}", first.handle())),
            "{message}"
        );
        assert_eq!(details["archived"], true);
        assert_eq!(
            listed(url).await,
            std::slice::from_ref(&first.id),
            "archived or not"
        );
        let (code, _, _) = refusal(pr(&first, url, true).await);
        assert_eq!(code, ErrorCode::Invalid, "an archived card is not changed");

        assert!(!matches!(
            daemon
                .handle(Request::TaskUnarchive {
                    agent: HUMAN.to_owned(),
                    task: first.id.to_string(),
                })
                .await,
            Response::Error { .. }
        ));
        assert!(
            carried(pr(&first, "https://github.com/owner/repo/pull/608", true).await).is_empty()
        );
        assert_eq!(carried(pr(&second, url, false).await), [url], "freed");
        let (code, _, _) = refusal(pr(&second, "https://github.com/o/r/pull/1", true).await);
        assert_eq!(code, ErrorCode::NotFound, "never taken for a removal");
        let (code, _, _) = refusal(pr(&second, "https://github.com/o/r/pull/1/files", false).await);
        assert_eq!(code, ErrorCode::Invalid);
        let (code, _, _) = refusal(
            daemon
                .handle(Request::Tasks {
                    project: Some(work.display().to_string()),
                    column: None,
                    archived: false,
                    offset: 0,
                    limit: 0,
                    board: None,
                    lane: None,
                    assignee: None,
                    agent: None,
                    open: false,
                    query: None,
                    tag: None,
                    pull_request: Some("#608".to_owned()),
                })
                .await,
        );
        assert_eq!(
            code,
            ErrorCode::Invalid,
            "a listing names it by its URL too"
        );

        let changes: Vec<(TaskId, bool)> = daemon
            .recent_events(50)
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::TaskPullRequestChanged {
                    task,
                    url: said,
                    added,
                    ..
                } => {
                    assert!(said.ends_with("/pull/608"), "{said}");
                    Some((task.clone(), *added))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            changes,
            [
                (first.id.clone(), true),
                (first.id.clone(), false),
                (second.id.clone(), true)
            ]
        );
    }

    /// A card's timing is folded from its newest [`TIMING_LINES`] lines that
    /// say where it was: one with more is said incomplete, with no first
    /// pull. A list carries a summary of one stay, a card's detail its
    /// newest [`agentdocker_core::timing::DETAIL_STAYS`], so a long history never outgrows a
    /// frame; a page of cards and summaries is cut at its byte budget; and
    /// a history that cannot be read fails the request, never answered
    /// with times made up for a card with no history.
    #[tokio::test]
    async fn a_cards_timing_is_bounded_and_says_what_it_does_not_show() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let create = |title: &str| {
            let daemon = daemon.clone();
            let request = Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: title.to_owned(),
                acceptance: String::new(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            };
            async move {
                match daemon.handle(request).await {
                    Response::Task { task } => task,
                    other => panic!("{other:?}"),
                }
            }
        };
        let long = create("Moved a great deal").await;
        let short = create("Moved once").await;
        // More lines than are read, back and forth, all before now.
        let start = Utc::now() - chrono::Duration::days(30);
        let lines: Vec<Doc> = (0..=TIMING_LINES)
            .map(|n| {
                let (from, to) = if n % 2 == 0 {
                    ("ready", "backlog")
                } else {
                    ("backlog", "ready")
                };
                entry_doc(&TaskEntry::new(
                    &long,
                    HUMAN,
                    TaskAction::Moved {
                        from: from.to_owned(),
                        to: to.to_owned(),
                    },
                    start + chrono::Duration::seconds(n as i64),
                ))
            })
            .collect();
        lock(&daemon.state)
            .store
            .documents_change(&lines, &[], &[])
            .unwrap();

        let list = || {
            daemon.handle(Request::Tasks {
                project: Some(work.display().to_string()),
                column: None,
                archived: false,
                offset: 0,
                limit: 0,
                board: None,
                lane: None,
                assignee: None,
                agent: None,
                open: false,
                query: None,
                tag: None,
                pull_request: None,
            })
        };
        let response = list().await;
        let size = serde_json::to_vec(&response).unwrap().len();
        let Response::Tasks { tasks, times, .. } = response else {
            panic!("{response:?}");
        };
        assert_eq!(tasks.len(), 2);
        assert!(size < 64 * 1024, "a summary each: {size} bytes");
        let of = |id: &TaskId| times.iter().find(|t| &t.task == id).unwrap().clone();
        let folded = of(&long.id);
        assert!(folded.incomplete, "more lines than were read");
        assert_eq!(folded.pulled_at, None);
        assert_eq!(folded.stays.len(), 1);
        assert!(folded.stays_omitted > 1000, "{}", folded.stays_omitted);
        assert!(!of(&short.id).incomplete, "its whole history was read");

        let Response::TaskDetail { times, .. } = daemon
            .handle(Request::TaskGet {
                task: long.id.to_string(),
            })
            .await
        else {
            panic!("no detail");
        };
        let times = times.unwrap();
        assert_eq!(times.stays.len(), agentdocker_core::timing::DETAIL_STAYS);
        assert!(times.incomplete && times.stays_omitted > 0);

        // A page is cut where its cards and their summaries reach the
        // budget, and says the board goes on; its first card always fits.
        {
            let mut state = lock(&daemon.state);
            let cards = vec![short.clone(), long.clone()];
            let first = serde_json::to_vec(&short).unwrap().len();
            let (kept, summaries, cut) =
                state.timed_page(cards.clone(), Utc::now(), first).unwrap();
            assert_eq!((kept.len(), summaries.len(), cut), (1, 1, true));
            let (kept, _, cut) = state
                .timed_page(cards, Utc::now(), TASKS_PAGE_BYTES)
                .unwrap();
            assert_eq!((kept.len(), cut), (2, false));
        }

        // A history line that cannot be read fails the list.
        let broken = serde_json::json!({
            "id": format!("{}-broken", short.id),
            "task": short.id,
            "project": short.project,
            "at": Utc::now(),
            "by": HUMAN,
            "action": {"kind": "moved"},
        });
        lock(&daemon.state)
            .store
            .documents_change(
                &[(ENTRY, format!("{}-broken", short.id), broken.to_string())],
                &[],
                &[],
            )
            .unwrap();
        assert!(
            matches!(
                list().await,
                Response::Error {
                    code: ErrorCode::StorageUnavailable,
                    ..
                }
            ),
            "never an answer with times made up"
        );
    }

    /// A card nobody holds is taken by an agent that names it, wherever it
    /// sits: from Backlog into the pull target, then closed by its taker;
    /// from Review, where it stays. One held by another live agent, and one
    /// already done, are refused by name too.
    #[tokio::test]
    async fn a_card_nobody_holds_is_taken_by_name_from_any_open_lane() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let alice = register(&daemon, "alice", &work).await;
        let bob = register(&daemon, "bob", &work).await;
        let create = |column: Option<Column>| {
            let daemon = daemon.clone();
            let work = work.clone();
            async move {
                match daemon
                    .handle(Request::TaskCreate {
                        from: HUMAN.to_owned(),
                        project: Some(work.display().to_string()),
                        title: "Merged already".to_owned(),
                        acceptance: "it works".to_owned(),
                        column,
                        links: Vec::new(),
                        board: None,
                        lane: None,
                        description: String::new(),
                        priority: None,
                        size: None,
                        due: None,
                        external_blocker: String::new(),
                        parent: None,
                        blocked_by: Vec::new(),
                        tags: Vec::new(),
                        plan: None,
                    })
                    .await
                {
                    Response::Task { task } => task,
                    other => panic!("{other:?}"),
                }
            }
        };
        let pull = |agent: &str, task: &Task| {
            let daemon = daemon.clone();
            let request = Request::TaskPull {
                agent: agent.to_owned(),
                task: Some(task.id.to_string()),
                take_over_from: None,
                project: None,
                board: None,
                unblock: None,
            };
            async move { as_card(daemon.handle(request).await) }
        };
        let backlog = create(None).await;
        let Response::Task { task: taken } = pull("bob", &backlog).await else {
            panic!("a Backlog card nobody holds, by name")
        };
        assert_eq!(
            (taken.assignee.as_ref(), taken.column),
            (Some(&bob.id), Column::InProgress)
        );
        let Response::Task { task: closed } = daemon
            .handle(Request::TaskMove {
                agent: "bob".to_owned(),
                task: backlog.id.to_string(),
                column: Some(Column::Done),
                to: None,
                after: None,
                before: None,
                comment: Some("merged".to_owned()),
            })
            .await
        else {
            panic!("its taker closes it")
        };
        assert_eq!(closed.column, Column::Done);

        let review = create(Some(Column::Review)).await;
        let Response::Task { task: taken } = pull("alice", &review).await else {
            panic!("a Review card nobody holds, by name")
        };
        assert_eq!(
            (taken.assignee.as_ref(), taken.column),
            (Some(&alice.id), Column::Review)
        );
        for (card, why) in [(&review, "held by alice"), (&backlog, "done")] {
            assert!(
                matches!(
                    pull("bob", card).await,
                    Response::Error {
                        code: ErrorCode::Conflict,
                        ..
                    }
                ),
                "{why}"
            );
        }
    }

    /// The person files a card; two agents pull it and only the first
    /// gets it, the second told who holds it; anybody in the project
    /// moves it on and it stays its holder's, while an agent of another
    /// project cannot; the person can reassign, move back (releasing
    /// it) and archive; the board lists by column, oldest first, and
    /// leaves archived cards out unless asked; it all survives a reopen.
    #[tokio::test]
    async fn a_card_is_pulled_once_and_moved_by_anybody_in_its_project() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let alice = register(&daemon, "alice", &work).await;
        let bob = register(&daemon, "bob", &work).await;
        let Response::Agent { agent: person } = daemon
            .handle(Request::Me {
                workdir: Some(work.clone()),
            })
            .await
        else {
            panic!("the person")
        };
        let project = alice.project.clone().unwrap().id();
        let create = |daemon: &Arc<Daemon>, title: &str, column: Option<Column>| {
            let daemon = daemon.clone();
            let title = title.to_owned();
            let work = work.clone();
            async move {
                match daemon
                    .handle(Request::TaskCreate {
                        from: HUMAN.to_owned(),
                        project: Some(work.display().to_string()),
                        title,
                        acceptance: "it works".to_owned(),
                        column,
                        links: Vec::new(),
                        board: None,
                        lane: None,
                        description: String::new(),
                        priority: None,
                        size: None,
                        due: None,
                        external_blocker: String::new(),
                        parent: None,
                        blocked_by: Vec::new(),
                        tags: Vec::new(),
                        plan: None,
                    })
                    .await
                {
                    Response::Task { task } => task,
                    other => panic!("{other:?}"),
                }
            }
        };
        assert!(matches!(
            daemon
                .handle(Request::TaskCreate {
                    from: HUMAN.to_owned(),
                    project: Some(work.display().to_string()),
                    title: "  ".to_owned(),
                    acceptance: String::new(),
                    column: None,
                    links: Vec::new(),
                    board: None,
                    lane: None,
                    description: String::new(),
                    priority: None,
                    size: None,
                    due: None,
                    external_blocker: String::new(),
                    parent: None,
                    blocked_by: Vec::new(),
                    tags: Vec::new(),
                    plan: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        let first = create(&daemon, "Fix login", Some(Column::Ready)).await;
        let second = create(&daemon, "Write the release notes", None).await;
        // Links: a card is filed with them, checked for their kinds'
        // shapes, and an update replaces them whole or clears them.
        assert!(matches!(
            daemon
                .handle(Request::TaskCreate {
                    from: HUMAN.to_owned(),
                    project: Some(work.display().to_string()),
                    title: "Linked".to_owned(),
                    acceptance: String::new(),
                    column: None,
                    links: vec![agentdocker_core::Link::new(
                        agentdocker_core::LinkKind::Url,
                        "ftp://nope"
                    )],
                    board: None,
                    lane: None,
                    description: String::new(),
                    priority: None,
                    size: None,
                    due: None,
                    external_blocker: String::new(),
                    parent: None,
                    blocked_by: Vec::new(),
                    tags: Vec::new(),
                    plan: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        let links = vec![
            agentdocker_core::Link::parse("pr:#176").unwrap(),
            agentdocker_core::Link::parse("path:crates/core/src/task.rs").unwrap(),
        ];
        let Response::Task { task: linked } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Linked".to_owned(),
                acceptance: String::new(),
                column: None,
                links: links.clone(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed with links")
        };
        assert_eq!(linked.links, links);
        let Response::Task { task: relinked } = daemon
            .handle(Request::TaskUpdate {
                agent: HUMAN.to_owned(),
                task: linked.id.to_string(),
                title: None,
                acceptance: None,
                assignee: None,
                links: Some(vec![
                    agentdocker_core::Link::parse("commit:3fb678f").unwrap(),
                ]),
                description: None,
                priority: None,
                size: None,
                due: None,
                external_blocker: None,
                parent: None,
                blocked_by: None,
                tags: None,
                plan: None,
                expected_updated_at: None,
            })
            .await
        else {
            panic!("relinked")
        };
        assert_eq!(relinked.links.len(), 1);
        assert_eq!(relinked.links[0].to_string(), "commit:3fb678f");
        let Response::Task { task: unlinked } = daemon
            .handle(Request::TaskUpdate {
                agent: HUMAN.to_owned(),
                task: linked.id.to_string(),
                title: None,
                acceptance: None,
                assignee: None,
                links: Some(Vec::new()),
                description: None,
                priority: None,
                size: None,
                due: None,
                external_blocker: None,
                parent: None,
                blocked_by: None,
                tags: None,
                plan: None,
                expected_updated_at: None,
            })
            .await
        else {
            panic!("unlinked")
        };
        assert!(unlinked.links.is_empty());
        assert!(matches!(
            daemon
                .handle(Request::TaskArchive {
                    agent: HUMAN.to_owned(),
                    task: linked.id.to_string(),
                })
                .await,
            Response::Ok
        ));
        // A message carries its links to the reader, and a bad one is
        // refused before it is routed.
        assert!(matches!(
            daemon
                .handle(Request::Send {
                    from: HUMAN.to_owned(),
                    to: "alice".to_owned(),
                    kind: "chat".to_owned(),
                    payload: serde_json::json!({"text": "see"}),
                    reply_to: None,
                    links: vec![agentdocker_core::Link::new(
                        agentdocker_core::LinkKind::Task,
                        "zz"
                    )],
                    idempotency_key: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        let card_link = agentdocker_core::Link::parse(&format!("task:{}", first.id)).unwrap();
        assert!(matches!(
            daemon
                .handle(Request::Send {
                    from: HUMAN.to_owned(),
                    to: "alice".to_owned(),
                    kind: "chat".to_owned(),
                    payload: serde_json::json!({"text": "this one is yours"}),
                    reply_to: None,
                    links: vec![card_link.clone()],
                    idempotency_key: None,
                })
                .await,
            Response::Sent { .. }
        ));
        let Response::Messages { messages } = daemon
            .handle(Request::Inbox {
                agent: "alice".to_owned(),
                drain: false,
            })
            .await
        else {
            panic!("inbox")
        };
        assert!(
            messages
                .iter()
                .any(|m| m.payload["text"] == "this one is yours"
                    && m.links == vec![card_link.clone()]),
            "{messages:?}"
        );
        assert_eq!(
            (first.column, first.created_by.as_str()),
            (Column::Ready, person.id.as_str()),
            "filed by the person's record"
        );
        assert_eq!(second.column, Column::Backlog);
        // A prefix resolves; two agents race for the card.
        let prefix = &first.id.as_str()[..6];
        let Response::Task { task: pulled } = as_card(
            daemon
                .handle(Request::TaskPull {
                    agent: "alice".to_owned(),
                    task: Some(prefix.to_owned()),
                    take_over_from: None,
                    project: None,
                    board: None,
                    unblock: None,
                })
                .await,
        ) else {
            panic!("alice pulls")
        };
        assert_eq!(
            (pulled.assignee.as_ref(), pulled.column),
            (Some(&alice.id), Column::InProgress)
        );
        // The pull is a lease on the card, with its title as the note:
        // `leases` shows who holds which card.
        let Response::Leases { leases } = daemon
            .handle(Request::Leases {
                agent: None,
                resource: Some(format!("task:{}", first.id)),
            })
            .await
        else {
            panic!("leases")
        };
        assert_eq!(
            leases
                .iter()
                .map(|l| (l.holder.clone(), l.note.clone()))
                .collect::<Vec<_>>(),
            vec![(alice.id.clone(), Some("Fix login".to_owned()))]
        );
        match as_card(
            daemon
                .handle(Request::TaskPull {
                    agent: "bob".to_owned(),
                    task: Some(first.id.to_string()),
                    take_over_from: None,
                    project: None,
                    board: None,
                    unblock: None,
                })
                .await,
        ) {
            Response::Error {
                code: ErrorCode::Conflict,
                details,
                ..
            } => assert_eq!(details.unwrap()["assignee"], alice.id.as_str()),
            other => panic!("{other:?}"),
        }
        // Looked for, a Backlog card is not taken: Backlog is the person's.
        assert!(matches!(
            daemon
                .handle(Request::TaskPull {
                    agent: "bob".to_owned(),
                    task: None,
                    take_over_from: None,
                    project: None,
                    board: None,
                    unblock: None,
                })
                .await,
            Response::NothingReady { .. }
        ));
        // The person does not pull; they assign.
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: HUMAN.to_owned(),
                        task: Some(second.id.to_string()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        // Moves: an agent of another project cannot; bob, who does not
        // hold the card, can, and it stays alice's; alice can, the person
        // can.
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let carol = register(&daemon, "carol", &elsewhere).await;
        assert_ne!(
            carol.project.as_ref().map(ProjectRef::id),
            Some(project.clone())
        );
        assert!(matches!(
            daemon
                .handle(Request::TaskMove {
                    agent: "carol".to_owned(),
                    task: first.id.to_string(),
                    column: Some(Column::Review),
                    to: None,
                    after: None,
                    before: None,
                    comment: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        let Response::Task { task: moved_by_bob } = daemon
            .handle(Request::TaskMove {
                agent: "bob".to_owned(),
                task: first.id.to_string(),
                column: Some(Column::Review),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        else {
            panic!("bob moves a card he does not hold")
        };
        assert_eq!(
            (moved_by_bob.assignee.as_ref(), moved_by_bob.column),
            (Some(&alice.id), Column::Review),
            "moved by bob, still alice's"
        );
        let Response::Messages { messages } = daemon
            .handle(Request::Inbox {
                agent: "alice".to_owned(),
                drain: false,
            })
            .await
        else {
            panic!("inbox")
        };
        assert!(
            messages.iter().any(|m| m.kind == "task"
                && m.from == bob.id.as_str()
                && m.payload["text"].as_str().is_some_and(|t| t.contains('→'))),
            "alice is told bob moved her card: {messages:?}"
        );
        let Response::Task { task: reviewed } = daemon
            .handle(Request::TaskMove {
                agent: "alice".to_owned(),
                task: first.id.to_string(),
                column: Some(Column::Review),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        else {
            panic!("alice moves")
        };
        assert_eq!(reviewed.column, Column::Review);
        let Response::Task { task: released } = daemon
            .handle(Request::TaskMove {
                agent: HUMAN.to_owned(),
                task: first.id.to_string(),
                column: Some(Column::Ready),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        else {
            panic!("the person moves")
        };
        assert_eq!((released.assignee, released.column), (None, Column::Ready));
        // The person hands the other card to bob and moves it on.
        let Response::Task { task: handed } = daemon
            .handle(Request::TaskUpdate {
                agent: HUMAN.to_owned(),
                task: second.id.to_string(),
                title: None,
                acceptance: Some("Notes for 0.1.1".to_owned()),
                assignee: Some("bob".to_owned()),
                links: None,
                description: None,
                priority: None,
                size: None,
                due: None,
                external_blocker: None,
                parent: None,
                blocked_by: None,
                tags: None,
                plan: None,
                expected_updated_at: None,
            })
            .await
        else {
            panic!("the person assigns")
        };
        assert_eq!(
            (handed.assignee.as_ref(), handed.acceptance.as_str()),
            (Some(&bob.id), "Notes for 0.1.1")
        );
        // Listed by column, archived left out; a reopen keeps it all.
        let list = |daemon: &Arc<Daemon>, archived: bool| {
            let daemon = daemon.clone();
            let work = work.clone();
            async move {
                match daemon
                    .handle(Request::Tasks {
                        project: Some(work.display().to_string()),
                        column: None,
                        archived,
                        offset: 0,
                        limit: 0,
                        board: None,
                        lane: None,
                        assignee: None,
                        agent: None,
                        open: false,
                        query: None,
                        tag: None,
                        pull_request: None,
                    })
                    .await
                {
                    Response::Tasks {
                        tasks, more: false, ..
                    } => tasks,
                    other => panic!("{other:?}"),
                }
            }
        };
        let board = list(&daemon, false).await;
        assert_eq!(
            board
                .iter()
                .map(|t| (t.column, t.title.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Column::Backlog, "Write the release notes"),
                (Column::Ready, "Fix login")
            ]
        );
        assert!(
            matches!(
                daemon
                    .handle(Request::TaskArchive {
                        agent: "bob".to_owned(),
                        task: second.id.to_string(),
                    })
                    .await,
                Response::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "bob holds it but it is not done"
        );
        assert!(matches!(
            daemon
                .handle(Request::TaskArchive {
                    agent: HUMAN.to_owned(),
                    task: second.id.to_string(),
                })
                .await,
            Response::Ok
        ));
        assert_eq!(list(&daemon, false).await.len(), 1);
        assert_eq!(
            list(&daemon, true).await.len(),
            3,
            "with the archived linked card"
        );
        drop(daemon);
        let daemon = open(&dir);
        let board = list(&daemon, true).await;
        assert_eq!(board.len(), 3);
        assert!(
            board
                .iter()
                .any(|t| t.id == first.id && t.column == Column::Ready && t.assignee.is_none())
        );
        assert!(
            board
                .iter()
                .any(|t| t.id == second.id && t.archived_at.is_some())
        );
        let kinds: Vec<String> = daemon
            .recent_events(30)
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::TaskCreated { .. } => Some("created"),
                EventKind::TaskPulled { .. } => Some("pulled"),
                EventKind::TaskMoved { .. } => Some("moved"),
                EventKind::TaskUpdated { .. } => Some("updated"),
                EventKind::TaskArchived { .. } => Some("archived"),
                _ => None,
            })
            .map(str::to_owned)
            .collect();
        assert_eq!(
            kinds,
            [
                "created", "created", "created", "updated", "updated", "archived", "pulled",
                "moved", "moved", "updated", "archived"
            ]
        );
        let _ = project;
    }

    /// The holding is the lease. While alice holds `task:<id>` bob is
    /// refused and alice's own pull renews; once her lease is gone —
    /// released here, as an exit or expiry would — a plain pull is still
    /// refused (hold lapsed), alice can no longer move the card, and bob
    /// takes it over only by naming her, where it sits, the event saying
    /// from whom. A hand claim on the card by somebody else keeps it like
    /// any lease; the person's moves and hands end and take leases in
    /// the same commit; a failed store writes none of it.
    /// A card its holder moved back to Ready keeps naming them: no other
    /// agent takes it while they live, and once they have ended a named
    /// pull takes it.
    #[tokio::test]
    async fn a_waiting_card_left_by_an_agent_that_ended_is_taken_by_name() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let _alice = register(&daemon, "alice", &work).await;
        let bob = register(&daemon, "bob", &work).await;
        let Response::Task { task } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Port the parser".to_owned(),
                acceptance: "tests pass".to_owned(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed")
        };
        let pull = |who: &str| {
            let request = Request::TaskPull {
                agent: who.to_owned(),
                task: Some(task.id.to_string()),
                take_over_from: None,
                project: None,
                board: None,
                unblock: None,
            };
            let daemon = daemon.clone();
            async move { as_card(daemon.handle(request).await) }
        };
        assert!(matches!(pull("alice").await, Response::Task { .. }));
        assert!(matches!(
            daemon
                .handle(Request::TaskMove {
                    agent: "alice".to_owned(),
                    task: task.id.to_string(),
                    column: Some(Column::Ready),
                    to: None,
                    after: None,
                    before: None,
                    comment: None,
                })
                .await,
            Response::Task { .. }
        ));
        assert!(
            matches!(
                pull("bob").await,
                Response::Error {
                    code: ErrorCode::Conflict,
                    ..
                }
            ),
            "alice still lives"
        );
        daemon
            .handle(Request::Deregister {
                agent: "alice".to_owned(),
            })
            .await;
        let Response::Task { task: taken } = pull("bob").await else {
            panic!("a waiting card left by an agent that ended, by name")
        };
        assert_eq!(
            (taken.assignee.as_ref(), taken.column),
            (Some(&bob.id), Column::InProgress)
        );
    }

    /// A card taken by name from Blocked goes to the pull target, so once
    /// its taker's hold lapses another agent takes it over by name, as any
    /// card in progress.
    #[tokio::test]
    async fn a_card_taken_from_blocked_can_be_taken_over_once_its_hold_lapses() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let alice = register(&daemon, "alice", &work).await;
        let bob = register(&daemon, "bob", &work).await;
        assert!(matches!(
            daemon
                .handle(Request::BoardCreate {
                    from: HUMAN.to_owned(),
                    project: Some(work.display().to_string()),
                    name: "Agents".into(),
                    template: "agents".into(),
                })
                .await,
            Response::Board { .. }
        ));
        let Response::Task { task } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Port the parser".to_owned(),
                acceptance: "tests pass".to_owned(),
                column: Some(Column::Blocked),
                links: Vec::new(),
                board: Some("agents".into()),
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed")
        };
        let pull = |who: &str, from: Option<&str>| {
            let request = Request::TaskPull {
                agent: who.to_owned(),
                task: Some(task.id.to_string()),
                take_over_from: from.map(str::to_owned),
                project: None,
                board: None,
                unblock: None,
            };
            let daemon = daemon.clone();
            async move { as_card(daemon.handle(request).await) }
        };
        let Response::Task { task: taken } = pull("alice", None).await else {
            panic!("a Blocked card nobody holds, by name")
        };
        assert_eq!(
            (taken.assignee.as_ref(), taken.column),
            (Some(&alice.id), Column::InProgress)
        );
        assert!(matches!(
            daemon
                .handle(Request::ReleaseAll {
                    agent: "alice".to_owned(),
                    summary: Some("stepping away".to_owned()),
                    summary_source: Default::default(),
                    only_automatic: false,
                    actor: None,
                })
                .await,
            Response::Leases { .. }
        ));
        let Response::Task { task: taken } = pull("bob", Some("alice")).await else {
            panic!("its lapsed hold is taken over by name")
        };
        assert_eq!(taken.assignee.as_ref(), Some(&bob.id));
    }

    #[tokio::test]
    async fn a_lapsed_hold_is_recovered_by_name_and_the_persons_hands_move_the_lease() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let alice = register(&daemon, "alice", &work).await;
        let bob = register(&daemon, "bob", &work).await;
        let carol = register(&daemon, "carol", &work).await;
        let Response::Task { task } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Port the parser".to_owned(),
                acceptance: "tests pass".to_owned(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed")
        };
        let pull = |daemon: &Arc<Daemon>, who: &str, from: Option<&str>| {
            let daemon = daemon.clone();
            let who = who.to_owned();
            let from = from.map(str::to_owned);
            let id = task.id.to_string();
            async move {
                as_card(
                    daemon
                        .handle(Request::TaskPull {
                            agent: who,
                            task: Some(id),
                            take_over_from: from,
                            project: None,
                            board: None,
                            unblock: None,
                        })
                        .await,
                )
            }
        };
        let holds = |daemon: &Arc<Daemon>| {
            let daemon = daemon.clone();
            let resource = format!("task:{}", task.id);
            async move {
                match daemon
                    .handle(Request::Leases {
                        agent: None,
                        resource: Some(resource),
                    })
                    .await
                {
                    Response::Leases { leases } => {
                        leases.into_iter().map(|l| l.holder).collect::<Vec<_>>()
                    }
                    other => panic!("{other:?}"),
                }
            }
        };
        assert!(matches!(
            pull(&daemon, "alice", None).await,
            Response::Task { .. }
        ));
        assert_eq!(holds(&daemon).await, vec![alice.id.clone()]);
        // Alice's own pull renews; bob's is refused with a live hold.
        assert!(matches!(
            pull(&daemon, "alice", None).await,
            Response::Task { .. }
        ));
        assert_eq!(holds(&daemon).await, vec![alice.id.clone()]);
        match pull(&daemon, "bob", None).await {
            Response::Error {
                code: ErrorCode::Conflict,
                details,
                ..
            } => assert_eq!(details.unwrap()["hold"], "live"),
            other => panic!("{other:?}"),
        }
        // Alice moves it to review, then her lease goes.
        assert!(matches!(
            daemon
                .handle(Request::TaskMove {
                    agent: "alice".to_owned(),
                    task: task.id.to_string(),
                    column: Some(Column::Review),
                    to: None,
                    after: None,
                    before: None,
                    comment: None,
                })
                .await,
            Response::Task { .. }
        ));
        assert!(matches!(
            daemon
                .handle(Request::ReleaseAll {
                    agent: "alice".to_owned(),
                    summary: Some("stepping away".to_owned()),
                    summary_source: Default::default(),
                    only_automatic: false,
                    actor: None,
                })
                .await,
            Response::Leases { .. }
        ));
        assert!(holds(&daemon).await.is_empty());
        // A plain pull is refused and told the hold lapsed, alice's own
        // too: taking it back is a take-over; alice cannot move the card she
        // no longer holds; a wrong name takes nothing.
        for who in ["bob", "alice"] {
            match pull(&daemon, who, None).await {
                Response::Error {
                    code: ErrorCode::Conflict,
                    details,
                    message,
                } => {
                    assert_eq!(details.unwrap()["hold"], "lapsed", "{who}");
                    assert!(message.contains("take_over_from"), "{message}");
                }
                other => panic!("{who}: {other:?}"),
            }
        }
        match daemon
            .handle(Request::TaskMove {
                agent: "alice".to_owned(),
                task: task.id.to_string(),
                column: Some(Column::Done),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        {
            Response::Error {
                code: ErrorCode::Forbidden,
                details,
                ..
            } => assert_eq!(details.unwrap()["hold"], "lapsed"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            pull(&daemon, "bob", Some("carol")).await,
            Response::Error {
                code: ErrorCode::Conflict,
                ..
            }
        ));
        // A claim by hand of the card's lease by carol keeps it from bob.
        let Response::Lease { lease: by_hand } = daemon
            .handle(Request::Claim {
                agent: "carol".to_owned(),
                resource: format!("task:{}", task.id),
                mode: LeaseMode::Exclusive,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await
        else {
            panic!("carol claims by hand")
        };
        match pull(&daemon, "bob", Some("alice")).await {
            Response::Error {
                code: ErrorCode::Conflict,
                message,
                ..
            } => assert!(
                message.contains(carol.id.short()) || message.contains("carol"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            daemon
                .handle(Request::Release {
                    agent: "carol".to_owned(),
                    lease: by_hand.id,
                    summary: None,
                    summary_source: Default::default(),
                })
                .await,
            Response::Lease { .. } | Response::Ok | Response::Leases { .. }
        ));
        // Alice re-takes her own lapsed hold by name, then bob takes it
        // over from her by name, where it sits.
        let Response::Task { task: retaken } = pull(&daemon, "alice", Some("alice")).await else {
            panic!("alice re-takes")
        };
        assert_eq!(retaken.assignee.as_ref(), Some(&alice.id));
        assert_eq!(holds(&daemon).await, vec![alice.id.clone()]);
        assert!(matches!(
            daemon
                .handle(Request::ReleaseAll {
                    agent: "alice".to_owned(),
                    summary: None,
                    summary_source: Default::default(),
                    only_automatic: false,
                    actor: None,
                })
                .await,
            Response::Leases { .. }
        ));
        let Response::Task { task: taken } = pull(&daemon, "bob", Some("alice")).await else {
            panic!("bob takes over")
        };
        assert_eq!(
            (taken.assignee.as_ref(), taken.column),
            (Some(&bob.id), Column::Review)
        );
        assert_eq!(holds(&daemon).await, vec![bob.id.clone()]);
        assert!(
            daemon.recent_events(10).iter().any(|e| matches!(
                &e.kind,
                EventKind::TaskPulled { agent, from: Some(from), .. }
                    if agent == &bob.id && from == &alice.id
            )),
            "the event says from whom"
        );
        // The person hands it to carol: bob's lease ends and carol's
        // begins in the one commit; a move back to Ready ends carol's;
        // done by its holder ends the hold but keeps the name.
        let Response::Task { task: handed } = daemon
            .handle(Request::TaskUpdate {
                agent: HUMAN.to_owned(),
                task: task.id.to_string(),
                title: None,
                acceptance: None,
                assignee: Some("carol".to_owned()),
                links: None,
                description: None,
                priority: None,
                size: None,
                due: None,
                external_blocker: None,
                parent: None,
                blocked_by: None,
                tags: None,
                plan: None,
                expected_updated_at: None,
            })
            .await
        else {
            panic!("handed")
        };
        assert_eq!(handed.assignee.as_ref(), Some(&carol.id));
        assert_eq!(holds(&daemon).await, vec![carol.id.clone()]);
        assert!(matches!(
            daemon
                .handle(Request::TaskMove {
                    agent: HUMAN.to_owned(),
                    task: task.id.to_string(),
                    column: Some(Column::Ready),
                    to: None,
                    after: None,
                    before: None,
                    comment: None,
                })
                .await,
            Response::Task { .. }
        ));
        assert!(holds(&daemon).await.is_empty(), "released with the move");
        assert!(matches!(
            pull(&daemon, "carol", None).await,
            Response::Task { .. }
        ));
        let Response::Task { task: done } = daemon
            .handle(Request::TaskMove {
                agent: "carol".to_owned(),
                task: task.id.to_string(),
                column: Some(Column::Done),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        else {
            panic!("done")
        };
        assert_eq!(
            (done.assignee.as_ref(), done.column),
            (Some(&carol.id), Column::Done)
        );
        assert!(holds(&daemon).await.is_empty(), "done ends the hold");
        // A shared claim on the card by hand is no hold: carol, whose
        // exclusive hold ended with Done, cannot move the card on the
        // strength of it, and is told the hold lapsed.
        assert!(matches!(
            daemon
                .handle(Request::TaskMove {
                    agent: HUMAN.to_owned(),
                    task: task.id.to_string(),
                    column: Some(Column::Review),
                    to: None,
                    after: None,
                    before: None,
                    comment: None,
                })
                .await,
            Response::Task { .. }
        ));
        let Response::Lease { lease: shared } = daemon
            .handle(Request::Claim {
                agent: "carol".to_owned(),
                resource: format!("task:{}", task.id),
                mode: LeaseMode::Shared,
                amount: None,
                ttl_secs: 60,
                note: None,
                wait_secs: 0,
                priority: 0,
                automatic: false,
                actor: None,
                fresh: false,
            })
            .await
        else {
            panic!("carol claims shared by hand")
        };
        match daemon
            .handle(Request::TaskMove {
                agent: "carol".to_owned(),
                task: task.id.to_string(),
                column: Some(Column::Done),
                to: None,
                after: None,
                before: None,
                comment: None,
            })
            .await
        {
            Response::Error {
                code: ErrorCode::Forbidden,
                details,
                ..
            } => assert_eq!(details.unwrap()["hold"], "lapsed"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            daemon
                .handle(Request::Release {
                    agent: "carol".to_owned(),
                    lease: shared.id,
                    summary: None,
                    summary_source: Default::default(),
                })
                .await,
            Response::Lease { .. } | Response::Ok | Response::Leases { .. }
        ));
    }

    /// A transition is one commit: when the store fails in the middle of
    /// a pull — the card and the lease written, the pull's event refused
    /// — nothing of it survives a reopen: the card is as it was, no lease
    /// is held, no event was announced, and the daemon said so. The
    /// same pull behind a coordinator fence is refused as transferring
    /// and writes nothing.
    #[tokio::test]
    async fn a_pull_the_store_fails_midway_or_a_fence_refuses_leaves_nothing_behind() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bob = register(&daemon, "bob", &work).await;
        let Response::Task { task } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Port the parser".to_owned(),
                acceptance: "tests pass".to_owned(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed")
        };
        let resource = task_resource(&task);
        // Behind a fence nothing is written and the caller is told so
        // (the offer itself is announced; the pull must add nothing).
        let seq_before = {
            let mut state = lock(&daemon.state);
            state.offer_transfer(1).unwrap();
            state.next_seq
        };
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: "bob".to_owned(),
                        task: Some(task.id.to_string()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Error {
                code: ErrorCode::Transferring,
                ..
            }
        ));
        {
            let mut state = lock(&daemon.state);
            assert!(state.leases.holders_of(&resource).is_empty());
            assert_eq!(state.next_seq, seq_before);
            assert!(state.abort_transfer("test"));
        }
        // The pull's second event is refused inside the transaction.
        let (seq_before, mut events) = {
            let state = lock(&daemon.state);
            state.store.reject_event_for_test("task_pulled");
            (state.next_seq, state.events.subscribe())
        };
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: "bob".to_owned(),
                        task: Some(task.id.to_string()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        {
            let state = lock(&daemon.state);
            assert!(
                state.leases.holders_of(&resource).is_empty(),
                "no lease in memory"
            );
            assert_eq!(state.next_seq, seq_before, "no sequence spent");
            assert!(state.storage_error.is_some(), "storage failure latched");
        }
        assert!(
            events.try_recv().is_err(),
            "nothing announced for a pull that did not land"
        );
        // Reopened: the card is as filed, nobody holds it, and no
        // lease_claimed or task_pulled was ever stored.
        drop(daemon);
        let daemon = open(&dir);
        let Response::Tasks { tasks: reread, .. } = daemon
            .handle(Request::Tasks {
                project: Some(work.display().to_string()),
                column: None,
                archived: false,
                offset: 0,
                limit: 0,
                board: None,
                lane: None,
                assignee: None,
                agent: None,
                open: false,
                query: None,
                tag: None,
                pull_request: None,
            })
            .await
        else {
            panic!("reread")
        };
        assert_eq!(
            reread
                .iter()
                .map(|t| (t.id.clone(), t.assignee.clone(), t.column))
                .collect::<Vec<_>>(),
            vec![(task.id.clone(), None, Column::Ready)]
        );
        let Response::Leases { leases } = daemon
            .handle(Request::Leases {
                agent: None,
                resource: Some(resource.to_string()),
            })
            .await
        else {
            panic!("leases")
        };
        assert!(leases.is_empty());
        assert!(!daemon.recent_events(50).iter().any(|e| matches!(
            &e.kind,
            EventKind::TaskPulled { .. } | EventKind::LeaseClaimed { .. }
        )));
        // And the pull lands once the store is back.
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: bob.id.to_string(),
                        task: Some(task.id.to_string()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Task { .. }
        ));
    }

    /// The preflight: once storage has failed, a pull is refused before
    /// anything is attempted and no lease appears in memory.
    #[tokio::test]
    async fn a_pull_after_a_storage_failure_is_refused_before_it_starts() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        register(&daemon, "bob", &work).await;
        let Response::Task { task } = daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "Port the parser".to_owned(),
                acceptance: "tests pass".to_owned(),
                column: Some(Column::Ready),
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        else {
            panic!("filed")
        };
        {
            let mut state = lock(&daemon.state);
            state.storage_error = Some("disk gone".to_owned());
        }
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: "bob".to_owned(),
                        task: Some(task.id.to_string()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        {
            let state = lock(&daemon.state);
            assert!(state.leases.holders_of(&task_resource(&task)).is_empty());
        }
    }

    /// A batch's cards name each other by ref before any is stored: a
    /// parent and a blocker resolve within the batch, and a loop through
    /// them is refused. A card in another project is never an edge: it is
    /// refused, so a pull cannot pass by a blocker it cannot see.
    #[tokio::test]
    async fn batch_refs_resolve_in_the_batch_and_edges_stay_in_the_project() {
        use agentdocker_core::protocol::BatchCard;
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        let worker = register(&daemon, "worker", &alpha).await;
        register(&daemon, "other", &beta).await;
        let card =
            |reference: &str, title: &str, parent: Option<&str>, blocked: &[&str]| BatchCard {
                reference: Some(reference.into()),
                title: title.into(),
                parent: parent.map(str::to_owned),
                blocked_by: blocked.iter().map(|b| (*b).to_owned()).collect(),
                ..BatchCard::default()
            };
        let file = |project: &std::path::Path, cards: Vec<BatchCard>| Request::TaskCreateMany {
            from: HUMAN.into(),
            project: Some(project.display().to_string()),
            board: None,
            lane: Some("ready".into()),
            tags: Vec::new(),
            cards,
        };
        let Response::TaskBatch { tasks, refs } = daemon
            .handle(file(
                &alpha,
                vec![
                    card("parent", "Parent", None, &[]),
                    card("first", "First", Some("parent"), &[]),
                    card("second", "Second", Some("parent"), &["first"]),
                ],
            ))
            .await
        else {
            panic!("a batch with refs files")
        };
        assert_eq!(refs.len(), 3);
        let id_of = |title: &str| tasks.iter().find(|t| t.title == title).unwrap().id.clone();
        let second = tasks.iter().find(|t| t.title == "Second").unwrap();
        assert_eq!(second.parent, Some(id_of("Parent")));
        assert_eq!(second.blocked_by, [id_of("First")]);
        // A loop through the batch is refused, and nothing is filed.
        assert!(matches!(
            daemon
                .handle(file(
                    &alpha,
                    vec![card("a", "A", None, &["b"]), card("b", "B", None, &["a"]),],
                ))
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
        // Another project's card is no blocker here.
        let Response::TaskBatch { tasks: theirs, .. } = daemon
            .handle(file(&beta, vec![card("x", "Elsewhere", None, &[])]))
            .await
        else {
            panic!()
        };
        let foreign = theirs[0].id.to_string();
        let refused = daemon
            .handle(file(&alpha, vec![card("y", "Depends", None, &[&foreign])]))
            .await;
        assert!(
            matches!(&refused, Response::Error { code: ErrorCode::Invalid, message, .. } if message.contains("no card of this project")),
            "{refused:?}"
        );
        assert!(matches!(
            daemon
                .handle(Request::TaskUpdate {
                    agent: HUMAN.into(),
                    task: id_of("Parent").to_string(),
                    title: None,
                    acceptance: None,
                    assignee: None,
                    links: None,
                    description: None,
                    priority: None,
                    size: None,
                    due: None,
                    external_blocker: None,
                    parent: None,
                    blocked_by: Some(vec![foreign.clone()]),
                    tags: None,
                    plan: None,
                    expected_updated_at: None,
                })
                .await,
            Response::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ));
        let _ = worker;
    }

    /// The board is read a page at a time and says when it goes on; a
    /// lookup by prefix reads two cards, not the board; and when storage
    /// has failed neither pretends the board is empty.
    #[tokio::test]
    async fn the_board_is_paged_and_a_failed_store_is_not_an_empty_board() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let alice = register(&daemon, "alice", &work).await;
        for (i, column) in [Column::Done, Column::Backlog, Column::Ready]
            .into_iter()
            .enumerate()
        {
            assert!(matches!(
                daemon
                    .handle(Request::TaskCreate {
                        from: HUMAN.to_owned(),
                        project: Some(work.display().to_string()),
                        title: format!("card {i}"),
                        acceptance: "x".repeat(agentdocker_core::task::ACCEPTANCE_CHARS),
                        column: Some(column),
                        links: Vec::new(),
                        board: None,
                        lane: None,
                        description: String::new(),
                        priority: None,
                        size: None,
                        due: None,
                        external_blocker: String::new(),
                        parent: None,
                        blocked_by: Vec::new(),
                        tags: Vec::new(),
                        plan: None,
                    })
                    .await,
                Response::Task { .. }
            ));
        }
        let list = |offset: usize, limit: usize, column: Option<Column>| {
            let daemon = daemon.clone();
            let work = work.clone();
            async move {
                daemon
                    .handle(Request::Tasks {
                        project: Some(work.display().to_string()),
                        column,
                        archived: false,
                        offset,
                        limit,
                        board: None,
                        lane: None,
                        assignee: None,
                        agent: None,
                        open: false,
                        query: None,
                        tag: None,
                        pull_request: None,
                    })
                    .await
            }
        };
        match list(0, 2, None).await {
            Response::Tasks { tasks, more, .. } => {
                assert!(more, "the board goes on");
                assert_eq!(
                    tasks.iter().map(|t| t.column).collect::<Vec<_>>(),
                    [Column::Backlog, Column::Ready],
                    "Backlog to Done, so Done is what a short page leaves out"
                );
            }
            other => panic!("{other:?}"),
        }
        // The next page starts where the last said it went on.
        match list(2, 2, None).await {
            Response::Tasks { tasks, more, .. } => {
                assert_eq!(
                    (tasks.iter().map(|t| t.column).collect::<Vec<_>>(), more),
                    (vec![Column::Done], false)
                );
            }
            other => panic!("{other:?}"),
        }
        match list(0, 2, Some(Column::Done)).await {
            Response::Tasks { tasks, more, .. } => {
                assert_eq!((tasks.len(), more), (1, false));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            list(0, 0, None).await,
            Response::Tasks { more: false, .. }
        ));
        // A page is bounded in bytes too: three long cards do not fit a
        // small budget together, and a page still holds one.
        {
            let state = lock(&daemon.state);
            let (page, more) = state
                .store
                .tasks_page(None, None, false, 0, 100, 1)
                .unwrap();
            assert_eq!((page.len(), more), (1, true));
            let (page, more) = state
                .store
                .tasks_page(None, None, false, 1, 100, 6_000)
                .unwrap();
            assert_eq!(
                (page.len(), more),
                (1, true),
                "one long card per small page"
            );
        }
        {
            let mut state = lock(&daemon.state);
            state.storage_error = Some("disk gone".to_owned());
        }
        assert!(matches!(
            list(0, 0, None).await,
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
        assert!(matches!(
            as_card(
                daemon
                    .handle(Request::TaskPull {
                        agent: alice.id.to_string(),
                        task: Some("abc".to_owned()),
                        take_over_from: None,
                        project: None,
                        board: None,
                        unblock: None,
                    })
                    .await
            ),
            Response::Error {
                code: ErrorCode::StorageUnavailable,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_edit_against_an_older_reading_is_a_conflict() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        register(&daemon, "alice", &work).await;
        daemon
            .handle(Request::Me {
                workdir: Some(work.clone()),
            })
            .await;
        let card = match daemon
            .handle(Request::TaskCreate {
                from: HUMAN.to_owned(),
                project: Some(work.display().to_string()),
                title: "first title".to_owned(),
                acceptance: "it works".to_owned(),
                column: None,
                links: Vec::new(),
                board: None,
                lane: None,
                description: String::new(),
                priority: None,
                size: None,
                due: None,
                external_blocker: String::new(),
                parent: None,
                blocked_by: Vec::new(),
                tags: Vec::new(),
                plan: None,
            })
            .await
        {
            Response::Task { task } => task,
            other => panic!("{other:?}"),
        };
        let edit = |title: &str, seen: Option<chrono::DateTime<Utc>>| Request::TaskUpdate {
            agent: HUMAN.into(),
            task: card.id.to_string(),
            title: Some(title.into()),
            acceptance: None,
            assignee: None,
            links: None,
            description: None,
            priority: None,
            size: None,
            due: None,
            external_blocker: None,
            parent: None,
            blocked_by: None,
            tags: None,
            plan: None,
            expected_updated_at: seen,
        };
        let edited = match daemon
            .handle(edit("second title", Some(card.updated_at)))
            .await
        {
            Response::Task { task } => task,
            other => panic!("{other:?}"),
        };
        assert_eq!(edited.title, "second title");
        // The same older reading again: the card has changed since.
        match daemon
            .handle(edit("third title", Some(card.updated_at)))
            .await
        {
            Response::Error {
                code: ErrorCode::Conflict,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        // Without a reading, or with the current one, the edit goes through.
        assert!(matches!(
            daemon
                .handle(edit("fourth title", Some(edited.updated_at)))
                .await,
            Response::Task { .. }
        ));
        assert!(matches!(
            daemon.handle(edit("fifth title", None)).await,
            Response::Task { .. }
        ));
    }
}
