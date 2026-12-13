//! Evidence for the visible page only. No Git, review gate calls, writes,
//! or searches through other pages while holding State.
use super::*;
use agentdocker_core::card_state::{self, Held, Work};
use std::collections::BTreeMap;

// A truncated interval list cannot establish uniqueness. Fetch one
// extra row and decline the binding instead of guessing from a prefix.
const LIMIT: usize = 128;

impl State {
    pub(super) fn page_work(
        &mut self,
        tasks: &[Task],
        times: &mut [CardTimes],
        now: DateTime<Utc>,
    ) -> Result<(), Box<Response>> {
        let mut groups = BTreeMap::<(&ProjectId, &AgentId), Vec<usize>>::new();
        for (i, t) in tasks.iter().enumerate() {
            if t.open()
                && let Some(agent) = &t.assignee
                && (times[i].pulled_at.is_some()
                    || self.leases.holders_of(&task_resource(t)).iter().any(|l| {
                        &l.holder == agent && l.mode == LeaseMode::Exclusive && !l.is_expired(now)
                    }))
            {
                groups.entry((&t.project, agent)).or_default().push(i);
            }
        }
        let mut bound = BTreeMap::<_, Vec<_>>::new();
        let mut boards = BTreeMap::new();
        for ((project, agent), indices) in groups {
            let mut live = vec![];
            let mut edits = vec![];
            for l in self.leases.by_holder(agent) {
                if l.mode != LeaseMode::Exclusive || l.is_expired(now) {
                    continue;
                }
                match l.resource.kind() {
                    "task" => live.push(Held {
                        card: TaskId::from(l.resource.value().to_owned()),
                        since: l.held_since(),
                        until: l.expires_at,
                    }),
                    "path" => edits.push(PathBuf::from(l.resource.value())),
                    _ => {}
                }
            }
            if !edits.is_empty()
                && indices
                    .iter()
                    .any(|&i| tasks[i].column == Column::InProgress)
                && self.editing_in(project, agent, &edits)?
            {
                // The second card might not be on this page. Look up only
                // ids named by the holder's leases, never all project cards.
                let mut active = Vec::new();
                for hold in &live {
                    if let Some(card) = self.read_store("held card", |s| {
                        s.document::<Task>(DOCUMENT, hold.card.as_str())
                    })? && card.open()
                        && card.assignee.as_ref() == Some(agent)
                        && card.column == Column::InProgress
                    {
                        active.push(card.id);
                        if active.len() > 1 {
                            break;
                        }
                    }
                }
                if let [only] = active.as_slice()
                    && let Some(&i) = indices.iter().find(|&&i| tasks[i].id == *only)
                {
                    times[i].work = Some(Work {
                        writing: true,
                        ..Work::default()
                    });
                }
            }
            if !self.checkout_reads.values().any(|(p, _)| p == project) {
                continue;
            }
            let start = indices
                .iter()
                .map(|&i| tasks[i].created_at)
                .min()
                .expect("a holder has a card");
            let receipts = self.read_store("card authorship", |s| {
                s.card_receipts(project, agent, start, LIMIT + 1)
            })?;
            if receipts.len() > LIMIT
                || (receipts.is_empty()
                    && !indices.iter().any(|&i| {
                        tasks[i]
                            .links
                            .iter()
                            .any(|l| l.kind == agentdocker_core::LinkKind::Commit)
                    }))
            {
                continue;
            }
            let mut holds =
                self.read_store("card holds", |s| s.card_intervals(agent, start, LIMIT + 1))?;
            if holds.len() > LIMIT {
                continue;
            }
            for h in live {
                if self.read_store("card lease", |s| s.usage_is_card(h.card.as_str()))? {
                    holds.push(h);
                }
            }
            if let std::collections::btree_map::Entry::Vacant(e) = boards.entry(project) {
                e.insert(self.project_boards(project)?);
            }
            for i in indices {
                let t = &tasks[i];
                let Some(board) = boards[project]
                    .iter()
                    .find(|b| b.slug == t.board.as_deref().unwrap_or(board::MAIN))
                else {
                    continue;
                };
                let Some(since) = card_state::cycle(t, board, &times[i]) else {
                    continue;
                };
                let reads = self
                    .checkout_reads
                    .values()
                    .filter_map(|(p, r)| (p == project).then_some(r));
                let Some(binding) = card_state::bind(t, since, now, reads, &receipts, &holds)
                else {
                    continue;
                };
                bound.entry(project).or_default().push((i, binding));
            }
        }
        for (project, bindings) in bound {
            let branches: Vec<_> = bindings.iter().map(|(_, b)| b.branch.as_str()).collect();
            let records =
                self.read_store("card verdicts", |s| s.card_verdicts(project, &branches))?;
            for (i, binding) in bindings {
                times[i]
                    .work
                    .get_or_insert_with(Work::default)
                    .review(binding, &records);
            }
        }
        Ok(())
    }

