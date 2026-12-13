//! A card's hold on a real daemon: each refusal says the claim it found,
//! its lease word where true, and the step past it; lease evidence sits
//! beside the claim and never replaces it.
use super::*;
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

/// A request by its wire form, so a test names only what it sets.
fn request(value: serde_json::Value) -> Request {
    serde_json::from_value(value).unwrap()
}

struct Board {
    daemon: Arc<Daemon>,
    work: std::path::PathBuf,
    _dir: TempDir,
}

impl Board {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Board {
            daemon,
            work,
            _dir: dir,
        }
    }

    async fn agent(&self, name: &str) -> AgentRecord {
        register(&self.daemon, name, &self.work).await
    }

    async fn card(&self, title: &str, column: Column, blocker: &str) -> Task {
        self.card_on(None, title, column, blocker).await
    }

    /// A card on a board of the project's: the main one, or the agents
    /// template's, which has a Blocked lane.
    async fn card_on(
        &self,
        board: Option<&str>,
        title: &str,
        column: Column,
        blocker: &str,
    ) -> Task {
        if board == Some("agents") {
            let made = self
                .ask(serde_json::json!({
                    "op": "board_create",
                    "from": HUMAN,
                    "project": self.work.display().to_string(),
                    "name": "Agents",
                    "template": "agents",
                }))
                .await;
            assert!(
                matches!(made, Response::Board { .. })
                    || matches!(&made, Response::Error { message, .. } if message.contains("already")),
                "{made:?}"
            );
        }
        match self
            .daemon
            .handle(request(serde_json::json!({
                "op": "task_create",
                "from": HUMAN,
                "project": self.work.display().to_string(),
                "board": board,
                "title": title,
                "column": column,
                "external_blocker": blocker,
            })))
            .await
        {
            Response::Task { task } => task,
            other => panic!("{other:?}"),
        }
    }

    async fn ask(&self, value: serde_json::Value) -> Response {
        self.daemon.handle(request(value)).await
    }

    async fn pull(&self, who: &str, task: &Task, from: Option<&str>) -> Response {
        self.ask(serde_json::json!({
            "op": "task_pull",
            "agent": who,
            "task": task.id.to_string(),
            "take_over_from": from,
        }))
        .await
    }

    /// The person moves a card.
    async fn put(&self, who: &str, task: &Task, column: Column) -> Response {
        self.ask(serde_json::json!({
            "op": "task_move",
            "agent": who,
            "task": task.id.to_string(),
            "column": column,
        }))
        .await
    }

    /// The person hands a card to somebody.
    async fn hand(&self, task: &Task, to: &AgentRecord) {
        let handed = self
            .ask(serde_json::json!({
                "op": "task_update",
                "agent": HUMAN,
                "task": task.id.to_string(),
                "assignee": to.id.to_string(),
            }))
            .await;
        assert!(matches!(handed, Response::Task { .. }), "{handed:?}");
    }

    async fn claim(&self, who: &str, task: &Task, mode: &str, actor: Option<&str>) -> Response {
        self.ask(serde_json::json!({
            "op": "claim",
            "agent": who,
            "resource": format!("task:{}", task.id),
            "mode": mode,
            "ttl_secs": 600,
            "actor": actor,
        }))
        .await
    }

    async fn release_all(&self, who: &str) {
        let released = self
            .ask(serde_json::json!({
                "op": "release_all",
                "agent": who,
                "only_automatic": false,
            }))
            .await;
        assert!(matches!(released, Response::Leases { .. }), "{released:?}");
    }

    fn stored(&self, task: &Task) -> Task {
        lock(&self.daemon.state)
            .resolve_task(task.id.as_str())
            .unwrap()
    }

    fn holders(&self, task: &Task) -> Vec<AgentId> {
        let state = lock(&self.daemon.state);
        let mut holders: Vec<AgentId> = state
            .leases
            .holders_of(&task_resource(task))
            .into_iter()
            .map(|lease| lease.holder.clone())
            .collect();
        holders.sort();
        holders
    }
}

