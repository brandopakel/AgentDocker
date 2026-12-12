use super::*;
use agentdocker_core::{
    AgentSpec, AgentStatus, Destination, EventKind, LeaseMode, ProjectRef, ResourceKey,
};
use chrono::Duration;
use serde_json::json;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-09-11T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn record(id: &str) -> AgentRecord {
    let mut record = AgentRecord::new(
        AgentSpec {
            name: id.into(),
            runtime: "claude-code".into(),
            workdir: Some("/fixture/checkout".into()),
            ..Default::default()
        },
        false,
        now(),
    );
    record.id = id.into();
    record.pid = Some(123);
    record.process_started_at = Some(now());
    record.project = Some(ProjectRef::directory("/fixture/checkout"));
    record
        .spec
        .labels
        .insert("session_id".into(), "same-session".into());
    record.status = AgentStatus::Exited { code: Some(0) };
    record.finished_at = Some(now());
    record
}

fn seed(store: &Store) -> (AgentId, AgentId) {
    let a = record("canonical");
    let mut b = record("retired");
    b.spec.labels.remove("session_id");
    store.upsert_agent(&a).unwrap();
    store.upsert_agent(&b).unwrap();
    store
        .conn
        .execute("UPDATE meta SET value='10' WHERE key='schema_version'", [])
        .unwrap();
    (a.id, b.id)
}

fn envelope(id: &str, to: &AgentId) -> Envelope {
    let mut message = Envelope::new(
        "retired",
        Destination::Agent(to.clone()),
        "task",
        json!({"text":"retired", "opaque_agent_reference":"retired"}),
        None,
        now(),
    );
    message.id = id.to_owned().into();
    message
}

fn preview(store: &Store, a: &AgentId, b: &AgentId) -> RepairPreview {
    store
        .repair(a, b, None, now(), |_| {
            panic!("preview must not check or affect processes")
        })
        .unwrap()
}

/// A preview opens the database read-only, where no write transaction
/// can begin; it still produces the plan that apply, opened exclusively,
/// then carries out under a write transaction.
#[test]
fn a_preview_on_a_read_only_open_plans_and_apply_takes_the_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let (a, b) = {
        let store = Store::open(&path).unwrap();
        seed(&store)
    };
    let plan = {
        let inspection = Store::open_repair(&path, false).unwrap();
        assert!(inspection.conn.is_readonly(rusqlite::MAIN_DB).unwrap());
        preview(&inspection, &a, &b)
    };
    assert!(!plan.plan_sha256.is_empty());
    let applying = Store::open_repair(&path, true).unwrap();
    applying
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    let remaining = applying.load_agents().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, a);
}

fn snapshot(store: &Store) -> Vec<Vec<String>> {
    [
        "agents",
        "leases",
        "inbox",
        "documents",
        "events",
        "journal",
        "changes",
    ]
    .iter()
    .map(|table| {
        let mut statement = store
            .conn
            .prepare(&format!("SELECT json FROM {table} ORDER BY json"))
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
    .collect()
}

#[test]
fn repaired_hook_and_mcp_duplicates_preserve_both_provenance_records() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let (a, b) = seed(&store);
    let mut kept = record(a.as_str());
    kept.spec.labels.insert("via".into(), "hook".into());
    let mut retired = record(b.as_str());
    retired.spec.labels.remove("session_id");
    retired.spec.labels.insert("via".into(), "mcp".into());
    store.upsert_agent(&kept).unwrap();
    store.upsert_agent(&retired).unwrap();
    // The role the retired record still holds (`tester`, an open interval)
    // follows the repair, bounded to that record's life: the kept record,
    // registered as `reviewer` an hour ago and never changed since, has no
    // history of its own, and gets its own interval so neither the old
    // role nor the earliest-roles fallback names `tester` for its work.
    let held_at = now() - Duration::hours(2);
    kept.created_at = now() - Duration::hours(1);
    kept.spec.labels.insert(
        agentdocker_core::agent::ROLE_LABEL.into(),
        "reviewer".into(),
    );
    store.upsert_agent(&kept).unwrap();
    // The label change the upsert just kept is not the scenario: a record
    // registered with this role has no role history.
    store
        .conn
        .execute("DELETE FROM usage_holdings WHERE agent=?1", [a.as_str()])
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO usage_holdings (agent,kind,since,until,value) VALUES (?1,'role',?2,NULL,'tester')",
            params![
                b.as_str(),
                (held_at - Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            ],
        )
        .unwrap();
    let before = snapshot(&store);
    let plan = preview(&store, &a, &b);
    assert_eq!(snapshot(&store), before);
    store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    let remaining = store.load_agents().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].spec.labels["via"], "hook");
    let role_at = |at: DateTime<Utc>| store.usage_role_held(a.as_str(), at).unwrap();
    assert_eq!(
        role_at(held_at),
        Some(Some("tester".to_owned())),
        "a delayed response from the retired record's life keeps its role"
    );
    assert_eq!(
        role_at(now() - Duration::minutes(30)),
        Some(Some("reviewer".to_owned())),
        "the kept record's own life, before the repair, is under its own role"
    );
    assert_eq!(
        role_at(now() + Duration::hours(1)),
        Some(Some("reviewer".to_owned())),
        "and so is what it does after the repair"
    );
    assert_eq!(store.usage_role_held(b.as_str(), held_at).unwrap(), None);
    let archive = store
        .document::<Value>("identity_reconciliation", b.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(
        archive["before"]["canonical"],
        serde_json::to_value(kept).unwrap()
    );
    assert_eq!(
        archive["before"]["retired"],
        serde_json::to_value(retired).unwrap()
    );
    assert_eq!(store.identity_aliases().unwrap()[0].canonical, a);
    assert_eq!(
        store.identity_aliases().unwrap()[0].retired_name.as_deref(),
        Some("retired")
    );
    drop(store);
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    assert_eq!(
        store.identity_aliases().unwrap()[0].retired_name.as_deref(),
        Some("retired")
    );
}

