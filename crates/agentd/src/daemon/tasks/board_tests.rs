//! Tags, search, plans, files and rules on a real daemon.
use super::rules::Start;
use super::*;
use agentdocker_core::rule::{RuleAction, Trigger};
use agentdocker_core::{PlanStatus, TagColor};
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

fn create(from: &str, project: &str, title: &str, lane: Option<&str>, tags: &[&str]) -> Request {
    Request::TaskCreate {
        from: from.to_owned(),
        project: Some(project.to_owned()),
        title: title.to_owned(),
        acceptance: String::new(),
        column: None,
        links: Vec::new(),
        board: None,
        lane: lane.map(str::to_owned),
        description: String::new(),
        priority: None,
        size: None,
        due: None,
        external_blocker: String::new(),
        parent: None,
        blocked_by: Vec::new(),
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        plan: None,
    }
}

fn card(response: Response) -> Task {
    match response {
        Response::Task { task } => task,
        other => panic!("{other:?}"),
    }
}

struct Fixture {
    _dir: TempDir,
    daemon: Arc<Daemon>,
    work: String,
    agent: AgentRecord,
    peer: AgentRecord,
}

async fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let daemon = open(&dir);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let agent = register(&daemon, "alice", &work).await;
    let peer = register(&daemon, "bob", &work).await;
    assert!(matches!(
        daemon
            .handle(Request::Me {
                workdir: Some(work.clone()),
            })
            .await,
        Response::Agent { .. }
    ));
    Fixture {
        work: work.display().to_string(),
        _dir: dir,
        daemon,
        agent,
        peer,
    }
}