/// The refusal's code, message and details, or a panic naming what came.
fn refusal(response: Response) -> (ErrorCode, String, serde_json::Value) {
    match response {
        Response::Error {
            code,
            message,
            details,
        } => (code, message, details.unwrap_or_default()),
        other => panic!("not refused: {other:?}"),
    }
}

/// Every refusal of a held card says what it found and the step past it,
/// keeping `assignee` and `column`, and says `hold` only where it is
/// true, as a lease fact beside the claim: `live` for a live lease of the
/// named holder, `lapsed` for a worked card without one, and nothing for
/// a card that only names somebody without a lease, as here.
#[tokio::test]
async fn a_refusal_says_the_hold_it_found_and_the_step_past_it() {
    let board = Board::new().await;
    let alice = board.agent("alice").await;
    board.agent("bob").await;
    let carol = board.agent("carol").await;
    let task = board.card("Port the parser", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &task, None).await,
        Response::TaskDetail { .. }
    ));

    // Held: live, wait until the lease runs out.
    let (code, message, details) = refusal(board.pull("bob", &task, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["hold"], "live");
    assert_eq!(details["state"], "held");
    assert_eq!(details["holder"], alice.id.as_str());
    assert!(details["until"].is_string(), "{details}");
    assert_eq!(details["step"], "wait");
    assert_eq!(details["assignee"], alice.id.as_str());
    assert_eq!(details["column"], "in_progress");
    assert!(
        message.contains("is held by") && message.contains("wait"),
        "{message}"
    );

    // Lapsed: a plain pull is told to take it over by name.
    board.release_all("alice").await;
    let (code, message, details) = refusal(board.pull("bob", &task, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["hold"], "lapsed");
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["step"], "take_over_from");
    assert!(
        message.contains(&format!("take_over_from naming {}", alice.id)),
        "{message}"
    );
    // A take-over naming the wrong holder: the hold it found, and the step
    // that names the right one.
    let (code, message, details) = refusal(board.pull("bob", &task, Some("carol")).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["holder"], alice.id.as_str());
    assert_eq!(details["step"], "take_over_from");
    assert!(message.contains(alice.id.as_str()), "{message}");
    // Its holder moving it after the lapse: forbidden, as before, with
    // the claim and the step.
    let (code, _, details) = refusal(board.put("alice", &task, Column::Review).await);
    assert_eq!(code, ErrorCode::Forbidden);
    assert_eq!(details["hold"], "lapsed");
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["step"], "take_over_from");

    // Named, waiting, no lease: no longer said to be live.
    let named = board.card("Write the docs", Column::Backlog, "").await;
    board.hand(&named, &carol).await;
    let (code, _, details) = refusal(board.pull("bob", &named, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(details.get("hold").is_none(), "{details}");
    assert_eq!(details["state"], "named");
    assert_eq!(details["holder"], carol.id.as_str());
    assert_eq!(details["step"], "release");
    // The caller's own card outside the source: move it there first.
    let (_, _, details) = refusal(board.pull("carol", &named, None).await);
    assert_eq!(details["step"], "move_to_source");

    // Ended: reopen it first; no lease word.
    let ended = board.card("Ship it", Column::Ready, "").await;
    assert!(matches!(
        board.pull("carol", &ended, None).await,
        Response::TaskDetail { .. }
    ));
    assert!(matches!(
        board.put(HUMAN, &ended, Column::Done).await,
        Response::Task { .. }
    ));
    let (code, _, details) = refusal(board.pull("bob", &ended, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(details.get("hold").is_none(), "{details}");
    assert_eq!(details["state"], "ended");
    assert_eq!(details["step"], "reopen");

    // Archived: invalid, as before, saying so.
    let archived = board.card("Old idea", Column::Backlog, "").await;
    let gone = board
        .ask(serde_json::json!({"op": "task_archive", "agent": HUMAN, "task": archived.id.to_string()}))
        .await;
    assert!(matches!(gone, Response::Ok), "{gone:?}");
    let (code, _, details) = refusal(board.pull("bob", &archived, None).await);
    assert_eq!(code, ErrorCode::Invalid);
    assert_eq!(details["state"], "archived");
    assert_eq!(details["step"], "unarchive");
}

/// A waiting card naming an agent that has ended is taken by name, its
/// wait said over in the same pull, and says whom it was taken from; a
/// Blocked one is not freed so. A lease taken by hand still refuses the
/// pull after the card was freed, and the card stays as it was.
#[tokio::test]
async fn a_card_left_by_an_ended_holder_is_taken_by_name_with_its_wait_said_over() {
    let board = Board::new().await;
    let gone = board.agent("gone").await;
    let bob = board.agent("bob").await;
    board.agent("carol").await;
    let left = board
        .card("Left behind", Column::Backlog, "the vendor")
        .await;
    let blocked = board
        .card_on(Some("agents"), "Stuck", Column::Blocked, "")
        .await;
    assert_eq!(blocked.column, Column::Blocked);
    let leased = board.card("Claimed by hand", Column::Ready, "").await;
    for card in [&left, &blocked, &leased] {
        board.hand(card, &gone).await;
    }
    let ended = board
        .ask(serde_json::json!({"op": "deregister", "agent": "gone"}))
        .await;
    assert!(!matches!(ended, Response::Error { .. }), "{ended:?}");

    let taken = board
        .ask(serde_json::json!({
            "op": "task_pull",
            "agent": "bob",
            "task": left.id.to_string(),
            "unblock": "the vendor shipped",
        }))
        .await;
    let Response::TaskDetail { task, .. } = taken else {
        panic!("{taken:?}")
    };
    assert!(task.external_blocker.is_empty());
    assert_eq!(task.assignee.as_ref(), Some(&bob.id));
    let pulled = board
        .daemon
        .recent_events(50)
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::TaskPulled { task: id, from, .. } if id == left.id => Some(from),
            _ => None,
        })
        .expect("pulled");
    assert_eq!(
        pulled.as_ref(),
        Some(&gone.id),
        "taken from the ended holder"
    );

    // Blocked keeps its holder: a member's move releases it.
    let (code, _, details) = refusal(board.pull("bob", &blocked, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["state"], "named");
    assert_eq!(details["step"], "release");
    assert_eq!(board.stored(&blocked).assignee.as_ref(), Some(&gone.id));

    // Carol's lease by hand refuses bob's pull, and the card, freed only
    // on the pull's own copy, is stored as it was.
    assert!(matches!(
        board.claim("carol", &leased, "exclusive", None).await,
        Response::Lease { .. }
    ));
    let before = board.stored(&leased);
    let (code, message, _) = refusal(board.pull("bob", &leased, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(
        message.contains(&format!("task:{}", before.id)),
        "{message}"
    );
    assert_eq!(board.stored(&leased), before);
}

/// Lease evidence sits beside the claim: another agent's shared lease
/// leaves a lapsed holder lapsed; the caller's own lease never stands in
/// its way; two shared owners are each other's conflict and both a third
/// caller's; a lease of another actor in the caller's session is decided
/// by the lease table, and a refused claim changes nothing.
#[tokio::test]
async fn the_leases_sit_beside_the_claim_and_the_lease_table_decides() {
    let board = Board::new().await;
    let alice = board.agent("alice").await;
    let bob = board.agent("bob").await;
    board.agent("carol").await;

    // Alice's hold lapsed; bob holds a shared lease: alice still may not
    // move it.
    let lapsed = board.card("Lapsed", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &lapsed, None).await,
        Response::TaskDetail { .. }
    ));
    board.release_all("alice").await;
    assert!(matches!(
        board.claim("bob", &lapsed, "shared", None).await,
        Response::Lease { .. }
    ));
    let (code, _, details) = refusal(board.put("alice", &lapsed, Column::Review).await);
    assert_eq!(code, ErrorCode::Forbidden);
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["hold"], "lapsed");

    // An unassigned card under the caller's own lease: pullable.
    let mine = board.card("Mine by hand", Column::Ready, "").await;
    assert!(matches!(
        board.claim("bob", &mine, "exclusive", None).await,
        Response::Lease { .. }
    ));
    assert!(matches!(
        board.pull("bob", &mine, None).await,
        Response::TaskDetail { .. }
    ));
    assert_eq!(board.holders(&mine), std::slice::from_ref(&bob.id));

    // Two shared owners: a third sees both; each sees the other.
    let shared = board.card("Shared", Column::Ready, "").await;
    for who in ["alice", "bob"] {
        assert!(matches!(
            board.claim(who, &shared, "shared", None).await,
            Response::Lease { .. }
        ));
    }
    // The lease table's conflict names each lease in the caller's way.
    let (code, message, _) = refusal(board.pull("carol", &shared, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(
        message.contains(alice.id.short()) && message.contains(bob.id.short()),
        "{message}"
    );
    let (_, message, _) = refusal(board.pull("alice", &shared, None).await);
    assert!(
        message.contains(bob.id.short()) && !message.contains(alice.id.short()),
        "{message}"
    );
    let before = board.stored(&shared);
    assert_eq!(board.holders(&shared).len(), 2, "refusals change no lease");
    assert_eq!(board.stored(&shared), before);

    // An actor's lease in alice's own session is no lease by hand in her
    // way: the pull's check passes it by, as it always has, and the lease
    // table's own rule lets her claim stand beside it.
    let actor = board.card("Actor's", Column::Ready, "").await;
    assert!(matches!(
        board
            .claim("alice", &actor, "exclusive", Some("helper"))
            .await,
        Response::Lease { .. }
    ));
    assert!(matches!(
        board.pull("alice", &actor, None).await,
        Response::TaskDetail { .. }
    ));
    assert!(
        board
            .holders(&actor)
            .iter()
            .all(|holder| holder == &alice.id)
    );
    // Bob is refused by it, as by any lease, and nothing changes.
    let before = board.stored(&actor);
    let (code, message, _) = refusal(board.pull("bob", &actor, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(message.contains(alice.id.short()), "{message}");
    assert_eq!(board.stored(&actor), before);
}

/// A rule start on a card that is not free says the claim it found and the
/// step past it, always `conflict`, as a start has always answered.
#[tokio::test]
async fn a_rule_start_says_the_claim_it_found() {
    let board = Board::new().await;
    let alice = board.agent("alice").await;
    let named = board.card("Named", Column::Ready, "").await;
    board.hand(&named, &alice).await;
    let held = board.card("Held", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &held, None).await,
        Response::TaskDetail { .. }
    ));
    let ended = board.card("Ended", Column::Done, "").await;
    let archived = board.card("Archived", Column::Backlog, "").await;
    assert!(matches!(
        board
            .ask(serde_json::json!({"op": "task_archive", "agent": HUMAN, "task": archived.id.to_string()}))
            .await,
        Response::Ok
    ));
    let refused = |task: &Task| {
        let task = board.stored(task);
        lock(&board.daemon.state)
            .start_refusal(&task)
            .expect("refused")
    };
    // A start's step is the person's: free the card, whatever holds it.
    for (task, state, step) in [
        (&named, "named", "clear_assignment"),
        (&held, "held", "clear_assignment"),
        (&ended, "ended", "reopen"),
        (&archived, "archived", "unarchive"),
    ] {
        let (code, message, details) = refusal(refused(task));
        assert_eq!(code, ErrorCode::Conflict, "{state}");
        assert_eq!(details["state"], state, "{message}");
        assert_eq!(details["step"], step, "{message}");
        assert!(
            message.contains("an agent starts on a card nobody holds"),
            "{message}"
        );
    }
    board.release_all("alice").await;
    let (_, message, details) = refusal(refused(&held));
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["hold"], "lapsed");
    assert_eq!(details["step"], "clear_assignment");
    assert!(message.contains("whose hold has lapsed"), "{message}");
    assert!(!message.contains("take_over_from"), "{message}");
    let free = board.card("Free", Column::Ready, "").await;
    let free = board.stored(&free);
    assert!(lock(&board.daemon.state).start_refusal(&free).is_none());
}

/// The person's start on a card whose hold lapsed is refused with the
/// person's own step; once the person does it — moves the card to a
/// waiting lane — the start is no longer refused for a hold. A pull still
/// gets the take-over.
#[tokio::test]
async fn a_refused_start_names_the_persons_step_and_it_works() {
    let board = Board::new().await;
    board.agent("alice").await;
    board.agent("bob").await;
    let task = board.card("Port the parser", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &task, None).await,
        Response::TaskDetail { .. }
    ));
    board.release_all("alice").await;
    let start = || {
        board.ask(serde_json::json!({
            "op": "task_start",
            "from": HUMAN,
            "task": task.id.to_string(),
            "runtime": "no-such-runtime",
        }))
    };
    let (code, message, details) = refusal(start().await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["state"], "lapsed");
    assert_eq!(details["step"], "clear_assignment");
    assert!(message.contains("waiting lane"), "{message}");
    let (_, _, details) = refusal(board.pull("bob", &task, None).await);
    assert_eq!(
        details["step"], "take_over_from",
        "a pull is still told the take-over"
    );
    assert!(matches!(
        board.put(HUMAN, &task, Column::Ready).await,
        Response::Task { .. }
    ));
    assert_eq!(
        board.stored(&task).assignee,
        None,
        "the person's move freed it"
    );
    let started = start().await;
    assert!(
        !matches!(&started, Response::Error { message, .. } if message.contains("an agent starts on a card nobody holds")),
        "{started:?}"
    );
}