#[test]
fn repair_keeps_fifo_payloads_history_and_before_images() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    let first = envelope("first", &b);
    let second = envelope("second", &a);
    store.enqueue(&b, &first, 1000).unwrap();
    store.enqueue(&a, &second, 1000).unwrap();
    store.enqueue(&a, &first, 1000).unwrap(); // identical broadcast copy only
    let project = record("canonical").project.unwrap().id();
    let question = agentdocker_core::Question {
        presentation: None,
        id: "question".to_owned().into(),
        from: b.to_string(),
        to: Destination::Agent("human".into()),
        text: "retired".into(),
        asked_at: now(),
        expires_at: now() + Duration::days(1),
        form: Default::default(),
        stale_since: None,
    };
    store
        .put_document("question", "question", &question)
        .unwrap();
    let reads = vec![ReadMark {
        path: "/fixture/checkout/file".into(),
        at: now(),
        version: "abc".into(),
        head: Some("head".into()),
    }];
    store.put_document("reads", b.as_str(), &reads).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO journal_cursors VALUES (?1,?2,8,?3)",
            params![a.as_str(), project.as_str(), now().to_rfc3339()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO journal_cursors VALUES (?1,?2,3,?3)",
            params![b.as_str(), project.as_str(), now().to_rfc3339()],
        )
        .unwrap();
    for (seq, id) in [(1, &a), (2, &b)] {
        let entry = JournalEntry {
            project: project.clone(),
            seq,
            at: now(),
            agent: Some(id.clone()),
            agent_name: id.to_string(),
            branch: None,
            checkout: None,
            worktree: None,
            kind: agentdocker_core::JournalKind::Note,
            summary: "retired".into(),
            summary_source: agentdocker_core::SummarySource::Explicit,
            resources: vec![],
            paths: vec![],
            paths_total: 0,
            head_before: None,
            head_after: None,
            changes: None,
        };
        store.append_journal(&entry).unwrap();
        store
            .append_change(&Change {
                seq: 0,
                project: project.clone(),
                checkout: None,
                worktree: None,
                path: "file".into(),
                kind: agentdocker_core::ChangeKind::Modified,
                at: now(),
                by: agentdocker_core::Attribution::Agent {
                    agent: id.clone(),
                    lease: "lease".into(),
                    note: None,
                },
                head: None,
            })
            .unwrap();
    }
    let before = snapshot(&store);
    let plan = preview(&store, &a, &b);
    assert!(!plan.applied);
    assert_eq!(snapshot(&store), before);
    let result = store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    assert!(result.applied);
    assert_eq!(store.load_agents().unwrap().len(), 1);
    assert_eq!(
        store.load_inboxes().unwrap()[&a]
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(store.journal_cursor(a.as_str(), &project).unwrap(), Some(3));
    assert_eq!(store.journal_cursor(b.as_str(), &project).unwrap(), None);
    assert_eq!(
        store
            .document::<Vec<ReadMark>>("reads", a.as_str())
            .unwrap(),
        Some(reads)
    );
    let moved = store
        .document::<agentdocker_core::Question>("question", "question")
        .unwrap()
        .unwrap();
    assert_eq!(moved.from, a.as_str());
    assert_eq!(moved.text, "retired");
    for id in [&a, &b] {
        let mut query = JournalQuery::new(project.clone(), 10);
        query.agent = Some(id.clone());
        let history = store.journal(&query).unwrap();
        assert_eq!(
            history
                .iter()
                .map(|e| e.agent.clone().unwrap())
                .collect::<Vec<_>>(),
            vec![a.clone(), b.clone()]
        );
        let changes = store
            .changes(&ChangesQuery {
                project: project.clone(),
                since_seq: None,
                path: None,
                agent: Some(id.clone()),
                limit: 10,
                after: None,
                before_seq: None,
            })
            .unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[1].by.agent(), Some(&b));
    }
    let after = snapshot(&store);
    assert_eq!(before[5..], after[5..], "historical rows are not rewritten");
    let archive = store
        .document::<Value>("identity_reconciliation", b.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(archive["before"]["retired"]["id"], b.as_str());
    assert_eq!(
        archive["before"]["documents"][0]["value"]["from"],
        b.as_str()
    );
    assert!(matches!(
        store.recent_events(1).unwrap()[0].kind,
        EventKind::AgentReconciled { .. }
    ));
    assert!(
        store
            .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| panic!(
                "idempotent"
            ))
            .unwrap()
            .applied
    );
    assert_eq!(
        snapshot(&store),
        after,
        "reapplying must not emit or move anything"
    );
}

#[test]
fn changed_plan_and_failed_commit_leave_all_state_untouched() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    let plan = preview(&store, &a, &b);
    store.enqueue(&b, &envelope("late", &b), 1000).unwrap();
    let before = snapshot(&store);
    let err = store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| {
            panic!("digest first")
        })
        .unwrap_err();
    assert!(err.to_string().contains("changed"));
    assert_eq!(snapshot(&store), before);
    let plan = preview(&store, &a, &b);
    store.conn.execute_batch("CREATE TRIGGER reject_repair BEFORE INSERT ON events BEGIN SELECT RAISE(FAIL,'injected event failure'); END;").unwrap();
    assert!(
        store
            .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
            .is_err()
    );
    assert_eq!(snapshot(&store), before);
    let schema: String = store
        .conn
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(schema, "10", "schema changes roll back too");
    assert_eq!(preview(&store, &a, &b).plan_sha256, plan.plan_sha256);
}

#[test]
fn mismatched_database_keys_cannot_authorize_removing_another_identity() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    store
        .conn
        .execute(
            "UPDATE agents SET id='different-row' WHERE id=?1",
            [b.as_str()],
        )
        .unwrap();
    let before = snapshot(&store);
    let error = store.repair(&a, &b, None, now(), |_| Ok(())).unwrap_err();
    assert!(error.to_string().contains("keys disagree"));
    assert_eq!(snapshot(&store), before);
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT id FROM agents WHERE id='different-row'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "different-row"
    );
}

#[test]
fn repair_refuses_conflicting_copies_capacity_and_unsupported_state() {
    for case in 0..7 {
        let store = Store::in_memory().unwrap();
        let (a, b) = seed(&store);
        match case {
            0 => {
                let first = envelope("same-id", &b);
                let mut second = first.clone();
                second.payload = json!({"text":"different"});
                store.enqueue(&a, &first, 1000).unwrap();
                store.enqueue(&b, &second, 1000).unwrap();
            }
            1 => {
                for i in 0..1001 {
                    let id = if i % 2 == 0 { &a } else { &b };
                    store
                        .enqueue(id, &envelope(&i.to_string(), id), 1000)
                        .unwrap();
                }
            }
            2 => {
                store
                    .put_document("future_kind", "item", &json!({"owner":b}))
                    .unwrap();
            }
            3 => {
                store
                    .put_document("access", "grant", &json!({"agent":a}))
                    .unwrap();
            }
            4 => {
                store
                    .put_document("restore_point", b.as_str(), &json!({}))
                    .unwrap();
            }
            5 => {
                let q = agentdocker_core::Question {
                    presentation: None,
                    id: "q".to_owned().into(),
                    from: b.to_string(),
                    to: Destination::Agent(a.clone()),
                    text: "review".into(),
                    asked_at: now(),
                    expires_at: now() + Duration::days(1),
                    form: Default::default(),
                    stale_since: None,
                };
                store.put_document("question", "q", &q).unwrap();
            }
            _ => {
                store
                    .put_document("future_kind", b.as_str(), &json!({}))
                    .unwrap();
            }
        }
        let before = snapshot(&store);
        assert!(
            store.repair(&a, &b, None, now(), |_| Ok(())).is_err(),
            "case {case}"
        );
        assert_eq!(snapshot(&store), before, "case {case}");
    }
}

#[test]
fn wal_exclusive_maintenance_refuses_idle_connections_and_blocks_new_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let (a, b) = seed(&store);
    let preview_store = Store::open_repair(&path, false).unwrap();
    let plan = preview(&preview_store, &a, &b);
    drop(preview_store);
    assert!(
        Store::open_repair(&path, true).is_err(),
        "idle daemon connection must block repair"
    );
    drop(store);
    let maintenance = Store::open_repair(&path, true).unwrap();
    let contender = crate::sqlite_fixture::open(&path).unwrap();
    contender.busy_timeout(std::time::Duration::ZERO).unwrap();
    assert!(
        contender
            .query_row("SELECT COUNT(*) FROM agents", [], |r| r.get::<_, i64>(0))
            .is_err(),
        "new daemon must not read while maintenance owns the file"
    );
    drop(contender);
    maintenance
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    drop(maintenance);
    let restored = Store::open(&path).unwrap();
    assert_eq!(restored.load_agents().unwrap().len(), 1);
    let daemon =
        crate::Daemon::with_store(tmp.path().into(), tmp.path().join("custom.sock"), restored)
            .unwrap();
    assert_eq!(daemon.resolve(b.as_str()).unwrap(), a);
}

#[test]
fn preview_does_not_change_permissions_contents_or_schema() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let (a, b) = seed(&store);
    drop(store);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let store = Store::open_repair(&path, false).unwrap();
    preview(&store, &a, &b);
    drop(store);
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o644);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn invalid_alias_aborts_before_recovery_and_removal_cleans_valid_routes() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    let plan = preview(&store, &a, &b);
    store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    store
        .delete_agent(
            &a,
            &Event::new(EventKind::AgentRemoved { agent: a.clone() }, now()),
        )
        .unwrap();
    assert!(store.identity_aliases().unwrap().is_empty());
    assert!(
        store
            .document::<Value>("identity_reconciliation", b.as_str())
            .unwrap()
            .is_some()
    );
    // Corrupt aliases must be rejected before recovering a not-yet-spawned job.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let mut managed = record("managed");
    managed.managed = true;
    managed.status = AgentStatus::Created;
    store.upsert_agent(&managed).unwrap();
    store
        .put_document(
            "identity_alias",
            "wrong-key",
            &AgentAlias {
                retired: b,
                canonical: a,
                retired_name: None,
                reconciled_at: now(),
            },
        )
        .unwrap();
    let before = snapshot(&store);
    let err = crate::Daemon::with_store(tmp.path().into(), tmp.path().join("socket"), store)
        .err()
        .unwrap();
    assert!(err.to_string().contains("key disagrees"));
    let store = Store::open(&path).unwrap();
    assert_eq!(snapshot(&store), before);
}