/// The person's new words become tags, coloured; an agent's unknown tag
/// is refused with the catalog named, until somebody makes it; a rename
/// follows the tag onto every card, and a delete takes it off.
#[tokio::test]
async fn tags_are_the_projects_and_follow_their_cards() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Fix login", None, &["UI"]))
            .await,
    );
    assert_eq!(filed.tags, ["ui"]);
    let Response::Tags { tags } = d
        .handle(Request::Tags {
            project: Some(f.work.clone()),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(tags.len(), 1);
    assert_ne!(tags[0].color, TagColor::Gray, "a new tag starts coloured");
    let refused = d
        .handle(create(
            f.agent.id.as_str(),
            &f.work,
            "Wire API",
            None,
            &["api"],
        ))
        .await;
    assert!(
        matches!(&refused, Response::Error { code: ErrorCode::Invalid, message, .. } if message.contains("ui")),
        "{refused:?}"
    );
    assert!(matches!(
        d.handle(Request::TagSave {
            from: f.agent.id.to_string(),
            project: None,
            name: "api".into(),
            color: Some(TagColor::Teal),
            rename: None,
        })
        .await,
        Response::Tag { .. }
    ));
    card(
        d.handle(create(
            f.agent.id.as_str(),
            &f.work,
            "Wire API",
            None,
            &["api"],
        ))
        .await,
    );
    // Renaming is the person's; it follows the tag onto the card.
    assert!(matches!(
        d.handle(Request::TagSave {
            from: f.agent.id.to_string(),
            project: None,
            name: "ui".into(),
            color: None,
            rename: Some("frontend".into()),
        })
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        d.handle(Request::TagSave {
            from: HUMAN.into(),
            project: Some(f.work.clone()),
            name: "ui".into(),
            color: None,
            rename: Some("frontend".into()),
        })
        .await,
        Response::Tag { .. }
    ));
    let Response::TaskDetail { task, .. } = d
        .handle(Request::TaskGet {
            task: filed.id.to_string(),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(task.tags, ["frontend"]);
    assert!(matches!(
        d.handle(Request::TagDelete {
            from: HUMAN.into(),
            project: Some(f.work.clone()),
            name: "frontend".into(),
        })
        .await,
        Response::Ok
    ));
    let Response::TaskDetail { task, .. } = d
        .handle(Request::TaskGet {
            task: filed.id.to_string(),
        })
        .await
    else {
        panic!()
    };
    assert!(task.tags.is_empty());
}

/// Search forgives a slip and answers a key exactly.
#[tokio::test]
async fn search_finds_cards_by_words_and_keys() {
    let f = fixture().await;
    let d = &f.daemon;
    let login = card(
        d.handle(create(HUMAN, &f.work, "Fix the login page", None, &[]))
            .await,
    );
    card(
        d.handle(create(HUMAN, &f.work, "Write release notes", None, &[]))
            .await,
    );
    let search = |query: &str| {
        let d = d.clone();
        let project = f.work.clone();
        let query = query.to_owned();
        async move {
            match d
                .handle(Request::TaskSearch {
                    query,
                    project: Some(project),
                    archived: false,
                    limit: 10,
                })
                .await
            {
                Response::Tasks { tasks, .. } => tasks,
                other => panic!("{other:?}"),
            }
        }
    };
    let found = search("logn page").await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, login.id);
    let found = search(&login.key).await;
    assert_eq!(found.len(), 1);
    assert!(search("billing").await.is_empty());
    assert!(matches!(
        d.handle(Request::TaskSearch {
            query: "a".into(),
            project: None,
            archived: false,
            limit: 10,
        })
        .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
}

/// An agent writes a plan; a card carries it out by its title; the plan
/// lists the card, and the card's detail names the plan.
#[tokio::test]
async fn plans_are_written_and_carried_out_by_cards() {
    let f = fixture().await;
    let d = &f.daemon;
    let Response::Plan { plan, .. } = d
        .handle(Request::PlanSave {
            from: f.agent.id.to_string(),
            project: None,
            plan: None,
            title: Some("Auth rewrite".into()),
            body: Some("# Auth\n\nTokens, then sessions.".into()),
            status: None,
            revision: None,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(plan.status, PlanStatus::Draft);
    let mut request = create(f.agent.id.as_str(), &f.work, "Tokens", None, &[]);
    if let Request::TaskCreate { plan: words, .. } = &mut request {
        *words = Some("auth rewrite".into());
    }
    let filed = card(d.handle(request).await);
    assert_eq!(filed.plan.as_deref(), Some(plan.id.as_str()));
    let Response::Plan { plan: read, tasks } = d
        .handle(Request::PlanGet {
            plan: plan.id.clone(),
        })
        .await
    else {
        panic!()
    };
    assert!(read.body.contains("Tokens, then sessions"));
    assert_eq!(tasks.len(), 1);
    let Response::Plans { plans } = d
        .handle(Request::Plans {
            project: Some(f.work.clone()),
            archived: false,
        })
        .await
    else {
        panic!()
    };
    assert!(plans[0].body.is_empty(), "lists leave the body out");
    let Response::TaskDetail { plan: named, .. } = d
        .handle(Request::TaskGet {
            task: filed.id.to_string(),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(named.map(|p| p.id), Some(plan.id.clone()));
    // Archived, it leaves the list unless asked for.
    assert!(matches!(
        d.handle(Request::PlanSave {
            from: HUMAN.into(),
            project: None,
            plan: Some(plan.id.clone()),
            title: None,
            body: None,
            status: Some(PlanStatus::Archived),
            revision: None,
        })
        .await,
        Response::Plan { .. }
    ));
    let Response::Plans { plans } = d
        .handle(Request::Plans {
            project: Some(f.work.clone()),
            archived: false,
        })
        .await
    else {
        panic!()
    };
    assert!(plans.is_empty());
}

/// Two writers of one plan: an edit of its text names the revision it
/// was written from. Written from the revision the plan is at, it is
/// kept and the revision moves on. Written from an older reading, it is
/// refused with who changed which sections since, and the plan keeps
/// what the other writer wrote: neither loses a section without being
/// told. A text with no revision named is refused; a change of status
/// needs none and puts nobody's reading of the text out of date.
#[tokio::test]
async fn a_plan_edit_written_from_an_older_reading_is_refused_with_what_changed() {
    let f = fixture().await;
    let d = &f.daemon;
    let lead = f.agent.id.to_string();
    let peer = f.peer.id.to_string();
    let save = |from: &str, plan: Option<&str>, body: Option<&str>, revision: Option<u64>| {
        Request::PlanSave {
            from: from.to_owned(),
            project: None,
            plan: plan.map(str::to_owned),
            title: plan.is_none().then(|| "Where the work stands".to_owned()),
            body: body.map(str::to_owned),
            status: None,
            revision,
        }
    };
    let first = "Opening.\n\n## Lead\nnothing yet\n\n## Reviewer\nnothing yet\n";
    let Response::Plan { plan, .. } = d.handle(save(&lead, None, Some(first), None)).await else {
        panic!("no plan")
    };
    assert_eq!(plan.revision, 1, "a new plan is at revision one");
    let id = plan.id.as_str();

    // Both read revision 1. The reviewer writes its section first.
    let reviewers = first.replace("## Reviewer\nnothing yet", "## Reviewer\nPASS at abc123");
    let Response::Plan { plan: second, .. } = d
        .handle(save(&peer, Some(id), Some(&reviewers), Some(1)))
        .await
    else {
        panic!("the reviewer's edit")
    };
    assert_eq!(second.revision, 2);

    // The lead's edit, written from revision 1, would put the old
    // Reviewer section back.
    let leads = first.replace("## Lead\nnothing yet", "## Lead\nmerged");
    let refused = d.handle(save(&lead, Some(id), Some(&leads), Some(1))).await;
    let Response::Error {
        code: ErrorCode::Conflict,
        message,
        details: Some(details),
    } = &refused
    else {
        panic!("not refused: {refused:?}")
    };
    assert!(
        message.contains("revision 1") && message.contains("now at revision 2"),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "{} changed `Reviewer` (revision 2)",
            f.peer.spec.name
        )),
        "{message}"
    );
    assert!(message.contains("Nothing was written"), "{message}");
    assert_eq!(details["revision"], 2);
    assert_eq!(details["since"][0]["sections"][0], "Reviewer");
    let read = |d: Arc<Daemon>, id: String| async move {
        match d.handle(Request::PlanGet { plan: id }).await {
            Response::Plan { plan, .. } => plan,
            other => panic!("{other:?}"),
        }
    };
    let kept = read(d.clone(), id.to_owned()).await;
    assert_eq!(kept.body, reviewers, "the reviewer's text is still there");
    assert_eq!(kept.revision, 2);

    // Told, the lead reads it again and makes its edit on that.
    let both = kept.body.replace("## Lead\nnothing yet", "## Lead\nmerged");
    let Response::Plan { plan: third, .. } = d
        .handle(save(&lead, Some(id), Some(&both), Some(kept.revision)))
        .await
    else {
        panic!("the lead's second try")
    };
    assert_eq!(third.revision, 3);
    assert!(third.body.contains("PASS at abc123") && third.body.contains("## Lead\nmerged"));
    assert_eq!(
        third
            .edits
            .iter()
            .map(|edit| (edit.revision, edit.sections.join(",")))
            .collect::<Vec<_>>(),
        [(2, "Reviewer".to_owned()), (3, "Lead".to_owned())]
    );

    // A text with no revision named is refused, and says which to name.
    let unnamed = d.handle(save(&lead, Some(id), Some("gone"), None)).await;
    assert!(
        matches!(&unnamed, Response::Error { code: ErrorCode::Invalid, message, .. }
            if message.contains("revision 3")),
        "{unnamed:?}"
    );
    // A change of status names none and leaves the text's revision.
    let Response::Plan { plan: archived, .. } = d
        .handle(Request::PlanSave {
            from: HUMAN.into(),
            project: None,
            plan: Some(id.to_owned()),
            title: None,
            body: None,
            status: Some(PlanStatus::Active),
            revision: None,
        })
        .await
    else {
        panic!("a status change")
    };
    assert_eq!(
        (archived.revision, archived.status),
        (3, PlanStatus::Active)
    );
    assert_eq!(read(d.clone(), id.to_owned()).await.body, both);
    // Lists carry the revision and neither the text nor its edits.
    let Response::Plans { plans } = d
        .handle(Request::Plans {
            project: Some(f.work.clone()),
            archived: false,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(plans[0].revision, 3);
    assert!(plans[0].body.is_empty() && plans[0].edits.is_empty());
}

/// A file is kept, linked to a card, read back as text or bytes, a new
/// version under the same name, unlinked, and deleted only by its
/// uploader or the person.
#[tokio::test]
async fn files_are_kept_linked_and_deleted_by_their_owner() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = card(d.handle(create(HUMAN, &f.work, "Design", None, &[])).await);
    let Response::File { file } = d
        .handle(Request::FilePut {
            from: f.agent.id.to_string(),
            project: None,
            name: "notes.md".into(),
            media_type: None,
            text: Some("# Notes".into()),
            base64: None,
            task: Some(filed.key.clone()),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(file.media_type, "text/markdown");
    assert_eq!(file.tasks, std::slice::from_ref(&filed.id));
    let Response::Files { files } = d
        .handle(Request::Files {
            project: None,
            task: Some(filed.id.to_string()),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(files.len(), 1);
    let Response::FileContent { text, .. } = d
        .handle(Request::FileGet {
            file: file.id.clone(),
        })
        .await
    else {
        panic!()
    };
    assert_eq!(text.as_deref(), Some("# Notes"));
    // The same name is a new version of the same file.
    let Response::File { file: again } = d
        .handle(Request::FilePut {
            from: f.agent.id.to_string(),
            project: None,
            name: "notes.md".into(),
            media_type: None,
            text: Some("# Notes, v2".into()),
            base64: None,
            task: None,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(again.id, file.id);
    assert_eq!(
        again.tasks,
        std::slice::from_ref(&filed.id),
        "its links kept"
    );
    // Bytes that are not text come back as base64.
    let Response::File { file: image } = d
        .handle(Request::FilePut {
            from: f.agent.id.to_string(),
            project: None,
            name: "shot.png".into(),
            media_type: None,
            text: None,
            base64: Some("iVBORw0KGgo=".into()),
            task: None,
        })
        .await
    else {
        panic!()
    };
    let Response::FileContent { text, base64, .. } = d
        .handle(Request::FileGet {
            file: image.id.clone(),
        })
        .await
    else {
        panic!()
    };
    assert!(text.is_none());
    assert_eq!(base64.as_deref(), Some("iVBORw0KGgo="));
    assert!(matches!(
        d.handle(Request::FilePut {
            from: f.agent.id.to_string(),
            project: None,
            name: "../escape".into(),
            media_type: None,
            text: Some("x".into()),
            base64: None,
            task: None,
        })
        .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    let Response::File { file: unlinked } = d
        .handle(Request::FileLink {
            from: f.agent.id.to_string(),
            file: file.id.clone(),
            task: filed.id.to_string(),
            unlink: true,
        })
        .await
    else {
        panic!()
    };
    assert!(unlinked.tasks.is_empty());
    assert!(matches!(
        d.handle(Request::FileDelete {
            from: f.peer.id.to_string(),
            file: file.id.clone(),
        })
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        d.handle(Request::FileDelete {
            from: HUMAN.into(),
            file: file.id.clone(),
        })
        .await,
        Response::Ok
    ));
    assert!(matches!(
        d.handle(Request::FileGet {
            file: file.id.clone()
        })
        .await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

/// Rules are the person's. An enter rule comments on a card the person
/// moves into its lane (and not on a rule's own move); an idle rule acts
/// once a stay; a move rule's move does not set off another rule.
#[tokio::test]
async fn rules_act_on_entry_and_on_idle_cards_once() {
    let f = fixture().await;
    let d = &f.daemon;
    let rule = |from: &str, name: &str, trigger: Trigger, action: RuleAction| Request::RuleCreate {
        from: from.to_owned(),
        project: Some(f.work.clone()),
        board: None,
        name: name.to_owned(),
        trigger,
        action,
    };
    assert!(matches!(
        d.handle(rule(
            f.agent.id.as_str(),
            "Nope",
            Trigger::Enter {
                lane: "review".into()
            },
            RuleAction::Archive
        ))
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    let Response::Rule { rule: noted } = d
        .handle(rule(
            HUMAN,
            "Review note",
            Trigger::Enter {
                lane: "Review".into(),
            },
            RuleAction::Comment {
                text: "Ready for eyes".into(),
            },
        ))
        .await
    else {
        panic!()
    };
    assert_eq!(
        noted.trigger,
        Trigger::Enter {
            lane: "review".into()
        },
        "a lane's name made its slug"
    );
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Ship it", Some("ready"), &[]))
            .await,
    );
    card(
        d.handle(Request::TaskMove {
            agent: HUMAN.into(),
            task: filed.id.to_string(),
            column: None,
            to: Some("review".into()),
            after: None,
            before: None,
            comment: None,
        })
        .await,
    );
    let comments = |d: &Arc<Daemon>, id: &TaskId| {
        let d = d.clone();
        let id = id.to_string();
        async move {
            match d.handle(Request::TaskGet { task: id }).await {
                Response::TaskDetail { comments, task, .. } => (comments, task),
                other => panic!("{other:?}"),
            }
        }
    };
    let (said, task) = comments(d, &filed.id).await;
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].body, "Ready for eyes");
    assert_eq!(said[0].author, "rule:Review note");
    assert!(task.fired.contains(&noted.id));

    // An idle rule: Review for three days moves it back to Ready. Its
    // move does not set off the enter rule on Ready.
    assert!(matches!(
        d.handle(rule(
            HUMAN,
            "Stale review",
            Trigger::Idle {
                lane: "review".into(),
                days: 3
            },
            RuleAction::Move {
                lane: "ready".into()
            },
        ))
        .await,
        Response::Rule { .. }
    ));
    assert!(matches!(
        d.handle(rule(
            HUMAN,
            "Ready note",
            Trigger::Enter {
                lane: "ready".into()
            },
            RuleAction::Comment {
                text: "Back for the taking".into(),
            },
        ))
        .await,
        Response::Rule { .. }
    ));
    let starts = lock(&d.state).sweep_rules(Utc::now());
    assert!(starts.is_empty());
    assert_eq!(
        comments(d, &filed.id).await.1.lane.as_deref(),
        Some("review"),
        "not idle yet"
    );
    let later = Utc::now() + chrono::Duration::days(4);
    lock(&d.state).sweep_rules(later);
    let (said, task) = comments(d, &filed.id).await;
    assert_eq!(task.lane.as_deref(), Some("ready"));
    assert_eq!(said.len(), 1, "a rule's move sets off no rule");
    // Off, a rule does nothing.
    let Response::Rules { rules } = d
        .handle(Request::Rules {
            project: Some(f.work.clone()),
            board: None,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(rules.len(), 3);
    assert!(matches!(
        d.handle(Request::RuleUpdate {
            from: HUMAN.into(),
            rule: noted.id.clone(),
            name: None,
            trigger: None,
            action: None,
            enabled: Some(false),
        })
        .await,
        Response::Rule { rule } if !rule.enabled
    ));
    assert!(matches!(
        d.handle(Request::RuleDelete {
            from: HUMAN.into(),
            rule: noted.id.clone(),
        })
        .await,
        Response::Ok
    ));
}

/// A start that panics, whether the person's or a rule's, leaves the card
/// free to start on again.
#[tokio::test]
async fn a_start_that_panics_leaves_the_card_free_to_start_on_again() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Port it", Some("ready"), &[]))
            .await,
    );
    lock(&d.fail_points).insert("starting card");
    let started = tokio::spawn({
        let d = d.clone();
        let task = filed.id.to_string();
        async move {
            d.handle(Request::TaskStart {
                from: HUMAN.to_owned(),
                task,
                runtime: "no-such-runtime".into(),
                args: Vec::new(),
                workdir: None,
                allow_agentdocker_tools: false,
            })
            .await
        }
    });
    assert!(started.await.unwrap_err().is_panic());
    assert!(
        lock(&d.state).starting_cards.is_empty(),
        "free to start on again"
    );

    // A rule's start, marked as the sweep marks it, in its own task.
    lock(&d.state)
        .starting_cards
        .insert(filed.id.clone(), Some("rule".into()));
    d.spawn_starts(vec![Start {
        rule: None,
        task: filed.id.clone(),
        runtime: "no-such-runtime".into(),
        args: Vec::new(),
        from: HUMAN.to_owned(),
        workdir: None,
        allow_agentdocker_tools: false,
    }]);
    for _ in 0..300 {
        if lock(&d.state).starting_cards.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        lock(&d.state).starting_cards.is_empty(),
        "free to start on again"
    );
}

/// Starting an agent on a card is the person's; an unknown runtime says
/// so and leaves the card free to start on again.
#[tokio::test]
async fn an_agent_is_started_on_a_card_only_by_the_person() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Port it", Some("ready"), &[]))
            .await,
    );
    let start = |from: &str| Request::TaskStart {
        from: from.to_owned(),
        task: filed.id.to_string(),
        runtime: "no-such-runtime".into(),
        args: Vec::new(),
        workdir: None,
        allow_agentdocker_tools: false,
    };
    assert!(matches!(
        d.handle(start(f.agent.id.as_str())).await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        d.handle(start(HUMAN)).await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    assert!(
        lock(&d.state).starting_cards.is_empty(),
        "free to start on again"
    );
}

/// A browser whose user data the system will not list (as macOS will not
/// for a program not allowed to read other apps' data) is said in
/// `runtimes` as an incomplete inventory, and a start on a card still
/// learns which runtimes there are: one closed door is not a failed
/// inventory.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_browser_is_noted_and_costs_neither_runtimes_nor_a_start() {
    use std::os::unix::fs::PermissionsExt;
    /// Gives back what the test took away, so the temp dir can go.
    struct Reopen(std::path::PathBuf);
    impl Drop for Reopen {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let f = fixture().await;
    let d = &f.daemon;
    let chrome = f._dir.path().join("machine/Chrome");
    std::fs::create_dir_all(chrome.join("Default/Extensions")).unwrap();
    std::fs::set_permissions(&chrome, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _reopen = Reopen(chrome.clone());
    if std::fs::read_dir(&chrome).is_ok() {
        // Root: a mode closes nothing, and there is nothing to test.
        return;
    }
    lock(&d.runtime_roots).browser_dirs = vec![agentdocker_host::runtimes::browser::BrowserDir {
        browser: "Chrome".into(),
        path: chrome.clone(),
    }];
    let Response::Runtimes { runtimes } = d.handle(Request::Runtimes).await else {
        panic!("runtimes failed");
    };
    let browser = runtimes
        .iter()
        .find(|r| r.name == "claude-browser")
        .expect("every known runtime is listed");
    assert!(browser.extensions.is_empty());
    assert!(
        browser
            .incomplete
            .iter()
            .any(|n| n.starts_with("Chrome profiles not examined: ")),
        "{:?}",
        browser.incomplete
    );
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Port it", Some("ready"), &[]))
            .await,
    );
    assert!(matches!(
        d.handle(Request::TaskStart {
            from: HUMAN.to_owned(),
            task: filed.id.to_string(),
            runtime: "no-such-runtime".into(),
            args: Vec::new(),
            workdir: None,
            allow_agentdocker_tools: false,
        })
        .await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

/// A card that waits, on an open card or on something off the board, is
/// not started on by the person or by a start rule, as a pull would not
/// take it; once what it waits on clears, both start on it.
#[tokio::test]
async fn a_waiting_card_is_started_on_only_once_it_clears() {
    let f = fixture().await;
    let d = &f.daemon;
    let first = card(
        d.handle(create(HUMAN, &f.work, "Schema first", None, &[]))
            .await,
    );
    let mut filing = create(HUMAN, &f.work, "Port it", Some("ready"), &[]);
    if let Request::TaskCreate {
        blocked_by,
        external_blocker,
        ..
    } = &mut filing
    {
        *blocked_by = vec![first.id.to_string()];
        *external_blocker = "the vendor's sign-off".into();
    }
    let waiting = card(d.handle(filing).await);
    let start = || Request::TaskStart {
        from: HUMAN.into(),
        task: waiting.id.to_string(),
        runtime: "no-such-runtime".into(),
        args: Vec::new(),
        workdir: None,
        allow_agentdocker_tools: false,
    };
    let refused = d.handle(start()).await;
    assert!(
        matches!(&refused, Response::Error { code: ErrorCode::Conflict, message, .. }
            if message.contains(&first.handle())),
        "{refused:?}"
    );
    assert!(matches!(
        d.handle(Request::RuleCreate {
            from: HUMAN.into(),
            project: Some(f.work.clone()),
            board: None,
            name: "Work Ready".into(),
            trigger: Trigger::Enter {
                lane: "ready".into()
            },
            action: RuleAction::Start {
                runtime: "no-such-runtime".into(),
                args: Vec::new(),
                max: 2,
            },
        })
        .await,
        Response::Rule { .. }
    ));
    assert!(
        lock(&d.state).sweep_rules(Utc::now()).is_empty(),
        "a start rule launches nothing on it"
    );

    // The card it waits on ends; the thing off the board still holds it.
    card(
        d.handle(Request::TaskMove {
            agent: HUMAN.into(),
            task: first.id.to_string(),
            column: None,
            to: Some("done".into()),
            after: None,
            before: None,
            comment: None,
        })
        .await,
    );
    let refused = d.handle(start()).await;
    assert!(
        matches!(&refused, Response::Error { code: ErrorCode::Conflict, message, .. }
            if message.contains("off the board")),
        "{refused:?}"
    );
    assert!(lock(&d.state).sweep_rules(Utc::now()).is_empty());

    // Cleared: the person's start gets as far as the runtime, and the
    // rule's sweep starts on it.
    card(
        d.handle(Request::TaskUpdate {
            agent: HUMAN.into(),
            task: waiting.id.to_string(),
            title: None,
            acceptance: None,
            assignee: None,
            links: None,
            description: None,
            priority: None,
            size: None,
            due: None,
            external_blocker: Some(String::new()),
            parent: None,
            blocked_by: None,
            tags: None,
            plan: None,
            expected_updated_at: None,
        })
        .await,
    );
    assert!(matches!(
        d.handle(start()).await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    let starts = lock(&d.state).sweep_rules(Utc::now());
    assert_eq!(
        starts.iter().map(|s| &s.task).collect::<Vec<_>>(),
        [&waiting.id]
    );
}

/// The shared manual/rule path launches the provider's adapter before handing
/// it a card. These executables capture their actual argv/environment; they do
/// not run providers, read accounts, or rely on the host's PATH inventory.
#[cfg(unix)]
#[tokio::test]
async fn card_starts_launch_the_input_adapter_and_queue_the_assignment() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    for (runtime, rule_started) in [("codex", false), ("claude-code", true)] {
        let f = fixture().await;
        let d = &f.daemon;
        let filed = card(
            d.handle(create(
                HUMAN,
                &f.work,
                "Receive this card",
                Some("ready"),
                &[],
            ))
            .await,
        );
        let bin = f._dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let daemon_exe = bin.join("agentd");
        let cli = bin.join("agentdocker");
        let provider = bin.join(runtime);
        std::fs::write(&daemon_exe, "fixture").unwrap();
        let script = "#!/bin/sh\nprintf '%s\\n' \"$AGENTDOCKER_CODEX_INPUT\" \"$AGENTDOCKER_CLAUDE_CHANNEL_INPUT\" \"$@\" > launch.txt\nexec /bin/sleep 30\n";
        for path in [&cli, &provider] {
            std::fs::write(path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut start = rules::Start {
            rule: None,
            task: filed.id.clone(),
            runtime: runtime.into(),
            args: vec!["--model".into(), "chosen-model".into()],
            from: HUMAN.into(),
            workdir: Some(f.work.clone().into()),
            allow_agentdocker_tools: false,
        };
        if rule_started {
            let Response::Rule { rule } = d
                .handle(Request::RuleCreate {
                    from: HUMAN.into(),
                    project: Some(f.work.clone()),
                    board: None,
                    name: "Receive Ready".into(),
                    trigger: Trigger::Enter {
                        lane: "ready".into(),
                    },
                    action: RuleAction::Start {
                        runtime: runtime.into(),
                        args: start.args.clone(),
                        max: 1,
                    },
                })
                .await
            else {
                panic!("rule was not created")
            };
            start.rule = Some(rule);
        }
        let Response::Agent { agent } = d
            .start_on_card_command(
                &start,
                provider.clone(),
                Ok(daemon_exe),
                agentdocker_core::runtime::Wiring::Wired,
            )
            .await
        else {
            panic!("card did not start")
        };
        let output = PathBuf::from(&f.work).join("launch.txt");
        let captured = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&output)
                    && text.contains("chosen-model")
                {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let (assigned, queued) = {
            let mut state = lock(&d.state);
            (
                state.resolve_task(filed.id.as_str()).unwrap(),
                state.inboxes.get(&agent.id).map_or(0, |queue| queue.len()),
            )
        };
        // Always stop our fixture before assertions can fail, including the
        // negative control with input preparation disabled.
        let stopped = d
            .handle(Request::Stop {
                agent: agent.id.to_string(),
                force: false,
            })
            .await;
        assert!(!matches!(stopped, Response::Error { .. }), "{stopped:?}");
        let captured = captured.expect("fixture command did not write its arguments");
        let lines: Vec<_> = captured.lines().collect();
        assert_eq!(assigned.assignee.as_ref(), Some(&agent.id));
        assert!(
            agent.launched_by_person(),
            "started by the person, by hand or by their rule"
        );
        assert_eq!(queued, 1, "the card is durably queued once");
        assert_eq!(
            agent.spec.name,
            if runtime == "codex" {
                "codex"
            } else {
                "claude"
            }
        );
        assert!(agent.name_is_generated());
        if runtime == "codex" {
            assert_eq!(lines[..4], ["1", "", "codex-input", "--"]);
            assert_eq!(lines[4], provider.to_str().unwrap());
            assert_eq!(lines[5..], ["-c", "model=\"chosen-model\""]);
        } else {
            assert_eq!(lines[..3], ["", "1", "--mcp-config"]);
            let config: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
            assert_eq!(
                config["mcpServers"]["agentdocker"]["command"],
                cli.to_str().unwrap()
            );
            assert_eq!(
                config["mcpServers"]["agentdocker"]["args"],
                serde_json::json!(["mcp", "--runtime", "claude-code", "--claude-channel"])
            );
            assert_eq!(
                lines[4..],
                [
                    "--dangerously-load-development-channels",
                    "server:agentdocker",
                    "--model",
                    "chosen-model"
                ]
            );
            assert_eq!(assigned.fired, [start.rule.unwrap().id]);
        }
    }
}

#[tokio::test]
async fn card_start_input_failures_leave_the_card_and_registry_unchanged() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Leave me free", Some("ready"), &[]))
            .await,
    );
    let before = lock(&d.state).registry.all().count();
    let bin = f._dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let daemon_exe = bin.join(format!("agentd{}", std::env::consts::EXE_SUFFIX));
    let cli = bin.join(format!("agentdocker{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&daemon_exe, "fixture").unwrap();
    for (runtime, args, installed, code) in [
        ("codex", vec![], false, ErrorCode::Unavailable),
        ("codex", vec!["resume"], true, ErrorCode::Invalid),
        ("claude-code", vec!["--print"], true, ErrorCode::Invalid),
        ("aider", vec![], true, ErrorCode::Unavailable),
    ] {
        if installed {
            std::fs::write(&cli, "fixture").unwrap();
        }
        let start = rules::Start {
            rule: None,
            task: filed.id.clone(),
            runtime: runtime.into(),
            args: args.into_iter().map(str::to_owned).collect(),
            from: HUMAN.into(),
            workdir: Some(f.work.clone().into()),
            allow_agentdocker_tools: false,
        };
        let response = d
            .start_on_card_command(
                &start,
                bin.join(runtime),
                Ok(daemon_exe.clone()),
                agentdocker_core::runtime::Wiring::Wired,
            )
            .await;
        assert!(
            matches!(&response, Response::Error { code: actual, .. } if *actual == code),
            "{response:?}"
        );
        let mut state = lock(&d.state);
        assert_eq!(state.resolve_task(filed.id.as_str()).unwrap(), filed);
        assert_eq!(state.registry.all().count(), before);
        assert!(state.leases.all().is_empty());
    }
}

/// A project offers the five roles without storing anything; only the
/// person changes the palette. A built-in role changed or taken out stays
/// so, and comes back when made again; the person's own is deleted.
#[tokio::test]
async fn a_projects_roles_are_the_five_until_the_person_changes_them() {
    use agentdocker_core::RoleColor;
    let f = fixture().await;
    let d = &f.daemon;
    let catalog = |d: &Arc<Daemon>| {
        let d = d.clone();
        let project = f.work.clone();
        async move {
            match d
                .handle(Request::RoleCatalog {
                    project: Some(project),
                })
                .await
            {
                Response::RoleCatalog { roles } => roles,
                other => panic!("{other:?}"),
            }
        }
    };
    let mut events = d.subscribe_events();
    let roles = catalog(d).await;
    assert_eq!(
        roles.iter().map(|r| r.role.as_str()).collect::<Vec<_>>(),
        ["lead", "implementer", "reviewer", "explorer", "tester"]
    );
    assert!(events.try_recv().is_err(), "a read changes nothing");

    let save =
        |from: &str, role: Option<&str>, name: &str, color: Option<RoleColor>| Request::RoleSave {
            from: from.to_owned(),
            project: Some(f.work.clone()),
            role: role.map(str::to_owned),
            name: name.to_owned(),
            color,
            description: None,
            tools: None,
        };
    assert!(matches!(
        d.handle(save(f.agent.id.as_str(), Some("reviewer"), "Mine", None))
            .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    let Response::RoleDef { role } = d
        .handle(save(
            HUMAN,
            Some("reviewer"),
            "Code review",
            Some(RoleColor::Pink),
        ))
        .await
    else {
        panic!()
    };
    assert_eq!(
        (role.role.as_str(), role.color),
        ("reviewer", RoleColor::Pink)
    );
    let Response::RoleDef { role: docs } = d.handle(save(HUMAN, None, "Docs writer", None)).await
    else {
        panic!()
    };
    assert_eq!(docs.role, "docs-writer");
    assert!(matches!(
        d.handle(save(HUMAN, None, "Reviewer", None)).await,
        Response::Error {
            code: ErrorCode::Conflict,
            ..
        }
    ));

    let delete = |role: &str| Request::RoleDelete {
        from: HUMAN.into(),
        project: Some(f.work.clone()),
        role: role.to_owned(),
    };
    assert!(matches!(d.handle(delete("tester")).await, Response::Ok));
    assert!(matches!(
        d.handle(delete("docs-writer")).await,
        Response::Ok
    ));
    let roles = catalog(d).await;
    assert_eq!(
        roles.iter().map(|r| r.role.as_str()).collect::<Vec<_>>(),
        ["lead", "implementer", "reviewer", "explorer"]
    );
    assert_eq!(roles[2].name, "Code review");
    // Made again, a built-in role comes back.
    assert!(matches!(
        d.handle(save(HUMAN, None, "Tester", None)).await,
        Response::RoleDef { role } if role.role == "tester" && role.color == RoleColor::Green
    ));
    assert!(matches!(
        d.handle(delete("nobody")).await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

/// The person names the tools a role's holders are offered, kept sorted
/// once, and lifts the limit with an empty list; the change is in the
/// event. A name of the wrong shape is refused, and an agent changes none.
#[tokio::test]
async fn a_roles_tools_are_the_persons_to_name_and_lift() {
    let f = fixture().await;
    let d = &f.daemon;
    let save =
        |from: &str, role: Option<&str>, name: &str, tools: Option<&[&str]>| Request::RoleSave {
            from: from.to_owned(),
            project: Some(f.work.clone()),
            role: role.map(str::to_owned),
            name: name.to_owned(),
            color: None,
            description: None,
            tools: tools.map(|tools| tools.iter().map(|&t| t.to_owned()).collect()),
        };
    let changed = |events: &mut tokio::sync::broadcast::Receiver<Event>| {
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventKind::RoleChanged { role, tools, .. } = event.kind {
                seen.push((role, tools));
            }
        }
        seen
    };
    let mut events = d.subscribe_events();

    assert!(matches!(
        d.handle(save(
            f.agent.id.as_str(),
            Some("reviewer"),
            "Reviewer",
            Some(&["review_gate"])
        ))
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    let Response::RoleDef { role } = d
        .handle(save(
            HUMAN,
            Some("reviewer"),
            "Reviewer",
            Some(&["review_gate", "get_task", "review_gate"]),
        ))
        .await
    else {
        panic!("saved")
    };
    let limit = Some(vec!["get_task".to_owned(), "review_gate".to_owned()]);
    assert_eq!(role.tools, limit);
    assert_eq!(
        changed(&mut events),
        [("reviewer".to_owned(), limit.clone())]
    );

    // A rename leaves the tools as they were, and its event says nothing
    // of them.
    let Response::RoleDef { role } = d
        .handle(save(HUMAN, Some("reviewer"), "Code review", None))
        .await
    else {
        panic!("renamed")
    };
    assert_eq!(role.tools, limit);
    assert_eq!(changed(&mut events), [("reviewer".to_owned(), None)]);
    let Response::RoleCatalog { roles } = d
        .handle(Request::RoleCatalog {
            project: Some(f.work.clone()),
        })
        .await
    else {
        panic!("read")
    };
    assert_eq!(roles[2].tools, limit, "kept");

    // A new role can be made limited.
    assert!(matches!(
        d.handle(save(HUMAN, None, "Docs", Some(&["put_file"]))).await,
        Response::RoleDef { role } if role.tools == Some(vec!["put_file".to_owned()])
    ));
    changed(&mut events);

    for bad in [&["Review-Gate"][..], &[""], &["a b"]] {
        assert!(matches!(
            d.handle(save(HUMAN, Some("reviewer"), "Code review", Some(bad)))
                .await,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ));
    }
    assert!(changed(&mut events).is_empty(), "a refusal changes nothing");

    // An empty list lifts the limit; said as an empty list.
    let Response::RoleDef { role } = d
        .handle(save(HUMAN, Some("reviewer"), "Code review", Some(&[])))
        .await
    else {
        panic!("lifted")
    };
    assert_eq!(role.tools, None);
    assert_eq!(
        changed(&mut events),
        [("reviewer".to_owned(), Some(Vec::new()))]
    );
}

/// A memory backdated to when its fact became true is read as of a moment
/// over the request path: not before then, and replaced from when its
/// successor became true; a history search lists the replaced one with what
/// replaced it; a moment to come reads as now; a date after it was kept is
/// refused.
#[tokio::test]
async fn a_projects_memory_is_read_as_it_stood_at_a_moment() {
    let f = fixture().await;
    let d = &f.daemon;
    let now = Utc::now();
    let days = |n: i64| now - chrono::Duration::days(n);
    let add = |text: &str, valid_from, supersedes: Option<String>| Request::MemoryAdd {
        from: f.agent.id.to_string(),
        project: None,
        text: text.into(),
        links: vec![],
        supersedes,
        standing: false,
        forget_after: None,
        roles: vec![],
        valid_from,
    };
    let keep = |request: Request| async move {
        match d.handle(request).await {
            Response::Memory { memory, .. } => memory,
            other => panic!("{other:?}"),
        }
    };
    let old = keep(add("Deploys go out on Fridays", Some(days(10)), None)).await;
    let new = keep(add(
        "Deploys go out on Mondays",
        Some(days(3)),
        Some(old.id.clone()),
    ))
    .await;
    assert!(matches!(
        d.handle(add(
            "A fact from tomorrow",
            Some(now + chrono::Duration::days(1)),
            None
        ))
        .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    let search = |as_of, include_superseded| Request::MemorySearch {
        from: Some(f.agent.id.to_string()),
        project: None,
        query: "deploys".into(),
        limit: None,
        as_of,
        include_superseded,
        min_score: None,
    };
    let found = |response: Response| match response {
        Response::Memories { memories, .. } => {
            memories.into_iter().map(|m| m.id).collect::<Vec<_>>()
        }
        other => panic!("{other:?}"),
    };
    assert!(found(d.handle(search(Some(days(20)), false)).await).is_empty());
    assert_eq!(
        found(d.handle(search(Some(days(5)), false)).await),
        [old.id.as_str()]
    );
    assert_eq!(
        found(d.handle(search(None, false)).await),
        [new.id.as_str()]
    );
    assert_eq!(
        found(
            d.handle(search(Some(now + chrono::Duration::days(30)), false))
                .await
        ),
        [new.id.as_str()],
        "a moment to come reads as now"
    );
    match d.handle(search(None, true)).await {
        Response::MemoryHistory { memories, replaced } => {
            let mut ids: Vec<&str> = memories.iter().map(|m| m.id.as_str()).collect();
            ids.sort();
            let mut both = [old.id.as_str(), new.id.as_str()];
            both.sort();
            assert_eq!(ids, both);
            assert_eq!(replaced[&old.id].by, new.id);
        }
        other => panic!("{other:?}"),
    }
}

/// A memory said to a role reaches that role's holders and the person, and
/// nobody else: not an agent without the role, nor a reader that names
/// nobody. A role the project lacks is refused. A memory replaced by one
/// only reviewers read still stands for everybody else.
#[tokio::test]
async fn a_memory_said_to_a_role_reaches_its_holders_and_the_person() {
    let f = fixture().await;
    let d = &f.daemon;
    assert!(matches!(
        d.handle(Request::RoleAssign {
            from: HUMAN.into(),
            agent: f.peer.id.to_string(),
            add: vec!["reviewer".into()],
            remove: vec![],
            replace: vec![],
        })
        .await,
        Response::Agent { .. }
    ));
    let add = |text: &str, roles: &[&str], supersedes: Option<String>| Request::MemoryAdd {
        from: f.agent.id.to_string(),
        project: None,
        text: text.into(),
        links: vec![],
        supersedes,
        standing: false,
        forget_after: None,
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        valid_from: None,
    };
    let keep = |request: Request| async move {
        match d.handle(request).await {
            Response::Memory { memory, .. } => memory,
            other => panic!("{other:?}"),
        }
    };
    assert!(matches!(
        d.handle(add("Ask for a second pass", &["qa"], None)).await,
        Response::Error { code: ErrorCode::Invalid, message, .. } if message.contains("its roles are")
    ));
    let old = keep(add("Review against the merge base", &[], None)).await;
    let new = keep(add(
        "Review against main's tip",
        &["reviewer"],
        Some(old.id.clone()),
    ))
    .await;
    assert_eq!(new.roles, ["reviewer"]);
    let search = |from: Option<String>| Request::MemorySearch {
        from,
        project: Some(f.work.clone()),
        query: "review".into(),
        limit: None,
        as_of: None,
        include_superseded: false,
        min_score: None,
    };
    let found = |response: Response| match response {
        Response::Memories { memories, .. } => {
            memories.into_iter().map(|m| m.id).collect::<Vec<_>>()
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(
        found(d.handle(search(Some(f.peer.id.to_string()))).await),
        [new.id.as_str()]
    );
    assert_eq!(
        found(d.handle(search(Some(HUMAN.into()))).await),
        [new.id.as_str()]
    );
    assert_eq!(
        found(d.handle(search(Some(f.agent.id.to_string()))).await),
        [old.id.as_str()],
        "the replaced one stands for an agent without the role"
    );
    assert_eq!(found(d.handle(search(None)).await), [old.id.as_str()]);
    let profile = |from: &str| Request::MemoryProfile {
        from: Some(from.to_owned()),
        project: None,
        max_chars: None,
        as_of: None,
    };
    assert_eq!(
        found(d.handle(profile(f.peer.id.as_str())).await),
        [new.id.as_str()]
    );
    assert_eq!(
        found(d.handle(profile(f.agent.id.as_str())).await),
        [old.id.as_str()]
    );

    // Roles are a project's own: a reviewer of another project reads this
    // one's memory as anybody would, and cannot replace a memory said only
    // to this project's reviewers.
    let elsewhere = f._dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let stranger = register(d, "carol", &elsewhere).await;
    assert!(matches!(
        d.handle(Request::RoleAssign {
            from: HUMAN.into(),
            agent: stranger.id.to_string(),
            add: vec!["reviewer".into()],
            remove: vec![],
            replace: vec![],
        })
        .await,
        Response::Agent { .. }
    ));
    assert_eq!(
        found(d.handle(search(Some(stranger.id.to_string()))).await),
        [old.id.as_str()]
    );
    assert_eq!(
        found(
            d.handle(Request::MemoryProfile {
                from: Some(stranger.id.to_string()),
                project: Some(f.work.clone()),
                max_chars: None,
                as_of: None,
            })
            .await
        ),
        [old.id.as_str()]
    );
    assert!(matches!(
        d.handle(Request::MemoryAdd {
            from: stranger.id.to_string(),
            project: Some(f.work.clone()),
            text: "Review against a tag".into(),
            links: vec![],
            supersedes: Some(new.id.clone()),
            standing: false,
            forget_after: None,
            roles: vec![],
            valid_from: None,
        })
        .await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
}

/// An agent keeps a memory in its own project; another finds it by its
/// words and in the profile; a newer one replaces it; only its author or
/// the person forgets it; a secret is never kept.
#[tokio::test]
async fn a_projects_memory_is_kept_found_replaced_and_forgotten() {
    let f = fixture().await;
    let d = &f.daemon;
    let add = |from: String, text: &str, supersedes: Option<String>| Request::MemoryAdd {
        from,
        project: None,
        text: text.into(),
        links: vec![],
        supersedes,
        standing: false,
        forget_after: None,
        roles: vec![],
        valid_from: None,
    };
    let Response::Memory { memory: first, .. } = d
        .handle(add(
            f.agent.id.to_string(),
            "Deploys go out on Fridays",
            None,
        ))
        .await
    else {
        panic!("kept")
    };
    let search = |query: &str| Request::MemorySearch {
        from: Some(f.peer.id.to_string()),
        project: None,
        query: query.into(),
        limit: None,
        as_of: None,
        include_superseded: false,
        min_score: None,
    };
    let Response::Memories { memories, .. } = d.handle(search("deploys friday")).await else {
        panic!()
    };
    assert_eq!(memories.len(), 1, "a peer of the project finds it");
    assert_eq!(memories[0].id, first.id);

    let Response::Memory { memory: second, .. } = d
        .handle(add(
            f.peer.id.to_string(),
            "Deploys go out on Mondays now",
            Some(first.id[..6].to_owned()),
        ))
        .await
    else {
        panic!("replaced")
    };
    assert_eq!(second.supersedes.as_deref(), Some(first.id.as_str()));
    let Response::Memories { memories, .. } = d
        .handle(Request::MemoryProfile {
            from: Some(f.agent.id.to_string()),
            project: None,
            max_chars: None,
            as_of: None,
        })
        .await
    else {
        panic!()
    };
    let ids: Vec<&str> = memories.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [second.id.as_str()],
        "the replaced one is no longer said"
    );

    assert!(matches!(
        d.handle(add(
            f.agent.id.to_string(),
            "the key is sk-abcdefghijklmnopqrstuvwx",
            None
        ))
        .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    assert!(matches!(
        d.handle(Request::MemoryForget {
            from: f.agent.id.to_string(),
            memory: second.id.clone(),
        })
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        d.handle(Request::MemoryForget {
            from: HUMAN.into(),
            memory: second.id.clone(),
        })
        .await,
        Response::Ok
    ));
    let Response::Memories { memories, .. } = d.handle(search("mondays")).await else {
        panic!()
    };
    assert!(memories.is_empty(), "forgotten for good");

    // Kept by the agent in another project: not its to forget from here,
    // by full id or by prefix.
    let other = std::path::Path::new(&f.work).join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    let Response::Memory {
        memory: elsewhere, ..
    } = d
        .handle(Request::MemoryAdd {
            from: f.agent.id.to_string(),
            project: Some(other.display().to_string()),
            text: "a fact of another project".into(),
            links: vec![],
            supersedes: None,
            standing: false,
            forget_after: None,
            roles: vec![],
            valid_from: None,
        })
        .await
    else {
        panic!("kept elsewhere")
    };
    assert_ne!(
        Some(&elsewhere.project),
        f.agent.project.as_ref().map(|p| p.id()).as_ref()
    );
    for reference in [elsewhere.id.clone(), elsewhere.id[..6].to_owned()] {
        assert!(
            !matches!(
                d.handle(Request::MemoryForget {
                    from: f.agent.id.to_string(),
                    memory: reference.clone(),
                })
                .await,
                Response::Ok
            ),
            "{reference}"
        );
    }
}

/// Any agent of the project retires a memory another kept: it is no
/// longer said, the history says who retired it and why, and the journal
/// has a line. Forgetting the retirement brings the memory back, and is
/// its author's, the retired memory's author's or the person's to do. A
/// retirement is neither retired nor replaced, and an agent retires
/// nothing in a project that is not its own.
#[tokio::test]
async fn any_agent_of_the_project_retires_a_memory_and_forgetting_that_brings_it_back() {
    let f = fixture().await;
    let d = &f.daemon;
    let add = |from: String, project: Option<String>, text: &str, supersedes: Option<String>| {
        Request::MemoryAdd {
            from,
            project,
            text: text.into(),
            links: vec![],
            supersedes,
            standing: true,
            forget_after: None,
            roles: vec![],
            valid_from: None,
        }
    };
    let retire = |from: String, memory: String, reason: &str| Request::MemoryRetire {
        from,
        memory,
        reason: reason.into(),
    };
    let Response::Memory { memory: first, .. } = d
        .handle(add(
            f.agent.id.to_string(),
            None,
            "Deploys go out on Fridays",
            None,
        ))
        .await
    else {
        panic!("kept")
    };
    let said = || async {
        let Response::Memories { memories, .. } = d
            .handle(Request::MemoryProfile {
                from: Some(f.agent.id.to_string()),
                project: None,
                max_chars: None,
                as_of: None,
            })
            .await
        else {
            panic!()
        };
        memories.into_iter().map(|m| m.id).collect::<Vec<_>>()
    };
    let search = |query: &str, history: bool| Request::MemorySearch {
        from: Some(f.agent.id.to_string()),
        project: None,
        query: query.into(),
        limit: None,
        as_of: None,
        include_superseded: history,
        min_score: None,
    };
    assert_eq!(said().await, std::slice::from_ref(&first.id));

    // A reason is asked for.
    assert!(matches!(
        d.handle(retire(f.peer.id.to_string(), first.id.clone(), "  "))
            .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    // The peer did not keep it, and retires it all the same, by a prefix.
    let Response::Memory {
        memory: retirement, ..
    } = d
        .handle(retire(
            f.peer.id.to_string(),
            first.id[..6].to_owned(),
            "Deploys moved to a release train",
        ))
        .await
    else {
        panic!("retired")
    };
    assert!(retirement.retirement);
    assert_eq!(retirement.supersedes.as_deref(), Some(first.id.as_str()));
    assert_eq!(retirement.author, f.peer.id.to_string());
    assert!(said().await.is_empty(), "no longer said");
    for words in ["deploys", "release train"] {
        let Response::Memories { memories, .. } = d.handle(search(words, false)).await else {
            panic!()
        };
        assert!(memories.is_empty(), "{words}");
    }
    let Response::MemoryHistory { memories, replaced } = d.handle(search("deploys", true)).await
    else {
        panic!("history")
    };
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].id, first.id);
    let was = &replaced[&first.id];
    assert_eq!(was.by, retirement.id);
    assert_eq!(
        was.retired,
        Some(agentdocker_core::memory::Retired {
            by: f.peer.id.to_string(),
            reason: "Deploys moved to a release train".into(),
        })
    );
    // The journal has the retiring agent's line.
    let Response::Journal { entries, .. } = d
        .handle(Request::Journal {
            project: f.work.clone(),
            since_seq: None,
            until_seq: None,
            agent: None,
            branch: None,
            kind: None,
            path: None,
            grep: Some("retired memory".into()),
            limit: 20,
            digest: None,
        })
        .await
    else {
        panic!("journal")
    };
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0].summary.contains(&first.id),
        "{}",
        entries[0].summary
    );
    assert!(
        entries[0]
            .summary
            .ends_with("Deploys moved to a release train"),
        "{}",
        entries[0].summary
    );
    assert_eq!(entries[0].agent.as_ref(), Some(&f.peer.id));

    // Already retired; and a retirement is no memory to retire or replace.
    for target in [first.id.clone(), retirement.id.clone()] {
        assert!(
            matches!(
                d.handle(retire(f.agent.id.to_string(), target.clone(), "again"))
                    .await,
                Response::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "{target}"
        );
    }
    assert!(matches!(
        d.handle(add(
            f.agent.id.to_string(),
            None,
            "Deploys go out daily",
            Some(retirement.id.clone())
        ))
        .await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));

    // The retired memory's author brings it back, though the peer wrote
    // the retirement.
    assert!(matches!(
        d.handle(Request::MemoryForget {
            from: f.agent.id.to_string(),
            memory: retirement.id.clone(),
        })
        .await,
        Response::Ok
    ));
    assert_eq!(said().await, std::slice::from_ref(&first.id), "said again");

    // The person retires it; forgetting the memory itself then takes its
    // retirement with it.
    let Response::Memory { memory: again, .. } = d
        .handle(retire(
            HUMAN.into(),
            first.id.clone(),
            "superseded by the runbook",
        ))
        .await
    else {
        panic!("retired by the person")
    };
    assert!(said().await.is_empty());
    assert!(matches!(
        d.handle(Request::MemoryForget {
            from: HUMAN.into(),
            memory: first.id.clone(),
        })
        .await,
        Response::Ok
    ));
    assert!(matches!(
        d.handle(Request::MemoryForget {
            from: HUMAN.into(),
            memory: again.id.clone(),
        })
        .await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));

    // A memory of another project is not this agent's to retire.
    let other = std::path::Path::new(&f.work).join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    let Response::Memory {
        memory: elsewhere, ..
    } = d
        .handle(add(
            f.agent.id.to_string(),
            Some(other.display().to_string()),
            "a fact of another project",
            None,
        ))
        .await
    else {
        panic!("kept elsewhere")
    };
    assert!(matches!(
        d.handle(retire(
            f.peer.id.to_string(),
            elsewhere.id.clone(),
            "not mine to say"
        ))
        .await,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
}

/// The journal is everyone's: read by any agent of the project and told
/// to new sessions with no reader's roles applied. Retiring a memory said
/// to one role therefore puts neither its words nor the reason there, in
/// the entry or in the event that carries it: only its id, for those who
/// can read its history. A memory said to everyone keeps both.
#[tokio::test]
async fn retiring_a_memory_said_to_a_role_keeps_its_words_out_of_the_journal() {
    let f = fixture().await;
    let d = &f.daemon;
    assert!(matches!(
        d.handle(Request::RoleAssign {
            from: HUMAN.into(),
            agent: f.peer.id.to_string(),
            add: vec!["reviewer".into()],
            remove: vec![],
            replace: vec![],
        })
        .await,
        Response::Agent { .. }
    ));
    let add = |text: &str, roles: &[&str]| Request::MemoryAdd {
        from: f.agent.id.to_string(),
        project: None,
        text: text.into(),
        links: vec![],
        supersedes: None,
        standing: true,
        forget_after: None,
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        valid_from: None,
    };
    let keep = |request: Request| async move {
        match d.handle(request).await {
            Response::Memory { memory, .. } => memory,
            other => panic!("{other:?}"),
        }
    };
    let scoped = keep(add(
        "Embargoed findings sit in the vault folder",
        &["reviewer"],
    ))
    .await;
    let open = keep(add("Deploys go out on Fridays", &[])).await;
    let mut events = d.subscribe_events();

    // The agent that kept it does not hold the role: to it, it is not there.
    assert!(matches!(
        d.handle(Request::MemoryRetire {
            from: f.agent.id.to_string(),
            memory: scoped.id.clone(),
            reason: "guessing".into(),
        })
        .await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    let retirement = keep(Request::MemoryRetire {
        from: f.peer.id.to_string(),
        memory: scoped.id.clone(),
        reason: "the vault moved to the escrow share".into(),
    })
    .await;
    assert_eq!(retirement.roles, ["reviewer"]);
    keep(Request::MemoryRetire {
        from: f.peer.id.to_string(),
        memory: open.id.clone(),
        reason: "deploys moved to a release train".into(),
    })
    .await;

    let journal = |reader: Option<&AgentRecord>| Request::Journal {
        project: f.work.clone(),
        since_seq: None,
        until_seq: None,
        agent: None,
        branch: None,
        kind: None,
        path: None,
        grep: None,
        limit: 50,
        digest: reader.map(|reader| agentdocker_core::protocol::DigestRequest {
            reader: reader.id.to_string(),
            max_entries: 50,
            max_chars: 8000,
            max_bytes: None,
            all_branches: true,
            advance: false,
        }),
    };
    let Response::Journal { entries, .. } = d.handle(journal(None)).await else {
        panic!("journal")
    };
    let mut carried = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventKind::JournalAppended { entry } = event.kind {
            carried.push(entry.summary);
        }
    }
    // What an agent without the role is told at its next session start.
    let digest = match d.handle(journal(Some(&f.agent))).await {
        Response::Digest { digest, .. } => format!("{digest:?}"),
        other => panic!("{other:?}"),
    };
    let lines: Vec<String> = entries.iter().map(|e| e.summary.clone()).collect();
    for said in lines.iter().chain(&carried).chain([&digest]) {
        for secret in ["Embargoed", "vault", "escrow"] {
            assert!(!said.contains(secret), "{secret}: {said}");
        }
    }
    for said in [&lines, &carried] {
        let of_scoped: Vec<&String> = said.iter().filter(|l| l.contains(&scoped.id)).collect();
        assert_eq!(of_scoped.len(), 1, "{said:?}");
        assert!(of_scoped[0].contains("said to reviewer only"), "{said:?}");
        // One said to everyone is told in full.
        assert!(
            said.iter().any(|l| l.contains(&open.id)
                && l.contains("Deploys go out on Fridays")
                && l.ends_with("deploys moved to a release train")),
            "{said:?}"
        );
    }
    assert!(digest.contains(&scoped.id), "{digest}");
}

/// A card nobody holds that waits on something off the board is freed by
/// whoever takes it, with a reason: any agent of the card's project, not
/// the one that filed it in particular, whose session may be long gone.
/// What it waited on, what happened and who said so are kept on the card
/// and in the journal and told as an event, all with the pull or not at
/// all. A refusal changes nothing.
#[tokio::test]
async fn whoever_takes_an_unheld_card_says_its_wait_is_over() {
    let f = fixture().await;
    let d = &f.daemon;
    let filed = |title: &str, blocker: &str| {
        let mut filing = create(&f.agent.id.to_string(), &f.work, title, Some("ready"), &[]);
        if let Request::TaskCreate {
            external_blocker, ..
        } = &mut filing
        {
            *external_blocker = blocker.into();
        }
        filing
    };
    let pull = |agent: &AgentRecord, task: &Task, unblock: Option<&str>| Request::TaskPull {
        agent: agent.id.to_string(),
        task: Some(task.id.to_string()),
        take_over_from: None,
        project: None,
        board: None,
        unblock: unblock.map(str::to_owned),
    };
    let refused = |response: Response, code: ErrorCode| {
        assert!(
            matches!(&response, Response::Error { code: got, .. } if *got == code),
            "{response:?}"
        );
    };
    let waiting = card(
        d.handle(filed("Ship the importer", "the vendor's sign-off"))
            .await,
    );
    let read = || async {
        match d
            .handle(Request::TaskGet {
                task: waiting.id.to_string(),
            })
            .await
        {
            Response::TaskDetail {
                task,
                comments,
                history,
                ..
            } => (task, comments, history),
            other => panic!("{other:?}"),
        }
    };

    // As it stands nobody takes it, not the agent that filed it either;
    // saying nothing of what happened is no reason; and an agent of
    // another project does not say so here.
    refused(
        d.handle(pull(&f.agent, &waiting, None)).await,
        ErrorCode::Invalid,
    );
    refused(
        d.handle(pull(&f.peer, &waiting, Some("  "))).await,
        ErrorCode::Invalid,
    );
    let elsewhere = std::path::Path::new(&f.work).join("another-project");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let Response::Agent { agent: outsider } = d
        .handle(Request::Register {
            spec: AgentSpec {
                name: "outsider".into(),
                workdir: Some(elsewhere),
                ..Default::default()
            },
            pid: None,
            session: None,
        })
        .await
    else {
        panic!("registered")
    };
    refused(
        d.handle(pull(&outsider, &waiting, Some("it shipped")))
            .await,
        ErrorCode::Forbidden,
    );
    let (task, comments, _) = read().await;
    assert_eq!(task.external_blocker, "the vendor's sign-off");
    assert!(
        task.assignee.is_none() && comments.is_empty(),
        "nothing changed"
    );

    // The peer, which did not file it, takes it and says what happened.
    let mut events = d.subscribe_events();
    let Response::TaskDetail {
        task: taken, lease, ..
    } = d
        .handle(pull(
            &f.peer,
            &waiting,
            Some("the vendor signed off this morning"),
        ))
        .await
    else {
        panic!("taken")
    };
    assert_eq!(taken.assignee.as_ref(), Some(&f.peer.id));
    assert_eq!(taken.column, Column::InProgress);
    assert!(taken.external_blocker.is_empty() && lease.is_some());
    let (_, comments, history) = read().await;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].author, f.peer.id.to_string());
    for kept in [
        "the vendor's sign-off",
        "the vendor signed off this morning",
    ] {
        assert!(comments[0].body.contains(kept), "{}", comments[0].body);
    }
    assert!(
        history
            .iter()
            .any(|e| matches!(&e.action, TaskAction::Pulled { .. })),
        "{history:?}"
    );
    assert!(
        history.iter().any(
            |e| matches!(&e.action, TaskAction::Commented { comment } if *comment == comments[0].id)
        ),
        "{history:?}"
    );
    let mut told = Vec::new();
    let mut journaled = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event.kind {
            EventKind::TaskUnblocked {
                task,
                by,
                was,
                reason,
                ..
            } => told.push((task, by, was, reason)),
            EventKind::JournalAppended { entry } => journaled.push(entry),
            _ => {}
        }
    }
    assert_eq!(
        told,
        [(
            waiting.id.clone(),
            f.peer.id.to_string(),
            "the vendor's sign-off".to_owned(),
            "the vendor signed off this morning".to_owned()
        )]
    );
    assert_eq!(journaled.len(), 1, "{journaled:?}");
    assert_eq!(journaled[0].agent.as_ref(), Some(&f.peer.id));
    assert!(
        journaled[0].summary.contains("said its wait is over")
            && journaled[0]
                .summary
                .ends_with("the vendor signed off this morning"),
        "{}",
        journaled[0].summary
    );
    let Response::Journal { entries, .. } = d
        .handle(Request::Journal {
            project: f.work.clone(),
            since_seq: None,
            until_seq: None,
            agent: None,
            branch: None,
            kind: None,
            path: None,
            grep: Some("said its wait is over".into()),
            limit: 20,
            digest: None,
        })
        .await
    else {
        panic!("journal")
    };
    assert_eq!(entries.len(), 1, "kept, with its place in the journal");
    assert_eq!(entries[0].seq, journaled[0].seq);

    // Its holder taking it again renews it, and has nothing to unblock; a
    // card that waits on nothing is not unblocked; one somebody holds is
    // its holder's.
    assert!(matches!(
        d.handle(pull(&f.peer, &waiting, Some("again"))).await,
        Response::TaskDetail { .. }
    ));
    let free = card(d.handle(filed("Write the changelog", "")).await);
    refused(
        d.handle(pull(&f.peer, &free, Some("nothing was in the way")))
            .await,
        ErrorCode::Invalid,
    );
    refused(
        d.handle(pull(&f.agent, &waiting, Some("mine now"))).await,
        ErrorCode::Conflict,
    );
    // Not with a take-over, and not without a card named.
    refused(
        d.handle(Request::TaskPull {
            agent: f.agent.id.to_string(),
            task: None,
            take_over_from: None,
            project: None,
            board: None,
            unblock: Some("anything".into()),
        })
        .await,
        ErrorCode::Invalid,
    );
    refused(
        d.handle(Request::TaskPull {
            agent: f.agent.id.to_string(),
            task: Some(waiting.id.to_string()),
            take_over_from: Some(f.peer.id.to_string()),
            project: None,
            board: None,
            unblock: Some("anything".into()),
        })
        .await,
        ErrorCode::Invalid,
    );
}

/// `mine` is the person's cards and those held by the agents they launched:
/// for the person, or a reader who names nobody. An agent asking means its
/// own, as `me` does; a holder nobody says the person launched is not
/// guessed into it.
#[tokio::test]
async fn mine_is_the_persons_cards_and_their_agents() {
    let f = fixture().await;
    let d = &f.daemon;
    let Response::Agent { agent: carol } = d
        .handle(Request::Register {
            spec: AgentSpec {
                name: "carol".into(),
                workdir: Some(f.work.clone().into()),
                labels: [(
                    agentdocker_core::agent::LAUNCHED_BY_LABEL.to_owned(),
                    HUMAN.to_owned(),
                )]
                .into(),
                ..AgentSpec::default()
            },
            pid: None,
            session: None,
        })
        .await
    else {
        panic!("carol registers")
    };
    assert!(carol.launched_by_person());
    let mut held = Vec::new();
    for (title, holder) in [
        ("The person's", Some("user")),
        ("Carol's", Some("carol")),
        ("Alice's", Some("alice")),
        ("Nobody's", None),
    ] {
        let filed = card(
            d.handle(create(HUMAN, &f.work, title, Some("ready"), &[]))
                .await,
        );
        if let Some(holder) = holder {
            card(
                d.handle(Request::TaskUpdate {
                    agent: HUMAN.to_owned(),
                    task: filed.id.to_string(),
                    title: None,
                    acceptance: None,
                    assignee: Some(holder.to_owned()),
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
                .await,
            );
        }
        held.push(filed);
    }
    let list = |assignee: &str, agent: Option<&str>| Request::Tasks {
        project: Some(f.work.clone()),
        column: None,
        archived: false,
        offset: 0,
        limit: 0,
        board: None,
        lane: None,
        assignee: Some(assignee.to_owned()),
        agent: agent.map(str::to_owned),
        open: false,
        query: None,
        tag: None,
    };
    let titles = |response: Response| match response {
        Response::Tasks { tasks, .. } => {
            let mut titles: Vec<String> = tasks.into_iter().map(|t| t.title).collect();
            titles.sort();
            titles
        }
        other => panic!("{other:?}"),
    };
    for reader in [None, Some(HUMAN)] {
        assert_eq!(
            titles(d.handle(list("mine", reader)).await),
            ["Carol's", "The person's"],
            "{reader:?}"
        );
    }
    assert_eq!(
        titles(d.handle(list("mine", Some("alice"))).await),
        ["Alice's"],
        "an agent's own, as `me`"
    );
    assert_eq!(
        titles(d.handle(list("mine", Some(carol.id.as_str()))).await),
        ["Carol's"]
    );
    assert!(matches!(
        d.handle(list("mine", Some("nobody-such"))).await,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    // `me` still wants the reader named.
    assert!(matches!(
        d.handle(list("me", None)).await,
        Response::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
}

/// Put a runtime's command-line tool on the daemon's search path, or take
/// it off: what "installed here" is to the inventory.
#[cfg(unix)]
fn install(f: &Fixture, clis: &[&str]) {
    use std::os::unix::fs::PermissionsExt;
    let bin = f._dir.path().join("bin");
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).unwrap();
    for cli in clis {
        let path = bin.join(cli);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut roots = lock(&f.daemon.runtime_roots);
    roots.path = vec![bin];
    roots.install_dirs = Vec::new();
    roots.versions = false;
}

fn shown(response: Response) -> agentdocker_core::crew::CrewView {
    match response {
        Response::Crew { crew } => crew,
        other => panic!("{other:?}"),
    }
}

fn refused(response: Response) -> (ErrorCode, String) {
    match response {
        Response::Error { code, message, .. } => (code, message),
        other => panic!("{other:?}"),
    }
}

/// A project with no team saved is shown the one the daemon proposes from
/// what is installed, or why it proposes none. Accepting it saves what was
/// shown, by its key: a proposal that is no longer the one for what is
/// installed is refused. Once saved, the team is shown as saved whatever
/// is installed later, and there is no proposal left to accept.
#[cfg(unix)]
#[tokio::test]
async fn a_project_is_shown_a_proposed_team_until_the_person_saves_one() {
    let f = fixture().await;
    let d = &f.daemon;
    let read = || Request::Crew {
        project: Some(f.work.clone()),
    };
    let accept = |key: &str| Request::CrewAccept {
        from: HUMAN.into(),
        project: Some(f.work.clone()),
        proposal: key.to_owned(),
    };

    // Nothing a member can run on is installed.
    install(&f, &[]);
    let none = shown(d.handle(read()).await);
    assert_eq!(none.revision, 0);
    assert!(none.members.is_empty() && none.proposal.is_none());
    assert_eq!(
        none.unavailable.as_deref(),
        Some(agentdocker_core::crew::NOTHING_TO_PROPOSE)
    );
    let (code, _) = refused(d.handle(accept("anything")).await);
    assert_eq!(code, ErrorCode::Unavailable);

    // One vendor: both members on it, and said to be a same-vendor team.
    install(&f, &["codex"]);
    let one = shown(d.handle(read()).await);
    assert!(one.same_vendor);
    let one_key = one.proposal.clone().unwrap();

    // Two vendors.
    install(&f, &["claude", "codex"]);
    let both = shown(d.handle(read()).await);
    let key = both.proposal.clone().unwrap();
    assert_eq!(
        key,
        format!(
            "writer=claude-code:implementer,reviewer=codex:reviewer@{}",
            both.project.as_str()
        )
    );
    assert!(!both.same_vendor);
    assert!(both.members.iter().all(|m| m.id.is_none() && m.installed));

    // The proposal shown while only Codex was installed is not the one
    // there is now: it is not saved in its place.
    let (code, why) = refused(d.handle(accept(&one_key)).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(why.contains("what is installed has changed"), "{why}");
    assert_eq!(
        shown(d.handle(read()).await).revision,
        0,
        "nothing was saved"
    );

    let saved = shown(d.handle(accept(&key)).await);
    assert_eq!(saved.revision, 1);
    assert!(saved.proposal.is_none());
    assert_eq!(
        saved
            .members
            .iter()
            .map(|m| (m.name.as_str(), m.runtime.as_str(), m.roles.join("+")))
            .collect::<Vec<_>>(),
        [
            ("writer", "claude-code", "implementer".to_owned()),
            ("reviewer", "codex", "reviewer".to_owned()),
        ]
    );
    let ids: Vec<_> = saved
        .members
        .iter()
        .map(|m| m.id.clone().unwrap())
        .collect();
    assert_ne!(ids[0], ids[1]);

    // Codex goes: the saved team is shown as saved, its reviewer not
    // installed, and nobody is put in its place.
    install(&f, &["claude"]);
    let later = shown(d.handle(read()).await);
    assert_eq!(later.revision, 1);
    assert_eq!(
        later
            .members
            .iter()
            .map(|m| m.installed)
            .collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(
        later
            .members
            .iter()
            .map(|m| m.id.clone().unwrap())
            .collect::<Vec<_>>(),
        ids
    );
    let (code, why) = refused(d.handle(accept(&key)).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(why.contains("has a team saved (revision 1)"), "{why}");

    // It is in the daemon's home: a daemon opened again has it.
    let dir = f._dir;
    drop(f.daemon);
    let reopened = open(&dir);
    let again = shown(
        reopened
            .handle(Request::Crew {
                project: Some(f.work.clone()),
            })
            .await,
    );
    assert_eq!(again.revision, 1);
    assert_eq!(
        again
            .members
            .iter()
            .map(|m| m.id.clone().unwrap())
            .collect::<Vec<_>>(),
        ids
    );
}

/// A proposal is accepted for the project it was shown for and no other.
/// Two projects on one machine are proposed the same members, so a key
/// that named the members alone let one project's proposal be saved as
/// another's: the command copied from a read of one, run in the other's
/// folder. The key names its project; the other project refuses it and
/// saves nothing, and what is installed changing still refuses it where
/// it was shown.
#[cfg(unix)]
#[tokio::test]
async fn a_proposal_is_accepted_only_for_the_project_it_was_shown_for() {
    let f = fixture().await;
    let d = &f.daemon;
    let other = f._dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other = other.display().to_string();
    let read = |project: &str| Request::Crew {
        project: Some(project.to_owned()),
    };
    let accept = |project: &str, key: &str| Request::CrewAccept {
        from: HUMAN.into(),
        project: Some(project.to_owned()),
        proposal: key.to_owned(),
    };

    install(&f, &["claude", "codex"]);
    let a = shown(d.handle(read(&f.work)).await);
    let b = shown(d.handle(read(&other)).await);
    assert_ne!(a.project, b.project, "two projects");
    let (a_key, b_key) = (a.proposal.clone().unwrap(), b.proposal.clone().unwrap());
    assert_eq!(
        a_key.rsplit_once('@').map(|(members, _)| members),
        b_key.rsplit_once('@').map(|(members, _)| members),
        "the same members are proposed to both"
    );
    assert_ne!(a_key, b_key, "and each project has a key of its own");

    // B's key, sent about A: the command a person copied from a read of
    // B, run where A is the project. Refused, and neither is saved.
    let (code, why) = refused(d.handle(accept(&f.work, &b_key)).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(why.contains("proposed for another project"), "{why}");
    assert_eq!(shown(d.handle(read(&f.work)).await).revision, 0);
    assert_eq!(shown(d.handle(read(&other)).await).revision, 0);

    // What is installed changes after B was shown: its key is no longer
    // B's proposal either, and is refused there too.
    install(&f, &["codex"]);
    let (code, why) = refused(d.handle(accept(&other, &b_key)).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(why.contains("what is installed has changed"), "{why}");
    assert_eq!(shown(d.handle(read(&other)).await).revision, 0);

    // As it was shown, for the project it was shown for: B is saved, and
    // only B.
    install(&f, &["claude", "codex"]);
    let saved = shown(d.handle(accept(&other, &b_key)).await);
    assert_eq!((saved.revision, &saved.project), (1, &b.project));
    assert_eq!(
        shown(d.handle(read(&f.work)).await).revision,
        0,
        "the other project still has no team"
    );
    assert_eq!(shown(d.handle(read(&other)).await).revision, 1);
}

/// Only the person saves a team, and an edit names the revision it was
/// made against. A member kept by its id stays that member; one taken out
/// and another added under its name is a new member. A role is one of the
/// palette as it is at the save.
#[cfg(unix)]
#[tokio::test]
async fn only_the_person_saves_a_team_and_an_edit_names_its_revision() {
    use agentdocker_core::crew::MemberInput;
    let f = fixture().await;
    let d = &f.daemon;
    install(&f, &["claude", "codex"]);
    let member = |name: &str, runtime: &str, roles: &[&str]| MemberInput {
        name: name.into(),
        runtime: runtime.into(),
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        ..MemberInput::default()
    };
    let save = |from: &str, expect: u64, members: Vec<MemberInput>| Request::CrewSave {
        from: from.to_owned(),
        project: Some(f.work.clone()),
        expect,
        members,
    };
    let read = || Request::Crew {
        project: Some(f.work.clone()),
    };

    // An agent may read the team and may not save it.
    let (code, why) = refused(
        d.handle(save(
            f.agent.id.as_str(),
            0,
            vec![member("writer", "codex", &[])],
        ))
        .await,
    );
    assert_eq!(code, ErrorCode::Forbidden);
    assert_eq!(why, "a project's team is the person's to change");
    assert_eq!(shown(d.handle(read()).await).revision, 0);
    // The request is one the socket holds to the person's own process:
    // it changes something and names the person. The read is neither.
    let persons = save(HUMAN, 0, vec![]);
    assert!(crate::daemon::mutates(&persons));
    assert!(crate::daemon::person::acting(&persons).contains(&HUMAN.to_owned()));
    assert!(!crate::daemon::mutates(&read()));

    let first = shown(
        d.handle(save(
            HUMAN,
            0,
            vec![
                member("writer", "claude-code", &["implementer"]),
                member("reviewer", "codex", &["reviewer"]),
            ],
        ))
        .await,
    );
    assert_eq!(first.revision, 1);
    let (writer, reviewer) = (first.members[0].clone(), first.members[1].clone());

    // The same edit again was made against nothing saved: refused, and
    // what is saved stays.
    let (code, why) = refused(
        d.handle(save(HUMAN, 0, vec![member("only", "codex", &[])]))
            .await,
    );
    assert_eq!(code, ErrorCode::Conflict);
    assert!(why.contains("revision 1 is saved now"), "{why}");
    assert_eq!(shown(d.handle(read()).await).members.len(), 2);

    // The reviewer is kept by its id; the writer is taken out and another
    // `writer` added: a new member, under the old name.
    let second = shown(
        d.handle(save(
            HUMAN,
            1,
            vec![
                reviewer.input(),
                member("writer", "codex", &["implementer"]),
            ],
        ))
        .await,
    );
    assert_eq!(second.revision, 2);
    assert_eq!(second.members[0].id, reviewer.id);
    assert_eq!(second.members[1].name, "writer");
    assert_ne!(second.members[1].id, writer.id);
    assert!(second.same_vendor, "both on Codex now");

    // A role that is not the project's, and one the person has taken out
    // of the palette since.
    let (code, why) = refused(
        d.handle(save(HUMAN, 2, vec![member("writer", "codex", &["review"])]))
            .await,
    );
    assert_eq!(code, ErrorCode::Invalid);
    assert!(
        why.contains("the project has no role called `review`"),
        "{why}"
    );
    assert!(matches!(
        d.handle(Request::RoleDelete {
            from: HUMAN.into(),
            project: Some(f.work.clone()),
            role: "tester".into(),
        })
        .await,
        Response::Ok
    ));
    let (code, why) = refused(
        d.handle(save(HUMAN, 2, vec![member("writer", "codex", &["tester"])]))
            .await,
    );
    assert_eq!(code, ErrorCode::Invalid);
    assert!(why.contains("no role called `tester`"), "{why}");
    assert_eq!(
        shown(d.handle(read()).await).revision,
        2,
        "a refusal saves nothing"
    );

    // A runtime that cannot be told its first words is not a member's.
    let (code, why) = refused(
        d.handle(save(HUMAN, 2, vec![member("writer", "gemini-cli", &[])]))
            .await,
    );
    assert_eq!(code, ErrorCode::Invalid);
    assert!(
        why.contains("cannot be told what to do while idle"),
        "{why}"
    );
}

/// An Antigravity CLI session starts on a card only where something can
/// reach it: its hooks set up with room for a standby, and agy trusting the
/// project. It is told the card as its first prompt, none queued, and armed
/// to stand by for the longest bound. AgentDocker's own tools run without
/// agy asking only on the person's own opt-in, never a rule's.
#[cfg(unix)]
#[tokio::test]
async fn an_antigravity_session_starts_on_a_card_told_it_first_and_standing_by() {
    use agentdocker_core::runtime::Wiring;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    let f = fixture().await;
    let d = &f.daemon;
    let bin = f._dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let daemon_exe = bin.join("agentd");
    std::fs::write(&daemon_exe, "fixture").unwrap();
    let provider = bin.join("agy");
    std::fs::write(
        &provider,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > launch.txt\nexec /bin/sleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let settings = d
        .runtime_roots()
        .home
        .join(".gemini")
        .join("antigravity-cli");
    std::fs::create_dir_all(&settings).unwrap();
    let trust = |folders: &[&str]| {
        std::fs::write(
            settings.join("settings.json"),
            serde_json::json!({ "trustedWorkspaces": folders }).to_string(),
        )
        .unwrap();
    };
    let start = |task: &Task, allow: bool| rules::Start {
        rule: None,
        task: task.id.clone(),
        runtime: "antigravity".into(),
        args: Vec::new(),
        from: HUMAN.into(),
        workdir: Some(f.work.clone().into()),
        allow_agentdocker_tools: allow,
    };
    let launched = || async {
        let output = PathBuf::from(&f.work).join("launch.txt");
        let text = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&output)
                    && text.contains("Work on card")
                {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session was launched");
        let _ = std::fs::remove_file(&output);
        text
    };
    let filed = card(
        d.handle(create(HUMAN, &f.work, "Carry it out", Some("ready"), &[]))
            .await,
    );
    let before = lock(&d.state).registry.all().count();
    trust(&[]);
    for (hooks, why) in [
        (Wiring::Missing, "setup antigravity"),
        (Wiring::Unverified, "setup antigravity"),
        (Wiring::Wired, "has not trusted"),
    ] {
        let response = d
            .start_on_card_command(
                &start(&filed, false),
                provider.clone(),
                Ok(daemon_exe.clone()),
                hooks,
            )
            .await;
        let Response::Error { code, message, .. } = response else {
            panic!("{response:?}")
        };
        assert_eq!(code, ErrorCode::Unavailable, "{message}");
        assert!(message.contains(why), "{message}");
    }
    std::fs::write(settings.join("settings.json"), "not json").unwrap();
    let bad_settings = d
        .start_on_card_command(
            &start(&filed, false),
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await;
    assert!(
        matches!(&bad_settings, Response::Error { code: ErrorCode::Unavailable, message, .. } if message.contains("cannot be read")),
        "{bad_settings:?}"
    );
    assert_eq!(
        lock(&d.state).registry.all().count(),
        before,
        "nothing launched"
    );
    let mut elsewhere = start(&filed, true);
    elsewhere.runtime = "codex".into();
    let response = d
        .start_on_card_command(
            &elsewhere,
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await;
    assert!(
        matches!(
            &response,
            Response::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "the opt-in is for an Antigravity session alone: {response:?}"
    );

    trust(&[&f.work]);
    let Response::Agent { agent } = d
        .start_on_card_command(
            &start(&filed, true),
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await
    else {
        panic!("card did not start")
    };
    assert_eq!(
        agent.standby.as_ref().map(|s| (s.bound_secs, s.launched)),
        Some((agentdocker_core::agent::STANDBY_MAX_SECS, true)),
        "the start answer carries its armed standby"
    );
    assert!(
        !agent.spec.command.iter().any(|arg| arg == "--settings"),
        "stored spec stays clean of the generated session settings: {:?}",
        agent.spec.command
    );
    assert!(
        !agent.trust_worktree,
        "non-isolated card start does not mark a worktree to trust"
    );
    let argv = launched().await;
    let lines: Vec<&str> = argv.lines().collect();
    assert_eq!(lines[0], "--settings", "{argv}");
    let session: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(
        session,
        serde_json::json!({"permissions": {"allow": ["mcp(agentdocker/*)"]}})
    );
    assert_eq!(lines[2], "-i");
    assert!(
        lines[3].starts_with(&format!("Work on card {}", filed.handle())),
        "{argv}"
    );
    {
        let mut state = lock(&d.state);
        let record = state.registry.get(&agent.id).cloned().unwrap();
        let standby = record.standby.unwrap();
        assert_eq!(
            (standby.bound_secs, standby.launched),
            (agentdocker_core::agent::STANDBY_MAX_SECS, true)
        );
        assert_eq!(
            state.inboxes.get(&agent.id).map_or(0, |queue| queue.len()),
            0,
            "told on its command line, none queued"
        );
        let assigned = state.resolve_task(filed.id.as_str()).unwrap();
        assert_eq!(assigned.assignee.as_ref(), Some(&agent.id));
    }
    d.handle(Request::Stop {
        agent: agent.id.to_string(),
        force: true,
    })
    .await;

    // A rule's start never carries the opt-in, whatever asked for it.
    let second = card(
        d.handle(create(
            HUMAN,
            &f.work,
            "Carry it out too",
            Some("ready"),
            &[],
        ))
        .await,
    );
    let Response::Rule { rule } = d
        .handle(Request::RuleCreate {
            from: HUMAN.into(),
            project: Some(f.work.clone()),
            board: None,
            name: "Start Ready".into(),
            trigger: Trigger::Enter {
                lane: "ready".into(),
            },
            action: RuleAction::Start {
                runtime: "antigravity".into(),
                args: Vec::new(),
                max: 1,
            },
        })
        .await
    else {
        panic!("rule was not created")
    };
    let mut by_rule = start(&second, true);
    by_rule.rule = Some(rule);
    let Response::Agent { agent } = d
        .start_on_card_command(
            &by_rule,
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await
    else {
        panic!("card did not start")
    };
    assert_eq!(
        agent.standby.as_ref().map(|s| (s.bound_secs, s.launched)),
        Some((agentdocker_core::agent::STANDBY_MAX_SECS, true)),
        "the start answer carries its armed standby"
    );
    assert!(
        !agent.spec.command.iter().any(|arg| arg == "--settings"),
        "stored spec stays clean of the generated session settings: {:?}",
        agent.spec.command
    );
    assert!(
        !agent.trust_worktree,
        "non-isolated card start does not mark a worktree to trust"
    );
    let argv = launched().await;
    assert!(argv.starts_with("-i\n"), "{argv}");
    d.handle(Request::Stop {
        agent: agent.id.to_string(),
        force: true,
    })
    .await;
}

/// An isolated Antigravity card start makes a worktree from the git
/// checkout's root, so trust is checked on that canonical checkout root,
/// never on the subfolder the start was asked from:
/// - a trusted subfolder under an untrusted repo root is refused, naming
///   the repo root and launching nothing;
/// - a subfolder under a trusted repo root succeeds, with the new worktree
///   trusted for that session alone.
#[cfg(unix)]
#[tokio::test]
async fn an_antigravity_git_card_start_checks_trust_on_the_project_root_not_the_subfolder() {
    use agentdocker_core::runtime::Wiring;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mono = dir.path().join("mono");
    let svc = mono.join("svc");
    std::fs::create_dir_all(&svc).unwrap();
    std::fs::write(svc.join("a.txt"), "a\n").unwrap();
    let run_git = |args: &[&str]| {
        let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&mono)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", null_cfg)
            .env("GIT_CONFIG_SYSTEM", null_cfg)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        assert!(ok, "git {args:?}");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "root"]);

    let d = Arc::new(Daemon::open(dir.path().join("home"), dir.path().join("sock")).unwrap());
    // Register one agent in the git project so the daemon knows the project
    // is a Git repository and card starts isolate into a worktree.
    assert!(matches!(
        d.handle(Request::Register {
            spec: AgentSpec {
                name: "seed".into(),
                runtime: "claude-code".into(),
                workdir: Some(mono.clone()),
                ..AgentSpec::default()
            },
            pid: None,
            session: None,
        })
        .await,
        Response::Agent { .. }
    ));

    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let daemon_exe = bin.join("agentd");
    std::fs::write(&daemon_exe, "fixture").unwrap();
    let provider = bin.join("agy");
    std::fs::write(
        &provider,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > launch.txt\nexec /bin/sleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();

    let settings = d
        .runtime_roots()
        .home
        .join(".gemini")
        .join("antigravity-cli");
    std::fs::create_dir_all(&settings).unwrap();
    let trust = |folders: &[&std::path::Path]| {
        let list: Vec<String> = folders
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        std::fs::write(
            settings.join("settings.json"),
            serde_json::json!({"trustedWorkspaces": list}).to_string(),
        )
        .unwrap();
    };

    let mono_canon = std::fs::canonicalize(&mono).unwrap();
    let filed = card(
        d.handle(create(
            HUMAN,
            &mono.to_string_lossy(),
            "Subfolder trust check",
            Some("ready"),
            &[],
        ))
        .await,
    );
    let from_svc = super::rules::Start {
        rule: None,
        task: filed.id.clone(),
        runtime: "antigravity".into(),
        args: Vec::new(),
        from: HUMAN.into(),
        workdir: Some(svc.clone()),
        allow_agentdocker_tools: false,
    };

    // Direction 1: subfolder trusted, repo root untrusted -> refused, naming
    // the canonical repo root and launching nothing.
    trust(&[&svc]);
    let before = lock(&d.state).registry.all().count();
    let refused = d
        .start_on_card_command(
            &from_svc,
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await;
    let Response::Error { code, message, .. } = refused else {
        panic!("trusted subfolder under untrusted root must be refused: {refused:?}")
    };
    assert_eq!(code, ErrorCode::Unavailable, "{message}");
    assert!(
        message.contains(&mono_canon.display().to_string()),
        "refusal names canonical repo root, not subfolder: {message}"
    );
    assert_eq!(
        lock(&d.state).registry.all().count(),
        before,
        "nothing launched"
    );
    assert!(
        !mono.join(".agentdocker").join("worktrees").exists(),
        "no worktree created"
    );

    // Direction 2: repo root trusted, subfolder not explicitly listed ->
    // starting from the subfolder succeeds with the worktree trusted.
    trust(&[&mono]);
    let Response::Agent { agent } = d
        .start_on_card_command(
            &from_svc,
            provider.clone(),
            Ok(daemon_exe.clone()),
            Wiring::Wired,
        )
        .await
    else {
        panic!("subfolder start under trusted root must succeed")
    };
    assert!(
        agent.trust_worktree,
        "isolated card start records worktree trust"
    );
    assert!(
        !agent
            .spec
            .command
            .iter()
            .any(|word| word == "--settings" || word.starts_with("--settings=")),
        "spec.command keeps no settings snapshot: {:?}",
        agent.spec.command
    );
    let worktree = std::fs::canonicalize(agent.spec.workdir.clone().unwrap()).unwrap();
    assert_ne!(worktree, mono_canon, "isolated into its own worktree");
    let marker = worktree.join("launch.txt");
    let mut argv = String::new();
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(&marker)
            && !text.is_empty()
        {
            argv = text;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let lines: Vec<&str> = argv.lines().collect();
    assert_eq!(lines[0], "--settings", "{argv}");
    let session: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(
        session,
        serde_json::json!({
            "trustedWorkspaces": [mono.to_string_lossy(), worktree.to_string_lossy()]
        })
    );
    assert_eq!(lines[2], "-i");
    d.handle(Request::Stop {
        agent: agent.id.to_string(),
        force: true,
    })
    .await;
}
