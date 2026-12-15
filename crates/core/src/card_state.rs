//! The evidence behind a card's word. A task id in a branch name and a
//! session's own standing say nothing about what is happening to the card.
use crate::{
    AgentId, Board, CardTimes, Column, LinkKind, Task, TaskId,
    gate::{self, Basis, CodeVerdict, GATE_ROLE, Gate, Word},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// Absent when no review can be tied to this work. Zero is a known floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    pub changes: bool,
    pub writing: bool,
}

/// A witnessed commit by this holder in this project.
pub struct Receipt {
    pub branch: String,
    pub commit: String,
    pub basis: Basis,
    pub at: DateTime<Utc>,
}

/// Exclusive card holds for the same holder, including ended ones.
#[derive(Clone)]
pub struct Held {
    pub card: TaskId,
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Binding {
    pub branch: String,
    pub head: String,
    pub since: DateTime<Utc>,
}

/// Only a contiguous history since the last terminal lane can establish
/// which cycle this work belongs to. Called before the stay list is cut.
pub fn cycle(task: &Task, board: &Board, times: &CardTimes) -> Option<DateTime<Utc>> {
    if !task.open() || times.incomplete || times.stays_omitted != 0 {
        return None;
    }
    for stay in times.stays.iter().rev() {
        if stay.unseen_start || stay.unseen_end {
            return None;
        }
        if board.lane(&stay.lane)?.category.terminal() {
            return stay.to;
        }
    }
    Some(task.created_at)
}

/// A board page refreshes older reads before asking for a binding.
pub const CHECKOUT_MAX_AGE: chrono::Duration = chrono::Duration::seconds(60);

/// The caller supplies same-project checkout observations and the complete
/// bounded evidence for this holder. Never resolve two matches by iteration order.
pub fn bind<'a>(
    task: &Task,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
    checkouts: impl Iterator<Item = &'a crate::brief::CheckoutRead>,
    receipts: &[Receipt],
    holds: &[Held],
) -> Option<Binding> {
    let mut links = task.links.iter().filter(|l| l.kind == LinkKind::Commit);
    let linked = links.next().map(|l| l.target.as_str());
    if linked.is_some_and(|h| !gate::full_commit(h)) || links.next().is_some() {
        return None;
    }
    let since = holds
        .iter()
        .filter(|h| h.card == task.id && h.until > start && h.since <= now)
        .map(|h| h.since.max(start))
        .min()?;
    let mut found = None;
    for checkout in checkouts {
        let crate::brief::CheckoutRead::Read { at, standing: s } = checkout else {
            continue;
        };
        let (Some(branch), Some(head), Some(base)) =
            (s.branch.as_deref(), s.head.as_deref(), s.base.as_deref())
        else {
            continue;
        };
        if *at < since
            || *at > now
            || now.signed_duration_since(*at) > CHECKOUT_MAX_AGE
            || !gate::full_commit(head)
            || !gate::branch_name(branch)
            || branch == base
            || base.strip_prefix("origin/") == Some(branch)
            || matches!(branch, "main" | "master" | "develop")
        {
            continue;
        }
        if linked.is_some_and(|link| link != head) {
            continue;
        }
        // A link has no timestamp. After a reopen only a fresh receipt can
        // distinguish a link carried over from the previous cycle.
        let matched = (linked.is_some() && start == task.created_at) || {
            receipts.iter().any(|r| {
                if r.commit != head
                    || r.branch.strip_prefix("refs/heads/") != Some(branch)
                    || !matches!(r.basis, Basis::DaemonCommit | Basis::HookSession)
                    || r.at < since
                    || r.at > *at
                {
                    return false;
                }
                let mut active = holds.iter().filter(|h| h.since <= r.at && r.at < h.until);
                active.next().is_some_and(|h| h.card == task.id) && active.next().is_none()
            })
        };
        if matched {
            if found.is_some() {
                return None;
            }
            found = Some(Binding {
                branch: branch.into(),
                head: head.into(),
                since,
            });
        }
    }
    found
}

impl Work {
    pub fn review(&mut self, work: Binding, records: &[CodeVerdict]) {
        self.review_with_aliases(work, records, &BTreeMap::new());
    }