#[test]
fn removal_rolls_back_routes_queue_cursors_and_history_at_every_failure() {
    for table in ["documents", "inbox", "journal_cursors", "agents", "events"] {
        let store = Store::in_memory().unwrap();
        let (a, b) = seed(&store);
        store.enqueue(&b, &envelope("retained", &b), 1000).unwrap();
        let project = record("canonical").project.unwrap().id();
        store
            .set_journal_cursor(a.as_str(), &project, 7, now())
            .unwrap();
        store
            .set_journal_cursor(b.as_str(), &project, 7, now())
            .unwrap();
        let plan = preview(&store, &a, &b);
        store
            .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
            .unwrap();
        let before = snapshot(&store);
        let mut event = Event::new(EventKind::AgentRemoved { agent: a.clone() }, now());
        event.seq = store.max_event_seq().unwrap() + 1;
        let operation = if table == "events" {
            "INSERT"
        } else {
            "DELETE"
        };
        store
            .conn
            .execute_batch(&format!(
                "CREATE TRIGGER reject_removal BEFORE {operation} ON {table}
             BEGIN SELECT RAISE(ABORT, 'fixture removal failure'); END;"
            ))
            .unwrap();
        assert!(store.delete_agent(&a, &event).is_err(), "{table}");
        assert_eq!(snapshot(&store), before, "{table}");
        assert_eq!(store.journal_cursor(a.as_str(), &project).unwrap(), Some(7));
        assert_eq!(store.identity_aliases().unwrap()[0].canonical, a);
        store
            .conn
            .execute_batch("DROP TRIGGER reject_removal")
            .unwrap();
        store.delete_agent(&a, &event).unwrap();
        assert!(store.load_agents().unwrap().is_empty());
        assert!(store.identity_aliases().unwrap().is_empty());
        assert!(store.load_inboxes().unwrap().is_empty());
        assert_eq!(store.journal_cursor(a.as_str(), &project).unwrap(), None);
        assert_eq!(store.recent_events(1).unwrap()[0].seq, event.seq);
        assert!(
            store
                .document::<Value>("identity_reconciliation", b.as_str())
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn repair_moves_typed_protection_and_membership_and_refuses_self_review() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    let project = record("canonical").project.unwrap().id();
    let mut channel = Channel {
        id: "room".into(),
        project,
        name: None,
        subject: agentdocker_core::ChannelSubject::Task {
            task: "retired".into(),
        },
        members: vec![a.clone(), b.clone()],
        opened_by: Some(b.clone()),
        opened_at: now(),
        reviews: vec![],
        closed_at: None,
        resolution: None,
        role: None,
    };
    store.put_document("channel", "room", &channel).unwrap();
    let mut card = agentdocker_core::Task {
        id: "repair-card".to_owned().into(),
        project: channel.project.clone(),
        title: "retired".into(),
        acceptance: "retired".into(),
        column: agentdocker_core::task::Column::Done,
        assignee: Some(b.clone()),
        created_by: b.to_string(),
        created_at: now(),
        updated_at: now(),
        archived_at: Some(now()),
        links: Vec::new(),
        key: String::new(),
        board: None,
        description: String::new(),
        lane: None,
        rank: String::new(),
        priority: Default::default(),
        size: None,
        due: None,
        external_blocker: String::new(),
        parent: None,
        blocked_by: Vec::new(),
        tags: Vec::new(),
        plan: None,
        lane_since: None,
        fired: Vec::new(),
    };
    store.put_document("task", card.id.as_str(), &card).unwrap();
    let lease = Lease {
        id: "protected".into(),
        holder: b.clone(),
        resource: ResourceKey::new("path:/fixture/checkout/file"),
        mode: LeaseMode::Exclusive,
        acquired_at: now(),
        held_since: None,
        expires_at: now() + Duration::days(1),
        change_seq: Some(8),
        note: Some("retired".into()),
        amount: 0,
        automatic: false,
        actor: None,
    };
    store.upsert_lease(&lease).unwrap();
    let plan = preview(&store, &a, &b);
    store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    let mut moved = lease.clone();
    moved.holder = a.clone();
    assert_eq!(store.load_leases().unwrap(), vec![moved]);
    channel.members = vec![a.clone()];
    channel.opened_by = Some(a.clone());
    assert_eq!(
        store.document::<Channel>("channel", "room").unwrap(),
        Some(channel)
    );
    let archive = store
        .document::<Value>("identity_reconciliation", b.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(
        archive["before"]["leases"][0],
        serde_json::to_value(lease).unwrap()
    );
    let original_card = serde_json::to_value(&card).unwrap();
    card.assignee = Some(a.clone());
    card.created_by = a.to_string();
    assert_eq!(
        store
            .document::<agentdocker_core::Task>("task", card.id.as_str())
            .unwrap(),
        Some(card)
    );
    assert!(
        archive["before"]["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|document| document["kind"] == "task" && document["value"] == original_card)
    );
    // New self-review must not silently become accepted review evidence.
    let doc = Document {
        kind: "channel".into(),
        id: "review".into(),
        value: json!({
            "id":"review","project":"project","subject":{"kind":"task","task":"review"},
            "members":[a,b],"opened_at":now(),"reviews":[{"by":b,"by_name":"old","of":a,"verdict":"approve","note":"review","at":now()}]
        }),
    };
    assert!(
        rewrite_document(&doc, &a, &b)
            .unwrap_err()
            .to_string()
            .contains("self-review")
    );
}

#[test]
fn missing_cursor_is_unread_and_incompatible_read_sets_are_refused() {
    let store = Store::in_memory().unwrap();
    let (a, b) = seed(&store);
    let project = record("canonical").project.unwrap().id();
    store
        .conn
        .execute(
            "INSERT INTO journal_cursors VALUES (?1,?2,9,?3)",
            params![b.as_str(), project.as_str(), now().to_rfc3339()],
        )
        .unwrap();
    let marks = |version: &str| {
        vec![ReadMark {
            path: "/fixture/file".into(),
            at: now(),
            version: version.into(),
            head: None,
        }]
    };
    store
        .put_document("reads", a.as_str(), &marks("one"))
        .unwrap();
    store
        .put_document("reads", b.as_str(), &marks("two"))
        .unwrap();
    assert!(
        store
            .repair(&a, &b, None, now(), |_| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("read sets disagree")
    );
    store
        .put_document("reads", b.as_str(), &marks("one"))
        .unwrap();
    let plan = preview(&store, &a, &b);
    store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    assert_eq!(store.journal_cursor(a.as_str(), &project).unwrap(), Some(0));
}

/// A session come back folds every life it left into the one that ended
/// last: one queue with each message once, a question an earlier life
/// asked now the canonical record's, an alias that pointed at an earlier
/// life pointed at the canonical record, every retired id an alias — in
/// one transaction. A duplicate message that differs, a retired record
/// with conflicting observations or a lease of its own, or an id that is already an
/// alias refuses the plan and writes nothing.
#[test]
fn a_resumed_session_folds_every_life_it_left_once_and_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let last = record("last");
    let earlier = record("earlier\0\'quoted");
    let fresh = record("fresh");
    let oldest = record("oldest");
    for r in [&last, &earlier, &fresh] {
        store.upsert_agent(r).unwrap();
    }
    // A life before any of these was retired into `earlier`.
    store
        .put_document(
            "identity_alias",
            oldest.id.as_str(),
            &AgentAlias {
                retired: oldest.id.clone(),
                canonical: earlier.id.clone(),
                retired_name: Some(oldest.spec.name.clone()),
                reconciled_at: now(),
            },
        )
        .unwrap();
    // The same broadcast reached both ended lives; each life has words of
    // its own too.
    // Clocks disagree: the fresh life's message says it was sent before
    // the earlier life's. The store's own order, not the senders' clocks,
    // is the order.
    let broadcast = envelope("b-1", &earlier.id);
    store.enqueue(&earlier.id, &broadcast, 64).unwrap();
    store.enqueue(&last.id, &broadcast, 64).unwrap();
    let mut e1 = envelope("e-1", &earlier.id);
    e1.sent_at = now() + Duration::minutes(5);
    store.enqueue(&earlier.id, &e1, 64).unwrap();
    let mut f1 = envelope("f-1", &fresh.id);
    f1.sent_at = now() - Duration::minutes(5);
    store.enqueue(&fresh.id, &f1, 64).unwrap();
    // A question the earlier life asked, still open.
    let question = agentdocker_core::Question {
        id: "q-1".to_owned().into(),
        from: earlier.id.to_string(),
        to: Destination::Agent("user".into()),
        text: "still?".into(),
        presentation: None,
        asked_at: now(),
        expires_at: now() + Duration::hours(1),
        form: Default::default(),
        stale_since: None,
    };
    store.put_document("question", "q-1", &question).unwrap();
    let mut canonical = last.clone();
    canonical.pid = Some(456);
    canonical.status = AgentStatus::Running;
    canonical.finished_at = None;
    // A card the `earlier` life held, and the role it still holds: both
    // follow the fold, so a response from that life read after it is
    // still charged to the card and the role, while the role interval is
    // closed at the fold and not left to name `tester` for what the
    // resumed life (which has no role) does afterwards.
    let held_at = now() - Duration::hours(2);
    let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    store
        .conn
        .execute(
            "INSERT INTO usage_holdings (agent,kind,since,until,value) VALUES (?1,'card',?2,?3,'card-1')",
            params![
                earlier.id.as_str(),
                stamp(held_at - Duration::minutes(1)),
                stamp(held_at + Duration::minutes(1)),
            ],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO usage_holdings (agent,kind,since,until,value) VALUES (?1,'role',?2,NULL,'tester')",
            params![earlier.id.as_str(), stamp(held_at - Duration::minutes(1))],
        )
        .unwrap();
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    for id in &retired {
        store
            .put_document("reads", id.as_str(), &Vec::<ReadMark>::new())
            .unwrap();
    }
    let before = snapshot(&store);
    let plan = store.plan_fold(&canonical, &retired).unwrap();
    assert_eq!(snapshot(&store), before, "planning writes nothing");
    assert_eq!(
        plan.queue
            .iter()
            .map(|m| m.id.to_string())
            .collect::<Vec<_>>(),
        ["b-1", "e-1", "f-1"],
        "the plan's queue is the store's order, each message once"
    );
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: last.id.clone(),
            retired: retired.clone(),
            session: "same-session".into(),
            pid: 456,
        },
        now(),
    );
    event.seq = 1;
    store.write_resume(&plan, &event).unwrap();
    let remaining = store.load_agents().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, last.id);
    assert_eq!(remaining[0].pid, Some(456));
    assert_eq!(
        store
            .usage_card_held(last.id.as_str(), held_at)
            .unwrap()
            .map(|(_, card)| card)
            .as_deref(),
        Some("card-1"),
        "the retired life's card hold is the canonical record's"
    );
    assert_eq!(
        store.usage_card_held(earlier.id.as_str(), held_at).unwrap(),
        None
    );
    assert_eq!(
        store.usage_role_held(last.id.as_str(), held_at).unwrap(),
        Some(Some("tester".to_owned())),
        "a delayed response from the earlier life keeps its role"
    );
    assert_eq!(
        store
            .usage_role_held(last.id.as_str(), now() + Duration::hours(1))
            .unwrap(),
        Some(None),
        "what the resumed life does after the fold is under its own roles: none"
    );
    let queue: Vec<String> = store.load_inboxes().unwrap()[&last.id]
        .iter()
        .map(|m| m.id.to_string())
        .collect();
    assert_eq!(
        queue,
        ["b-1", "e-1", "f-1"],
        "each message once, in the plan's order"
    );
    let reopened = Store::open(&tmp.path().join("state.db")).unwrap();
    let queue: Vec<String> = reopened.load_inboxes().unwrap()[&last.id]
        .iter()
        .map(|m| m.id.to_string())
        .collect();
    assert_eq!(queue, ["b-1", "e-1", "f-1"], "and the same after a reopen");
    for id in &retired {
        assert!(
            reopened
                .document::<Vec<ReadMark>>("reads", id.as_str())
                .unwrap()
                .is_none(),
            "retired empty reads must not accumulate: {id}"
        );
    }
    drop(reopened);
    let rewritten: agentdocker_core::Question = store.document("question", "q-1").unwrap().unwrap();
    assert_eq!(
        rewritten.from,
        last.id.to_string(),
        "the canonical record's to cancel"
    );
    let aliases = store.identity_aliases().unwrap();
    for id in [&oldest.id, &earlier.id, &fresh.id] {
        assert_eq!(
            aliases
                .iter()
                .find(|a| &a.retired == id)
                .map(|a| &a.canonical),
            Some(&last.id),
            "{id} resolves to the record that stayed, flat"
        );
    }
    let mut registry = agentdocker_core::Registry::new();
    for r in &remaining {
        registry.insert(r.clone()).unwrap();
    }
    registry.restore_aliases(&aliases).unwrap();
    let mut names = vec![
        oldest.spec.name.clone(),
        earlier.spec.name.clone(),
        fresh.spec.name.clone(),
        last.spec.name.clone(),
    ];
    names.sort();
    names.dedup();
    assert_eq!(registry.identity_names(&last.id), names);
    assert!(store.recent_events(5).unwrap().iter().any(
        |e| matches!(&e.kind, EventKind::SessionResumed { retired, .. } if retired.len() == 2)
    ));

    // Refusals write nothing.
    let store = Store::open(&tmp.path().join("again.db")).unwrap();
    for r in [&last, &earlier, &fresh] {
        store.upsert_agent(r).unwrap();
    }
    let before = snapshot(&store);
    let mut other = envelope("b-1", &fresh.id);
    other.payload = json!({"text": "not the same words"});
    store.enqueue(&last.id, &broadcast, 64).unwrap();
    store.enqueue(&fresh.id, &other, 64).unwrap();
    let error = store.plan_fold(&canonical, &retired).unwrap_err();
    assert!(error.to_string().contains("different content"), "{error}");
    store
        .conn
        .execute("DELETE FROM inbox WHERE agent=?1", [fresh.id.as_str()])
        .unwrap();
    store
        .put_document(
            "reads",
            earlier.id.as_str(),
            &vec![agentdocker_core::ReadMark {
                path: "/fixture/checkout/src/lib.rs".into(),
                version: "v".into(),
                head: None,
                at: now(),
            }],
        )
        .unwrap();
    store
        .put_document(
            "reads",
            last.id.as_str(),
            &vec![ReadMark {
                path: "/fixture/checkout/src/lib.rs".into(),
                version: "different".into(),
                head: None,
                at: now(),
            }],
        )
        .unwrap();
    let error = store.plan_fold(&canonical, &retired).unwrap_err();
    assert!(error.to_string().contains("observations"), "{error}");
    store.delete_document("reads", earlier.id.as_str()).unwrap();
    store.delete_document("reads", last.id.as_str()).unwrap();
    store
        .upsert_lease(&agentdocker_core::Lease {
            id: agentdocker_core::LeaseId::generate(),
            resource: ResourceKey::new("task:x"),
            holder: fresh.id.clone(),
            mode: LeaseMode::Exclusive,
            acquired_at: now(),
            held_since: None,
            change_seq: None,
            expires_at: now() + Duration::hours(1),
            note: None,
            amount: 0,
            automatic: false,
            actor: None,
        })
        .unwrap();
    let error = store.plan_fold(&canonical, &retired).unwrap_err();
    assert!(error.to_string().contains("lease"), "{error}");
    assert_eq!(
        snapshot(&store)[3],
        before[3],
        "no document was written by a refused plan"
    );
    assert!(
        store
            .plan_fold(&canonical, std::slice::from_ref(&last.id))
            .is_err()
    );
    // Queues that together exceed what one record may hold refuse too.
    store.conn.execute("DELETE FROM leases", []).unwrap();
    for n in 0..RESUME_QUEUE_MESSAGES {
        let to = if n % 2 == 0 { &earlier.id } else { &fresh.id };
        store
            .enqueue(to, &envelope(&format!("many-{n}"), to), 2000)
            .unwrap();
    }
    let error = store.plan_fold(&canonical, &retired).unwrap_err();
    assert!(error.to_string().contains("one record may hold"), "{error}");
    assert_eq!(snapshot(&store)[0], before[0], "nothing moved");
}

#[test]
fn resumed_read_sets_keep_latest_paths_and_roll_back_with_the_queue_and_event() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let (last, earlier, fresh) = (record("last"), record("earlier"), record("fresh"));
    for record in [&last, &earlier, &fresh] {
        store.upsert_agent(record).unwrap();
    }
    let mark = |path: &str, version: &str, seconds: i64| ReadMark {
        path: path.into(),
        version: version.into(),
        head: Some("head".into()),
        at: now() + Duration::seconds(seconds),
    };
    let old = mark("/checkout/shared", "old", 1);
    let latest = mark("/checkout/shared", "new", 3);
    let unique = mark("/checkout/earlier", "retained", 2);
    let fresh_mark = mark("/checkout/fresh", "fresh", 4);
    store
        .put_document("reads", last.id.as_str(), &vec![old])
        .unwrap();
    store
        .put_document(
            "reads",
            earlier.id.as_str(),
            &vec![unique.clone(), latest.clone()],
        )
        .unwrap();
    store
        .put_document(
            "reads",
            fresh.id.as_str(),
            &vec![fresh_mark.clone(), latest.clone()],
        )
        .unwrap();
    let message = envelope("retained-input", &earlier.id);
    store.enqueue(&earlier.id, &message, 64).unwrap();
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    let mut canonical = last.clone();
    canonical.pid = Some(456);
    canonical.status = AgentStatus::Running;
    canonical.finished_at = None;
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: last.id.clone(),
            retired: retired.clone(),
            session: "session".into(),
            pid: 456,
        },
        now(),
    );
    event.seq = 1;
    let mut room = Channel {
        id: "room".into(),
        project: last.project.as_ref().unwrap().id(),
        name: Some("room".into()),
        subject: agentdocker_core::channel::ChannelSubject::Task {
            task: "retained room".into(),
        },
        members: vec![
            earlier.id.clone(),
            last.id.clone(),
            fresh.id.clone(),
            "peer".into(),
        ],
        opened_by: Some(earlier.id.clone()),
        opened_at: now(),
        reviews: vec![],
        closed_at: None,
        resolution: None,
        role: None,
    };
    store
        .put_document("channel", room.id.as_str(), &room)
        .unwrap();
    // Even an eligible open room must refuse a fold that changes who reviewed whom.
    room.reviews.push(agentdocker_core::channel::Review {
        by: earlier.id.clone(),
        by_name: "earlier".into(),
        of: fresh.id.clone(),
        of_name: "fresh".into(),
        verdict: agentdocker_core::channel::Verdict::Approve,
        note: "review".into(),
        at: now(),
        head: None,
    });
    store
        .put_document("channel", room.id.as_str(), &room)
        .unwrap();
    let conflict = snapshot(&store);
    assert!(
        store
            .plan_fold(&canonical, &retired)
            .unwrap_err()
            .to_string()
            .contains("self-review")
    );
    assert_eq!(snapshot(&store), conflict);
    room.reviews.clear();
    store
        .put_document("channel", room.id.as_str(), &room)
        .unwrap();
    let before = snapshot(&store);
    let plan = store.plan_fold(&canonical, &retired).unwrap();
    assert_eq!(snapshot(&store), before);
    store.conn.execute_batch("CREATE TRIGGER refuse_resume_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;").unwrap();
    assert!(store.write_resume(&plan, &event).is_err());
    assert_eq!(
        snapshot(&store),
        before,
        "the read rewrite, aliases and queue roll back together"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER refuse_resume_event")
        .unwrap();
    store.write_resume(&plan, &event).unwrap();
    drop(store);
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened
            .document::<Vec<ReadMark>>("reads", last.id.as_str())
            .unwrap(),
        Some(vec![unique, fresh_mark, latest])
    );
    for id in &retired {
        assert!(
            reopened
                .document::<Vec<ReadMark>>("reads", id.as_str())
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        reopened.load_inboxes().unwrap()[&last.id]
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>(),
        vec![message.id]
    );
    assert_eq!(reopened.identity_aliases().unwrap().len(), 2);
    let restored = reopened
        .document::<Channel>("channel", room.id.as_str())
        .unwrap()
        .unwrap();
    assert!(restored.is_open());
    assert_eq!(restored.members, vec![last.id.clone(), "peer".into()]);
    assert_eq!(restored.opened_by, Some(last.id));
}