/// `hold` is a lease fact beside the claim, not a part of it: an ended
/// card whose holder took a lease by hand says `ended` and `live`; an
/// archived card still being worked, its hold lapsed, says `archived` and
/// `lapsed` to a take-over naming the wrong holder.
#[tokio::test]
async fn the_lease_word_stands_beside_an_ended_or_archived_claim() {
    let board = Board::new().await;
    board.agent("alice").await;
    board.agent("bob").await;
    board.agent("carol").await;
    let done = board.card("Shipped", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &done, None).await,
        Response::TaskDetail { .. }
    ));
    assert!(matches!(
        board.put(HUMAN, &done, Column::Done).await,
        Response::Task { .. }
    ));
    assert!(matches!(
        board.claim("alice", &done, "exclusive", None).await,
        Response::Lease { .. }
    ));
    let (code, _, details) = refusal(board.pull("bob", &done, None).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["state"], "ended");
    assert_eq!(details["hold"], "live");

    let worked = board.card("Shelved", Column::Ready, "").await;
    assert!(matches!(
        board.pull("alice", &worked, None).await,
        Response::TaskDetail { .. }
    ));
    board.release_all("alice").await;
    let archived = board
        .ask(serde_json::json!({"op": "task_archive", "agent": HUMAN, "task": worked.id.to_string()}))
        .await;
    assert!(matches!(archived, Response::Ok), "{archived:?}");
    let (code, _, details) = refusal(board.pull("bob", &worked, Some("carol")).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert_eq!(details["state"], "archived");
    assert_eq!(details["hold"], "lapsed");
}