    pub fn review_with_aliases(
        &mut self,
        work: Binding,
        records: &[CodeVerdict],
        aliases: &BTreeMap<AgentId, AgentId>,
    ) {
        let relevant: Vec<_> = records
            .iter()
            .filter(|v| v.branch == work.branch && v.at >= work.since && v.counts_for(GATE_ROLE))
            .cloned()
            .collect();
        self.requests = Some(
            relevant
                .iter()
                .filter(|v| v.verdict == Word::Changes)
                .count() as u32,
        );
        self.changes = matches!(
            gate::gate_with_aliases(&relevant, &work.branch, &work.head, GATE_ROLE, aliases),
            Gate::Changes { .. }
        );
    }
}

/// Current station, wait, train occupancy and word are independent. In
/// particular an alarm does not override a signal or give a train a rider.
pub fn word(
    task: &Task,
    board: &Board,
    times: Option<&CardTimes>,
    waiting: bool,
    held: bool,
    today: NaiveDate,
) -> String {
    let work = times.and_then(|t| t.work).unwrap_or_default();
    match task.column {
        Column::Blocked => "BLOCKED",
        Column::Cancelled => "CANCELLED",
        Column::Done => "DONE",
        _ if work.changes => "CHANGES",
        _ if task.open() && task.due.is_some_and(|d| d < today) => "OVERDUE",
        _ if waiting => "WAITING",
        Column::Backlog => "BACKLOG",
        Column::Ready => "QUEUED",
        Column::InProgress if !held => "UNHELD",
        Column::InProgress if work.writing => "WRITING",
        Column::InProgress => "WORKING",
        Column::Review => {
            let stays = times.filter(|t| !t.incomplete).map_or(0, |t| {
                t.lanes
                    .iter()
                    .filter(|l| {
                        board
                            .lane(&l.lane)
                            .is_some_and(|lane| lane.category == Column::Review)
                    })
                    .fold(0u32, |n, l| n.saturating_add(l.stays))
            });
            let n = stays.max(work.requests.map_or(0, |n| n.saturating_add(1)));
            if (1..=999).contains(&n) {
                return format!("ROUND {n}");
            }
            "REVIEW"
        }
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentId, Link, ProjectId, TaskAction, TaskEntry,
        brief::{CheckoutRead, Standing},
        timing::card_times,
    };
    use chrono::Duration;

    fn at(n: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + n, 0).unwrap()
    }
    fn card() -> Task {
        Task::new(
            ProjectId::from("p"),
            "Review this",
            "",
            Some(Column::Review),
            "user",
            vec![],
            at(0),
        )
        .unwrap()
    }
    fn read(branch: &str, at: DateTime<Utc>) -> CheckoutRead {
        CheckoutRead::Read {
            at,
            standing: Standing {
                branch: Some(branch.into()),
                head: Some("a".repeat(40)),
                base: Some("origin/trunk".into()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_review_binds_across_lanes_but_a_link_cannot_cross_done() {
        let mut task = card();
        let board = Board::main(task.project.clone(), "p", at(0));
        task.lane_since = Some(at(4));
        let moved = |n, from: &str, to: &str| {
            TaskEntry::new(
                &task,
                "author",
                TaskAction::Moved {
                    from: from.into(),
                    to: to.into(),
                },
                at(n),
            )
        };
        let mut history = vec![
            TaskEntry::new(
                &task,
                "user",
                TaskAction::Created {
                    lane: "ready".into(),
                },
                at(0),
            ),
            TaskEntry::new(
                &task,
                "author",
                TaskAction::Pulled {
                    lane: "in_progress".into(),
                    from: None,
                },
                at(1),
            ),
            moved(4, "in_progress", "review"),
        ];
        let mut holds = vec![Held {
            card: task.id.clone(),
            since: at(1),
            until: at(5),
        }];
        let mut receipts = [Receipt {
            branch: "refs/heads/work".into(),
            commit: "a".repeat(40),
            basis: Basis::HookSession,
            at: at(3),
        }];
        let reads = [read("work", at(9))];
        let start = |task: &Task, history: &[TaskEntry]| {
            cycle(task, &board, &card_times(task, history, true, at(10))).unwrap()
        };
        let first = start(&task, &history);
        assert_eq!(first, at(0));
        assert_eq!(
            bind(&task, first, at(10), reads.iter(), &receipts, &holds)
                .unwrap()
                .since,
            at(1)
        );

        history.extend([
            moved(5, "review", "done"),
            moved(6, "done", "in_progress"),
            moved(8, "in_progress", "review"),
        ]);
        task.links.push(Link::new(LinkKind::Commit, "a".repeat(40)));
        task.lane_since = Some(at(8));
        holds.push(Held {
            card: task.id.clone(),
            since: at(6),
            until: at(9),
        });
        let reopened = start(&task, &history);
        assert_eq!(reopened, at(6));
        assert!(bind(&task, reopened, at(10), reads.iter(), &receipts, &holds).is_none());
        receipts[0].at = at(7);
        assert_eq!(
            bind(&task, reopened, at(10), reads.iter(), &receipts, &holds)
                .unwrap()
                .since,
            at(6)
        );
    }

    #[test]
    fn only_an_exact_unambiguous_head_in_this_cycle_binds() {
        let mut task = card();
        let hold = Held {
            card: task.id.clone(),
            since: at(1),
            until: at(10),
        };
        let other = Held {
            card: card().id,
            ..hold.clone()
        };
        let mut receipt = Receipt {
            branch: "refs/heads/work".into(),
            commit: "a".repeat(40),
            basis: Basis::HookSession,
            at: at(3),
        };
        let reads = [read("work", at(9))];
        let resolve = |task: &Task, r: &Receipt, h: &[Held], reads: &[CheckoutRead], start: i64| {
            bind(
                task,
                at(start),
                at(12),
                reads.iter(),
                std::slice::from_ref(r),
                h,
            )
        };
        let one = std::slice::from_ref(&hold);
        assert_eq!(
            resolve(&task, &receipt, one, &reads, 0).unwrap().since,
            at(1)
        );
        assert!(resolve(&task, &receipt, &[hold.clone(), other], &reads, 0).is_none());
        assert!(
            resolve(
                &task,
                &receipt,
                one,
                &[reads[0].clone(), reads[0].clone()],
                0
            )
            .is_none()
        );
        assert!(resolve(&task, &receipt, one, &reads, 4).is_none());
        assert!(resolve(&task, &receipt, one, &[read("other", at(9))], 0).is_none());
        assert!(resolve(&task, &receipt, one, &[read("work", at(0))], 0).is_none());
        assert!(resolve(&task, &receipt, one, &[CheckoutRead::Unread], 0).is_none());
        assert!(
            bind(
                &task,
                at(0),
                at(70),
                reads.iter(),
                std::slice::from_ref(&receipt),
                one
            )
            .is_none()
        );
        receipt.at = at(10);
        assert!(resolve(&task, &receipt, one, &[read("work", at(11))], 0).is_none());
        receipt.at = at(3);
        receipt.basis = Basis::DaemonCommit;
        assert!(resolve(&task, &receipt, one, &reads, 0).is_some());
        for basis in [Basis::HookOwner, Basis::Unknown] {
            receipt.basis = basis;
            assert!(resolve(&task, &receipt, one, &reads, 0).is_none());
        }
        task.links.push(Link::new(LinkKind::Commit, "a".repeat(40)));
        assert!(resolve(&task, &receipt, one, &reads, 0).is_some());
        assert!(resolve(&task, &receipt, one, &reads, 4).is_none());
        for base in ["main", "trunk"] {
            assert!(resolve(&task, &receipt, one, &[read(base, at(9))], 0).is_none());
        }
        receipt.basis = Basis::HookSession;
        task.links.push(Link::new(LinkKind::Commit, "b".repeat(40)));
        assert!(resolve(&task, &receipt, one, &reads, 0).is_none());
        task.links.remove(0);
        assert!(resolve(&task, &receipt, one, &reads, 0).is_none());
        task.links[0].target = "a".repeat(7);
        assert!(resolve(&task, &receipt, one, &reads, 0).is_none());
        let board = Board::main(task.project.clone(), "p", at(0));
        let times = card_times(&task, &[], false, at(12));
        assert!(cycle(&task, &board, &times).is_none());
        assert_eq!(
            word(&task, &board, Some(&times), false, true, at(0).date_naive()),
            "REVIEW"
        );
    }

    #[test]
    fn review_keeps_the_floor_after_a_pass_and_alarm_precedence_is_independent_of_wait() {
        let mut task = card();
        let board = Board::main(task.project.clone(), "p", at(0));
        let mut times = card_times(&task, &[], false, at(12));
        let binding = || Binding {
            branch: "work".into(),
            head: "a".repeat(40),
            since: at(2),
        };
        let verdict = |by: &str, verdict, n| CodeVerdict {
            id: gate::verdict_id(at(n)),
            seq: n as u64,
            project: ProjectId::from("p"),
            branch: "work".into(),
            head: "a".repeat(40),
            from: None,
            by: AgentId::from(by),
            by_name: by.into(),
            human: false,
            roles: vec![GATE_ROLE.into()],
            runtime: "codex".into(),
            verdict,
            findings: Default::default(),
            findings_presence: Default::default(),
            evidence: None,
            note: String::new(),
            at: at(n),
            superseded: vec![],
        };
        let mut records = vec![
            verdict("old", Word::Changes, 1),
            verdict("one", Word::Changes, 3),
            verdict("two", Word::Pass, 4),
        ];
        let mut work = Work::default();
        work.review(binding(), &records);
        assert_eq!(work.requests, Some(1));
        assert!(work.changes);
        let today = at(12).date_naive();
        let show = |task: &Task, times: &CardTimes, waiting, held| {
            word(task, &board, Some(times), waiting, held, today)
        };
        task.due = Some(today - Duration::days(1));
        times.work = Some(work);
        assert_eq!(show(&task, &times, true, true), "CHANGES");
        task.column = Column::Blocked;
        assert_eq!(show(&task, &times, true, false), "BLOCKED");
        task.column = Column::Done;
        assert_eq!(show(&task, &times, false, false), "DONE");
        task.column = Column::Review;
        records.push(verdict("one", Word::Pass, 5));
        work.review(binding(), &records);
        times.work = Some(work);
        assert_eq!(show(&task, &times, true, true), "OVERDUE");
        task.due = Some(today);
        assert_eq!(show(&task, &times, true, true), "WAITING");
        assert_eq!(show(&task, &times, false, true), "ROUND 2");
        task.assignee = Some(AgentId::from("retired"));
        assert_eq!(show(&task, &times, false, false), "ROUND 2");
        times.work.as_mut().unwrap().requests = Some(999);
        assert_eq!(show(&task, &times, false, true), "REVIEW");
        task.column = Column::InProgress;
        assert_eq!(show(&task, &times, false, true), "WORKING");
        times.work.as_mut().unwrap().writing = true;
        assert_eq!(show(&task, &times, false, true), "WRITING");
        assert_eq!(show(&task, &times, false, false), "UNHELD");
        times.work = None;
        let json = serde_json::to_value(&times).unwrap();
        assert!(json.get("work").is_none());
        assert!(
            serde_json::from_value::<CardTimes>(json)
                .unwrap()
                .work
                .is_none()
        );
    }

    #[test]
    fn review_with_aliases_clears_changes_when_canonical_reviewer_passes_retired_request() {
        let binding = || Binding {
            branch: "work".into(),
            head: "a".repeat(40),
            since: at(2),
        };
        let verdict = |by: &str, verdict, n| CodeVerdict {
            id: gate::verdict_id(at(n)),
            seq: n as u64,
            project: ProjectId::from("p"),
            branch: "work".into(),
            head: "a".repeat(40),
            from: None,
            by: AgentId::from(by),
            by_name: by.into(),
            human: false,
            roles: vec![GATE_ROLE.into()],
            runtime: "claude-code".into(),
            verdict,
            findings: Default::default(),
            findings_presence: Default::default(),
            evidence: None,
            note: String::new(),
            at: at(n),
            superseded: vec![],
        };
        let aliases: BTreeMap<AgentId, AgentId> = [(
            AgentId::from("reviewer-retired"),
            AgentId::from("reviewer-canonical"),
        )]
        .into_iter()
        .collect();
        let records = vec![
            verdict("reviewer-retired", Word::Changes, 3),
            verdict("reviewer-canonical", Word::Pass, 5),
        ];

        let mut without = Work::default();
        without.review(binding(), &records);
        assert_eq!(without.requests, Some(1));
        assert!(without.changes);

        let mut with = Work::default();
        with.review_with_aliases(binding(), &records, &aliases);
        assert_eq!(with.requests, Some(1));
        assert!(!with.changes);
    }
}