#[test]
fn resumed_cards_keep_their_work_without_inventing_a_hold() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state.db");
    let store = Store::open(&path).unwrap();
    let (last, earlier, fresh) = (record("last"), record("earlier"), record("fresh"));
    for record in [&last, &earlier, &fresh] {
        store.upsert_agent(record).unwrap();
    }
    let task = agentdocker_core::Task {
        id: "resume-card".to_owned().into(),
        project: last.project.as_ref().unwrap().id(),
        title: earlier.id.to_string(),
        acceptance: fresh.id.to_string(),
        column: agentdocker_core::task::Column::InProgress,
        assignee: Some(earlier.id.clone()),
        created_by: fresh.id.to_string(),
        created_at: now(),
        updated_at: now(),
        archived_at: None,
        links: Vec::new(),
        key: String::new(),
        board: None,
        description: String::new(),
        lane: None,
        rank: String::new(),
        priority: Default::default(),
        size: None,
        due: None,
        external_blocker: String::new(),
        parent: None,
        blocked_by: Vec::new(),
        tags: Vec::new(),
        plan: None,
        lane_since: None,
        fired: Vec::new(),
    };
    store.put_document("task", task.id.as_str(), &task).unwrap();
    let lease = Lease {
        id: "card-hold".into(),
        holder: earlier.id.clone(),
        resource: ResourceKey::new("task:resume-card"),
        mode: LeaseMode::Exclusive,
        acquired_at: now(),
        held_since: None,
        expires_at: now() + Duration::days(1),
        change_seq: None,
        note: None,
        amount: 0,
        automatic: false,
        actor: None,
    };
    store.upsert_lease(&lease).unwrap();
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    let held = snapshot(&store);
    assert!(
        store
            .plan_fold(&last, &retired)
            .unwrap_err()
            .to_string()
            .contains("holds a lease")
    );
    assert_eq!(snapshot(&store), held);
    store.delete_lease(&lease.id).unwrap();
    let message = envelope("resume-card-input", &earlier.id);
    store.enqueue(&earlier.id, &message, 64).unwrap();
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: last.id.clone(),
            retired: retired.clone(),
            session: "same-session".into(),
            pid: 456,
        },
        now(),
    );
    event.seq = 1;
    let before = snapshot(&store);
    let plan = store.plan_fold(&last, &retired).unwrap();
    assert_eq!(snapshot(&store), before);
    store.conn.execute_batch("CREATE TRIGGER refuse_card_resume BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;").unwrap();
    assert!(store.write_resume(&plan, &event).is_err());
    assert_eq!(
        snapshot(&store),
        before,
        "card, queue and aliases roll back together"
    );
    store
        .conn
        .execute_batch("DROP TRIGGER refuse_card_resume")
        .unwrap();
    store.write_resume(&plan, &event).unwrap();
    drop(store);
    let reopened = Store::open(&path).unwrap();
    let mut expected = task;
    expected.assignee = Some(last.id.clone());
    expected.created_by = last.id.to_string();
    let actual = reopened
        .document::<agentdocker_core::Task>("task", expected.id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(
        actual, expected,
        "free text, column and dates are preserved exactly"
    );
    assert!(
        reopened.load_leases().unwrap().is_empty(),
        "resumption creates no work hold"
    );
    assert_eq!(reopened.load_inboxes().unwrap()[&last.id][0].id, message.id);
    assert_eq!(reopened.identity_aliases().unwrap().len(), 2);
    assert_eq!(
        reopened
            .tasks_page(None, None, false, 0, 10, 65536)
            .unwrap()
            .0,
        vec![expected]
    );
}