    // Resolve the most specific physical checkout before checking ownership.
    // A project's root contains linked worktrees owned by other sessions.
    fn editing_in(
        &mut self,
        project: &ProjectId,
        agent: &AgentId,
        edits: &[PathBuf],
    ) -> Result<bool, Box<Response>> {
        let Some(own) = self
            .registry
            .get(agent)
            .filter(|r| r.status.is_live())
            .and_then(|r| r.project.as_ref())
            .filter(|p| p.id() == *project)
            .map(|p| p.dir().to_owned())
        else {
            return Ok(false);
        };
        let mut dirs = self.project_checkout_dirs(project);
        dirs.push(own.clone());
        let roots: std::collections::BTreeSet<_> = edits
            .iter()
            .filter_map(|path| {
                dirs.iter()
                    .filter(|dir| path.starts_with(dir))
                    .max_by_key(|dir| dir.components().count())
            })
            .collect();
        for root in roots {
            if *root == own
                || self
                    .read_store("worktree owner", |store| store.witnessed_worktree(root))?
                    .is_some_and(|wt| wt.project == *project && wt.agent == *agent)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::brief::{CheckoutRead, Standing};
    use chrono::Duration;
    use tempfile::TempDir;

    fn page(state: &mut State, now: DateTime<Utc>, n: usize) -> Vec<Task> {
        let mut docs = vec![];
        let tasks = (0..n)
            .map(|i| {
                let created = now - Duration::seconds(10);
                let column = if i < 8 {
                    Column::Review
                } else if i < 50 {
                    Column::Ready
                } else {
                    Column::Done
                };
                let mut t = Task::new(
                    ProjectId::from("p"),
                    "Work in this project",
                    "",
                    Some(column),
                    HUMAN,
                    vec![],
                    created,
                )
                .unwrap();
                docs.push(entry_doc(&TaskEntry::new(
                    &t,
                    HUMAN,
                    TaskAction::Created {
                        lane: column.as_str().into(),
                    },
                    created,
                )));
                if i < 8 {
                    let holder = format!("author-{i}");
                    let branch = format!("topic/{i}");
                    t.assignee = Some(AgentId::from(holder.clone()));
                    docs.push(entry_doc(&TaskEntry::new(
                        &t,
                        &holder,
                        TaskAction::Pulled {
                            lane: "review".into(),
                            from: None,
                        },
                        created + Duration::seconds(1),
                    )));
                    state
                        .store
                        .seed_card_work(&holder, t.id.as_str(), &branch, now);
                    state.checkout_reads.insert(
                        PathBuf::from(&branch),
                        (
                            t.project.clone(),
                            CheckoutRead::Read {
                                at: now,
                                standing: Standing {
                                    branch: Some(branch),
                                    head: Some("a".repeat(40)),
                                    base: Some("origin/main".into()),
                                    ..Default::default()
                                },
                            },
                        ),
                    );
                }
                docs.push(doc(DOCUMENT, t.id.to_string(), &t));
                t
            })
            .collect();
        for i in 0..if n > 8 { 1900 } else { 1 } {
            let id = format!("verdict-{i}");
            let v = serde_json::json!({"id":id,"seq":i+1,"project":"p","branch":format!("topic/{i}"),"head":"a".repeat(40),"by":"one","by_name":"one","roles":["reviewer"],"verdict":"changes","note":"Please revise","at":now-Duration::seconds(1)});
            docs.push(doc(verdicts::VERDICT, id, &v));
        }
        state.store.documents_change(&docs, &[], &[]).unwrap();
        tasks
    }

    #[test]
    fn page_evidence_is_read_only_and_part_of_the_byte_budget() {
        let dir = TempDir::new().unwrap();
        let daemon = Daemon::open(dir.path().to_owned(), dir.path().join("sock")).unwrap();
        let mut state = lock(&daemon.state);
        let now = Utc::now();
        let tasks = page(&mut state, now, 2);
        let before = (
            state.store.writes_for_test(),
            state.store.max_event_seq().unwrap(),
        );
        let (_, times, cut) = state.timed_page(tasks.clone(), now, usize::MAX).unwrap();
        assert!(!cut);
        assert_eq!(
            times[0].work,
            Some(Work {
                requests: Some(1),
                changes: true,
                writing: false
            })
        );
        assert_eq!(times[1].work.unwrap().requests, Some(0));
        let bytes = tasks
            .iter()
            .zip(&times)
            .map(|(t, s)| {
                serde_json::to_vec(t).unwrap().len() + serde_json::to_vec(s).unwrap().len()
            })
            .sum::<usize>();
        let (cards, times, cut) = state.timed_page(tasks, now, bytes - 1).unwrap();
        assert!(cut && cards.len() == 1 && times.len() == 1);
        assert_eq!(
            before,
            (
                state.store.writes_for_test(),
                state.store.max_event_seq().unwrap()
            )
        );
    }

    #[test]
    #[ignore = "time in the state lock, run in release with --nocapture"]
    fn five_hundred_card_page() {
        use std::time::Instant;
        let dir = TempDir::new().unwrap();
        let daemon = Daemon::open(dir.path().to_owned(), dir.path().join("sock")).unwrap();
        let mut state = lock(&daemon.state);
        let now = Utc::now();
        state.store.seed_card_history();
        let tasks = page(&mut state, now, 500);
        for enriched in [false, true] {
            let mut times = vec![];
            for _ in 0..110 {
                let cards = tasks.clone();
                let start = Instant::now();
                let (cards, summaries, cut) = if enriched {
                    state.timed_page(cards, now, TASKS_PAGE_BYTES).unwrap()
                } else {
                    let times = state.card_times(&cards, now).unwrap();
                    state.fit_page(cards, times, TASKS_PAGE_BYTES).unwrap()
                };
                times.push(start.elapsed().as_secs_f64() * 1000.);
                assert!(!cut && cards.len() == 500);
                assert_eq!(
                    summaries
                        .iter()
                        .filter(|s| s.work.is_some_and(|w| w.changes))
                        .count(),
                    if enriched { 8 } else { 0 }
                );
            }
            let times = &mut times[10..];
            times.sort_by(f64::total_cmp);
            println!(
                "work={enriched} median {:.3} ms p95 {:.3} ms",
                (times[49] + times[50]) / 2.,
                times[94]
            );
        }
    }
}