/// A pull with no card named picks as it always has: the first card in
/// the source that names nobody, even one a lease taken by hand will then
/// refuse.
#[tokio::test]
async fn a_pull_with_no_card_named_picks_as_before() {
    let board = Board::new().await;
    board.agent("bob").await;
    board.agent("carol").await;
    let first = board.card("First", Column::Ready, "").await;
    board.card("Second", Column::Ready, "").await;
    assert!(matches!(
        board.claim("carol", &first, "exclusive", None).await,
        Response::Lease { .. }
    ));
    let refused = board
        .ask(serde_json::json!({"op": "task_pull", "agent": "bob"}))
        .await;
    let (code, message, _) = refusal(refused);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(message.contains(&format!("task:{}", first.id)), "{message}");
}

#[tokio::test]
async fn writing_needs_one_live_in_progress_hold_even_across_pages() {
    let board = Board::new().await;
    board.agent("editor").await;
    let first = board.card("First", Column::Ready, "").await;
    let second = board.card("Second", Column::Ready, "").await;
    let pulled = board.pull("editor", &first, None).await;
    assert!(matches!(pulled, Response::TaskDetail { .. }), "{pulled:?}");
    let writing = |at| {
        let first = board.stored(&first);
        let mut state = lock(&board.daemon.state);
        state.timed_page(vec![first], at, usize::MAX).unwrap().1[0]
            .work
            .is_some_and(|w| w.writing)
    };
    let claim = |mode: &str| {
        board.ask(serde_json::json!({"op":"claim","agent":"editor","resource":format!("path:{}",board.work.display()),"mode":mode,"ttl_secs":60}))
    };
    assert!(!writing(Utc::now()));
    let lease = claim("exclusive").await;
    assert!(matches!(lease, Response::Lease { .. }), "{lease:?}");
    assert!(writing(Utc::now()));
    assert!(!writing(Utc::now() + chrono::Duration::seconds(61)));
    let pulled = board.pull("editor", &second, None).await;
    assert!(matches!(pulled, Response::TaskDetail { .. }), "{pulled:?}");
    assert!(!writing(Utc::now()));
    board.release_all("editor").await;
    assert!(!writing(Utc::now()));
}