#[test]
fn conflicting_or_excessive_resumed_observations_leave_every_record_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let (last, earlier, fresh) = (record("last"), record("earlier"), record("fresh"));
    for record in [&last, &earlier, &fresh] {
        store.upsert_agent(record).unwrap();
    }
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    let mark = |path: String, at, version: &str| ReadMark {
        path: path.into(),
        at,
        version: version.into(),
        head: None,
    };
    // Conflicting older captures must fail even when a newer one was visited first.
    store
        .put_document(
            "reads",
            last.id.as_str(),
            &vec![mark("/same".into(), now() + Duration::seconds(1), "newest")],
        )
        .unwrap();
    store
        .put_document(
            "reads",
            earlier.id.as_str(),
            &vec![mark("/same".into(), now(), "one")],
        )
        .unwrap();
    store
        .put_document(
            "reads",
            fresh.id.as_str(),
            &vec![mark("/same".into(), now(), "two")],
        )
        .unwrap();
    let before = snapshot(&store);
    for ids in [retired.clone(), retired.iter().rev().cloned().collect()] {
        assert!(
            store
                .plan_fold(&last, &ids)
                .unwrap_err()
                .to_string()
                .contains("same capture time")
        );
        assert_eq!(snapshot(&store), before);
    }
    store
        .put_document(
            "reads",
            earlier.id.as_str(),
            &vec![mark("/same".into(), now(), "two")],
        )
        .unwrap();
    let marks: Vec<_> = (0..store.read_capacity())
        .map(|i| mark(format!("/unique-{i}"), now(), "v"))
        .collect();
    store
        .put_document("reads", fresh.id.as_str(), &marks)
        .unwrap();
    let before = snapshot(&store);
    assert!(
        store
            .plan_fold(&last, &retired)
            .unwrap_err()
            .to_string()
            .contains("capacity")
    );
    assert_eq!(snapshot(&store), before);
    store
        .put_document(
            "reads",
            fresh.id.as_str(),
            &vec![mark(
                "/large".into(),
                now(),
                &"x".repeat(
                    RESUME_READ_BYTES.max(store.read_capacity() * RESUME_READ_BYTES_PER_MARK),
                ),
            )],
        )
        .unwrap();
    let before = snapshot(&store);
    assert!(
        store
            .plan_fold(&last, &retired)
            .unwrap_err()
            .to_string()
            .contains("resumption budget")
    );
    assert_eq!(snapshot(&store), before);
}

/// A fold keeps to the read-set capacity in force, not to the default:
/// each retained set and their union within it, and a byte budget that
/// grows with it.
#[test]
fn resumed_observations_keep_to_the_configured_read_set_capacity() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let (last, earlier, fresh) = (record("last"), record("earlier"), record("fresh"));
    for record in [&last, &earlier, &fresh] {
        store.upsert_agent(record).unwrap();
    }
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    let marks = |prefix: &str, count: usize| -> Vec<ReadMark> {
        (0..count)
            .map(|i| ReadMark {
                path: format!("/{prefix}-{i}").into(),
                at: now(),
                version: "v".into(),
                head: None,
            })
            .collect()
    };
    store.set_read_capacity(100);
    store
        .put_document("reads", fresh.id.as_str(), &marks("fresh", 60))
        .unwrap();
    store
        .put_document("reads", earlier.id.as_str(), &marks("earlier", 41))
        .unwrap();
    let before = snapshot(&store);
    let refused = store.plan_fold(&last, &retired).unwrap_err().to_string();
    assert!(refused.contains("read-set capacity of 100"), "{refused}");
    assert_eq!(snapshot(&store), before, "a refused fold writes nothing");
    store
        .put_document("reads", earlier.id.as_str(), &marks("earlier", 40))
        .unwrap();
    let plan = store.plan_fold(&last, &retired).unwrap();
    let joined = plan
        .documents
        .iter()
        .find(|doc| doc.kind == "reads")
        .map(|doc| doc.value.as_array().unwrap().len());
    assert_eq!(joined, Some(100), "exactly the capacity joins");
    store
        .put_document("reads", earlier.id.as_str(), &marks("earlier", 101))
        .unwrap();
    let refused = store.plan_fold(&last, &retired).unwrap_err().to_string();
    assert!(
        refused.contains("a retained observation set exceeds the read-set capacity of 100"),
        "{refused}"
    );

    // Past the default byte budget, but within four KiB a mark of a
    // larger capacity: the budget grows with the capacity.
    let large = vec![ReadMark {
        path: "/large".into(),
        at: now(),
        version: "x".repeat(RESUME_READ_BYTES + 1),
        head: None,
    }];
    store
        .put_document("reads", earlier.id.as_str(), &large)
        .unwrap();
    store.set_read_capacity(1_000);
    assert!(
        store
            .plan_fold(&last, &retired)
            .unwrap_err()
            .to_string()
            .contains("resumption budget")
    );
    store.set_read_capacity(2_000);
    assert!(store.plan_fold(&last, &retired).is_ok());
}

/// A role the canonical record inherits from the retired one at the fold
/// (a retired record that never changed its role and so has no holdings
/// rows) begins at the fold: the canonical record's life before it stays
/// under the roles it was on record with, and its work after it is under
/// the inherited role. The same for a resumed session and a repair.
#[test]
fn a_role_inherited_at_the_fold_begins_at_the_fold() {
    let role_label = agentdocker_core::agent::ROLE_LABEL;
    let before_fold = now() - Duration::minutes(30);
    let after_fold = Utc::now() + Duration::hours(1);

    // Repair: the kept record has no role and no history; the retired
    // record was registered as `reviewer` and never changed it.
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let (a, b) = seed(&store);
    let mut kept = record(a.as_str());
    kept.created_at = now() - Duration::hours(1);
    store.upsert_agent(&kept).unwrap();
    let mut retired = record(b.as_str());
    retired.spec.labels.remove("session_id");
    retired
        .spec
        .labels
        .insert(role_label.into(), "reviewer".into());
    store.upsert_agent(&retired).unwrap();
    // The upsert kept the label change as history; a record registered
    // with its role has none.
    store
        .conn
        .execute("DELETE FROM usage_holdings WHERE agent=?1", [b.as_str()])
        .unwrap();
    let plan = preview(&store, &a, &b);
    store
        .repair(&a, &b, Some(&plan.plan_sha256), now(), |_| Ok(()))
        .unwrap();
    assert_eq!(
        store.load_agents().unwrap()[0].spec.labels.get(role_label),
        Some(&"reviewer".to_owned()),
        "the kept record inherits the role"
    );
    assert_eq!(
        store.usage_role_held(a.as_str(), before_fold).unwrap(),
        Some(None),
        "delayed usage from before the repair is under no role"
    );
    assert_eq!(
        store.usage_role_held(a.as_str(), after_fold).unwrap(),
        Some(Some("reviewer".to_owned())),
        "usage after the repair is under the inherited role"
    );

    // Resume: the resumed record carries the role the earlier life held.
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state.db")).unwrap();
    let mut last = record("last");
    last.created_at = now() - Duration::hours(1);
    let mut earlier = record("earlier");
    earlier
        .spec
        .labels
        .insert(role_label.into(), "reviewer".into());
    for r in [&last, &earlier] {
        store.upsert_agent(r).unwrap();
    }
    let mut canonical = last.clone();
    canonical
        .spec
        .labels
        .insert(role_label.into(), "reviewer".into());
    let retired = vec![earlier.id.clone()];
    let plan = store.plan_fold(&canonical, &retired).unwrap();
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: last.id.clone(),
            retired: retired.clone(),
            session: "same-session".into(),
            pid: 456,
        },
        now(),
    );
    event.seq = 1;
    store.write_resume(&plan, &event).unwrap();
    assert_eq!(
        store
            .usage_role_held(last.id.as_str(), before_fold)
            .unwrap(),
        Some(None),
        "delayed usage from before the resumption is under no role"
    );
    assert_eq!(
        store.usage_role_held(last.id.as_str(), after_fold).unwrap(),
        Some(Some("reviewer".to_owned())),
        "usage after the resumption is under the inherited role"
    );
}