/// Only the board can say a lease and a named agent make a live hold.
#[tokio::test]
async fn activity_shows_only_verified_card_holds_across_projects() {
    let board = Board::new().await;
    let alice = board.agent("alice").await;
    let work = board.work.with_file_name("other");
    std::fs::create_dir(&work).unwrap();
    let bob = register(&board.daemon, "bob", &work).await;
    let Response::Task { task: third } = board
        .ask(serde_json::json!({
            "op":"task_create","from":HUMAN,"project":work.display().to_string(),
            "title":"Other project","column":"ready"
        }))
        .await
    else {
        panic!("other card")
    };
    let first = board.card("First", Column::Ready, "").await;
    let second = board.card("Second", Column::Ready, "").await;
    let named = board.card("Only assigned", Column::Ready, "").await;
    board.hand(&named, &alice).await;
    for (who, card) in [("alice", &second), ("alice", &first), ("bob", &third)] {
        let response = board.pull(who, card, None).await;
        assert!(
            matches!(response, Response::TaskDetail { .. }),
            "{response:?}"
        );
    }
    let read = || async {
        let Response::Activity { activity } = board.daemon.activity(None, None, true).await else {
            panic!("activity unavailable")
        };
        activity
            .into_iter()
            .map(|row| (row.agent, row.held_cards))
            .collect::<HashMap<_, _>>()
    };
    let rows = read().await;
    assert_eq!(
        rows[&alice.id]
            .iter()
            .map(|held| &held.key)
            .collect::<Vec<_>>(),
        [&first.key, &second.key]
    );
    assert_eq!(rows[&bob.id][0].id, third.id);
    let until = rows[&bob.id][0].until;
    assert!(until > Utc::now());
    assert!(
        !lock(&board.daemon.state)
            .held_cards(until)
            .contains_key(&bob.id)
    );
    board.release_all("alice").await;
    assert!(read().await[&alice.id].is_empty());
    // Even a real exclusive lease of someone else's lapsed card is no hold.
    let claimed = board.claim("bob", &first, "exclusive", None).await;
    assert!(matches!(claimed, Response::Lease { .. }), "{claimed:?}");
    assert_eq!(read().await[&bob.id].len(), 1);
    lock(&board.daemon.state).storage_error = Some("injected failure".into());
    assert!(read().await[&bob.id].is_empty());
}

#[tokio::test]
#[ignore = "measure added time under the state lock in release with --nocapture"]
async fn activity_hold_cost() {
    let board = Board::new().await;
    let alice = board.agent("alice").await;
    lock(&board.daemon.state).store.seed_card_history();
    for count in 1..=128 {
        let card = board
            .card(&format!("Card {count}"), Column::Ready, "")
            .await;
        assert!(matches!(
            board.pull("alice", &card, None).await,
            Response::TaskDetail { .. }
        ));
        if !matches!(count, 1 | 8 | 128) {
            continue;
        }
        let state = lock(&board.daemon.state);
        let now = Utc::now();
        let mut times = vec![];
        for _ in 0..110 {
            let start = Instant::now();
            let cards = state.held_cards(now);
            times.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(cards[&alice.id].len(), count);
        }
        let times = &mut times[10..];
        times.sort_by(f64::total_cmp);
        println!(
            "{count} holds, median {:.3} ms p95 {:.3} ms",
            (times[49] + times[50]) / 2.,
            times[94]
        );
    }
}