/// Active routing documents (`release_request` and `held_message`) migrate
/// typed identity fields to the canonical ID and refuse folds/repairs that
/// would turn a distinct-party request or message into a self-request or
/// self-message; unknown document kinds still fail closed.
#[test]
fn release_request_and_held_message_migrate_typed_and_refuse_self_conflicts() {
    let release_doc = |msg: &str, requester: &AgentId, holder: &AgentId| ReleaseRequest {
        message: msg.to_owned().into(),
        requester: requester.clone(),
        holder: holder.clone(),
        resource: ResourceKey::new("path:/fixture/file.rs"),
        leases: vec![agentdocker_core::LeaseId::from("lease-1")],
        reason: Some("need edit".into()),
        at: now(),
        expires_at: now() + Duration::hours(1),
        answer: None,
    };
    let held_doc = |q: &str, from: &str, to: &AgentId| HeldMessage {
        question: q.to_owned().into(),
        envelope: Envelope::new(
            from.to_owned(),
            Destination::Agent(to.clone()),
            "chat",
            json!({"text": "hello"}),
            None,
            now(),
        ),
        rule: "project: inbound.connector".into(),
        held_at: now(),
    };

    // 1. Happy path in `plan_fold` / `write_resume`: retired as requester,
    //    holder, held sender, and held recipient against a third party `peer`.
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let canonical = record("canonical");
    let earlier = record("earlier");
    let fresh = record("fresh");
    let peer = record("peer");
    for r in [&canonical, &earlier, &fresh, &peer] {
        store.upsert_agent(r).unwrap();
    }
    store
        .put_document(
            "release_request",
            "rr-req",
            &release_doc("rr-req", &earlier.id, &peer.id),
        )
        .unwrap();
    store
        .put_document(
            "release_request",
            "rr-hold",
            &release_doc("rr-hold", &peer.id, &fresh.id),
        )
        .unwrap();
    store
        .put_document(
            "held_message",
            "hm-from",
            &held_doc("hm-from", earlier.id.as_str(), &peer.id),
        )
        .unwrap();
    store
        .put_document(
            "held_message",
            "hm-to",
            &held_doc("hm-to", peer.id.as_str(), &fresh.id),
        )
        .unwrap();
    let retired = vec![fresh.id.clone(), earlier.id.clone()];
    let plan = store.plan_fold(&canonical, &retired).unwrap();
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: canonical.id.clone(),
            retired: retired.clone(),
            session: "same-session".into(),
            pid: 456,
        },
        now(),
    );
    event.seq = 1;
    store.write_resume(&plan, &event).unwrap();

    let reopened = Store::open(&db).unwrap();
    let rr_req = reopened
        .document::<ReleaseRequest>("release_request", "rr-req")
        .unwrap()
        .unwrap();
    assert_eq!(rr_req.requester, canonical.id);
    assert_eq!(rr_req.holder, peer.id);
    let rr_hold = reopened
        .document::<ReleaseRequest>("release_request", "rr-hold")
        .unwrap()
        .unwrap();
    assert_eq!(rr_hold.requester, peer.id);
    assert_eq!(rr_hold.holder, canonical.id);
    let hm_from = reopened
        .document::<HeldMessage>("held_message", "hm-from")
        .unwrap()
        .unwrap();
    assert_eq!(hm_from.envelope.from, canonical.id.as_str());
    assert_eq!(hm_from.envelope.to, Destination::Agent(peer.id.clone()));
    let hm_to = reopened
        .document::<HeldMessage>("held_message", "hm-to")
        .unwrap()
        .unwrap();
    assert_eq!(hm_to.envelope.from, peer.id.as_str());
    assert_eq!(hm_to.envelope.to, Destination::Agent(canonical.id.clone()));

    // 2. Self-conflict refusals for both `release_request` and `held_message`,
    //    between canonical & retired AND between two retired lives folding together.
    for (label, setup, expected_err) in [
        (
            "release_request canonical-retired",
            Box::new(|s: &Store, c: &AgentId, e: &AgentId, _f: &AgentId| {
                s.put_document("release_request", "rr", &release_doc("rr", c, e))
                    .unwrap();
            }) as Box<dyn Fn(&Store, &AgentId, &AgentId, &AgentId)>,
            "self-request",
        ),
        (
            "release_request retired-retired",
            Box::new(|s: &Store, _c: &AgentId, e: &AgentId, f: &AgentId| {
                s.put_document("release_request", "rr", &release_doc("rr", e, f))
                    .unwrap();
            }),
            "self-request",
        ),
        (
            "held_message canonical-retired",
            Box::new(|s: &Store, c: &AgentId, e: &AgentId, _f: &AgentId| {
                s.put_document("held_message", "hm", &held_doc("hm", c.as_str(), e))
                    .unwrap();
            }),
            "self-message",
        ),
        (
            "held_message retired-retired",
            Box::new(|s: &Store, _c: &AgentId, e: &AgentId, f: &AgentId| {
                s.put_document("held_message", "hm", &held_doc("hm", e.as_str(), f))
                    .unwrap();
            }),
            "self-message",
        ),
        (
            "unknown future_kind fails closed",
            Box::new(|s: &Store, _c: &AgentId, e: &AgentId, _f: &AgentId| {
                s.put_document("future_kind", "x", &json!({"owner": e}))
                    .unwrap();
            }),
            "requires explicit migration support",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("state.db")).unwrap();
        let canonical = record("canonical");
        let earlier = record("earlier");
        let fresh = record("fresh");
        for r in [&canonical, &earlier, &fresh] {
            store.upsert_agent(r).unwrap();
        }
        setup(&store, &canonical.id, &earlier.id, &fresh.id);
        let err = store
            .plan_fold(&canonical, &[fresh.id.clone(), earlier.id.clone()])
            .unwrap_err()
            .to_string();
        assert!(err.contains(expected_err), "{label}: {err}");
    }
}

/// Multi-life store fixture (G5): a session with two or more ended lives
/// where earlier lives created comments, history entries, memory, a verdict,
/// a gate run, a plan section and other immutable project documents, and the
/// last ended life holds a card, name and role. Folding succeeds, every
/// immutable document's stored JSON bytes stay byte-for-byte unchanged,
/// aliases resolve to the canonical record, and the canonical record keeps
/// its name, role and card.
#[test]
fn multi_life_fold_preserves_immutable_history_bytes_and_keeps_identity_role_and_cards() {
    use agentdocker_core::gate::{CodeVerdict, Findings, Word};
    use agentdocker_core::memory::Memory;
    use agentdocker_core::plan::{Plan, ProjectFile};
    use agentdocker_core::task::{Column, Comment, Task, TaskAction, TaskEntry};
    use agentdocker_core::verification::{
        Boundary, GateMode, GateRun, GateRunReport, Step, StepName, TreeStatus,
    };

    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("state.db");
    let store = Store::open(&db).unwrap();
    let project = ProjectRef::directory("/fixture/checkout").id();
    let role_label = agentdocker_core::agent::ROLE_LABEL;

    let mut life1 = record("life-1");
    life1.finished_at = Some(now() - Duration::hours(3));
    let mut life2 = record("life-2");
    life2.finished_at = Some(now() - Duration::hours(2));
    let mut last = record("implementer");
    last.spec.name = "implementer".into();
    last.spec
        .labels
        .insert(role_label.into(), "implementer".into());
    last.finished_at = Some(now() - Duration::hours(1));
    let mut fresh = record("claude-fresh");
    fresh.status = AgentStatus::Running;
    fresh.finished_at = None;
    for r in [&life1, &life2, &last, &fresh] {
        store.upsert_agent(r).unwrap();
    }

    // Last ended life holds a card on the board.
    let mut card = Task::new(
        project.clone(),
        "Keep identity on resume",
        "Identity, role and cards stay on resume",
        Some(Column::InProgress),
        last.id.as_str(),
        Vec::new(),
        now() - Duration::hours(1),
    )
    .unwrap();
    card.assignee = Some(last.id.clone());
    store.put_document("task", card.id.as_str(), &card).unwrap();

    // Earlier lives created immutable history, content, catalog & operational docs.
    let comment = Comment::new(&card, life1.id.as_str(), "earlier life note", None, now()).unwrap();
    let entry = TaskEntry::new(
        &card,
        life1.id.as_str(),
        TaskAction::Commented {
            comment: comment.id.clone(),
        },
        now(),
    );
    let mem = Memory::new(
        project.clone(),
        life1.id.as_str(),
        "store history stays immutable",
        vec![],
        None,
        now(),
    )
    .unwrap();
    let retirement = Memory::retiring(&mem, life2.id.as_str(), "superseded note", now()).unwrap();
    let plan = Plan::new(
        project.clone(),
        "Resume Plan",
        "## Overview\nOriginal",
        life1.id.as_str(),
        now(),
    )
    .unwrap()
    .edited(
        Some("## Overview\nUpdated\n\n## History\nKeep immutable".into()),
        life2.id.as_str(),
        now() + Duration::seconds(5),
    );
    let verdict = CodeVerdict {
        id: agentdocker_core::gate::verdict_id(now()),
        seq: 1,
        project: project.clone(),
        branch: "feature/resume".into(),
        head: "a".repeat(40),
        from: None,
        by: life1.id.clone(),
        by_name: life1.spec.name.clone(),
        human: false,
        roles: vec!["reviewer".into()],
        runtime: "claude-code".into(),
        verdict: Word::Changes,
        findings: Findings {
            important: 1,
            nit: 0,
            pre_existing: 0,
        },
        findings_presence: agentdocker_core::evidence::FindingsPresence::Stated,
        evidence: None,
        note: "fix fold".into(),
        at: now(),
        superseded: Vec::new(),
    };
    let gate_run = GateRun {
        id: agentdocker_core::gate::verdict_id(now() + Duration::seconds(1)),
        project: project.clone(),
        report: GateRunReport {
            gate_version: 1,
            run_key: "run-life2".into(),
            checkout: "/fixture/checkout".into(),
            branch: Some("feature/resume".into()),
            mode: GateMode::Check,
            scope: None,
            start: Boundary {
                head: Some("a".repeat(40)),
                status: TreeStatus::Clean,
            },
            end: Boundary {
                head: Some("a".repeat(40)),
                status: TreeStatus::Clean,
            },
            started_at: now() - Duration::seconds(30),
            finished_at: now(),
            exit: 0,
            completed: true,
            steps: vec![Step {
                order: 1,
                name: StepName::Nextest,
                program: None,
                started_at: now() - Duration::seconds(20),
                finished_at: Some(now() - Duration::seconds(10)),
                status: Some(0),
                counts: None,
            }],
        },
        by: Some(life2.id.clone()),
        by_name: Some(life2.spec.name.clone()),
        runner: Some(life1.id.clone()),
        received_at: now(),
    };
    let project_file = ProjectFile {
        id: "file-001".into(),
        project: project.clone(),
        name: "notes.md".into(),
        media_type: "text/markdown".into(),
        size: 12,
        sha256: "b".repeat(64),
        tasks: vec![card.id.clone()],
        created_by: life2.id.as_str().to_owned(),
        created_at: now(),
        updated_at: now(),
    };

    // Seed all 19 immutable kinds referencing the retired IDs.
    store
        .put_document("task_comment", comment.id.as_str(), &comment)
        .unwrap();
    store.put_document("task_entry", &entry.id, &entry).unwrap();
    store.put_document("memory", &mem.id, &mem).unwrap();
    store
        .put_document("memory_retirement", &retirement.id, &retirement)
        .unwrap();
    store
        .put_document("memory_mirror", "mirror-1", &json!({"author": life1.id}))
        .unwrap();
    store.put_document("plan", &plan.id, &plan).unwrap();
    store
        .put_document("project_file", &project_file.id, &project_file)
        .unwrap();
    store
        .put_document("file_body", &project_file.id, &json!({"base64": life1.id}))
        .unwrap();
    store
        .put_document(
            "file_link",
            "link-1",
            &json!({"file": project_file.id, "task": card.id, "note": life2.id}),
        )
        .unwrap();
    store
        .put_document("code_verdict", &verdict.id, &verdict)
        .unwrap();
    store
        .put_document("gate_run", &gate_run.id, &gate_run)
        .unwrap();
    store
        .put_document("board", "board-1", &json!({"created_by": life1.id}))
        .unwrap();
    store
        .put_document("tag", "tag-1", &json!({"created_by": life1.id}))
        .unwrap();
    store
        .put_document("crew", "crew-1", &json!({"updated_by": life2.id}))
        .unwrap();
    store
        .put_document("role", "role-1", &json!({"created_by": life1.id}))
        .unwrap();
    store
        .put_document("board_rule", "rule-1", &json!({"created_by": life2.id}))
        .unwrap();
    store
        .put_document("pause", "pause-1", &json!({"by": life1.id}))
        .unwrap();
    store
        .put_document("image_build", "img-1", &json!({"by": life2.id}))
        .unwrap();
    store
        .put_document("usage", "usage-1", &json!({"agent": life1.id}))
        .unwrap();

    let immutable_keys: Vec<(&str, String)> = vec![
        ("task_comment", comment.id.to_string()),
        ("task_entry", entry.id.clone()),
        ("memory", mem.id.clone()),
        ("memory_retirement", retirement.id.clone()),
        ("memory_mirror", "mirror-1".into()),
        ("plan", plan.id.clone()),
        ("project_file", project_file.id.clone()),
        ("file_body", project_file.id.clone()),
        ("file_link", "link-1".into()),
        ("code_verdict", verdict.id.clone()),
        ("gate_run", gate_run.id.clone()),
        ("board", "board-1".into()),
        ("tag", "tag-1".into()),
        ("crew", "crew-1".into()),
        ("role", "role-1".into()),
        ("board_rule", "rule-1".into()),
        ("pause", "pause-1".into()),
        ("image_build", "img-1".into()),
        ("usage", "usage-1".into()),
    ];
    let raw_json = |s: &Store, kind: &str, id: &str| -> String {
        s.conn
            .query_row(
                "SELECT json FROM documents WHERE kind=?1 AND id=?2",
                params![kind, id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let before_bytes: BTreeMap<(&str, String), String> = immutable_keys
        .iter()
        .map(|(k, id)| ((*k, id.clone()), raw_json(&store, k, id)))
        .collect();

    let mut canonical = last.clone();
    canonical.status = AgentStatus::Running;
    canonical.finished_at = None;
    let retired = vec![fresh.id.clone(), life2.id.clone(), life1.id.clone()];
    let plan_fold = store.plan_fold(&canonical, &retired).unwrap();
    let mut event = Event::new(
        EventKind::SessionResumed {
            agent: last.id.clone(),
            retired: retired.clone(),
            session: "same-session".into(),
            pid: 999,
        },
        now() + Duration::seconds(10),
    );
    event.seq = 1;
    store.write_resume(&plan_fold, &event).unwrap();

    // Reopen and verify:
    // 1. Every immutable document is byte-for-byte unchanged.
    let reopened = Store::open(&db).unwrap();
    for ((kind, id), before) in &before_bytes {
        let after = raw_json(&reopened, kind, id);
        assert_eq!(
            &after, before,
            "immutable document ({kind}, {id}) bytes changed during fold"
        );
    }

    // 2. Aliases resolve every retired life to the canonical record.
    let aliases = reopened.identity_aliases().unwrap();
    assert_eq!(aliases.len(), 3);
    let mut registry = agentdocker_core::Registry::new();
    for agent in reopened.load_agents().unwrap() {
        registry.insert(agent).unwrap();
    }
    registry.restore_aliases(&aliases).unwrap();
    for old in [&life1.id, &life2.id, &fresh.id] {
        assert_eq!(registry.canonical_id(old), &last.id);
    }

    // 3. Canonical record keeps its name, role, and held card.
    let kept = registry.get(&last.id).unwrap();
    assert_eq!(kept.spec.name, "implementer");
    assert_eq!(
        kept.spec.labels.get(role_label).map(String::as_str),
        Some("implementer")
    );
    let kept_card = reopened
        .document::<Task>("task", card.id.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(kept_card.assignee.as_ref(), Some(&last.id));
}
