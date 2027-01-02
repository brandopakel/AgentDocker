use super::*;
use crate::app::view::testing::{Seen, seen};
use crate::app::{
    send_readiness::Readiness,
    signal::{Lamp, lamp},
};
use agentdocker_core::readiness::State;
use agentdocker_core::{
    AgentSpec, AgentStatus, InputDelivery, ProjectRef, ProviderAvailability, ProviderIssue,
    ProviderIssueKind,
    agent::{Standby, StandbyEnd, StandbyEnded, StandingBy},
    evidence::{ReportSource, ReportedModel},
    pty_channel::{PtyChannelRecord, PtyChannelSurface, PtyScreenObservation},
    wait::HeldCard,
};
use chrono::Duration;

fn session(runtime: &str) -> AgentRecord {
    let now = Utc::now();
    let mut agent = AgentRecord::new(
        AgentSpec {
            name: format!("test-{runtime}"),
            runtime: runtime.into(),
            ..Default::default()
        },
        false,
        now,
    );
    agent.status = AgentStatus::Running;
    agent.process_started_at = Some(now);
    agent
}

fn window() -> App {
    let (tx, _) = queue::channel();
    let (_, rx) = std::sync::mpsc::channel();
    let mut app = App::bare(tx, rx);
    app.link.open();
    app
}

fn check(app: &mut App, agent: &AgentRecord, state: State, lens: Lamp) -> Seen {
    app.agents = vec![agent.clone()];
    let readiness = app.input_readiness(agent);
    assert_eq!(
        readiness,
        Readiness::Decided(state),
        "{}",
        agent.spec.runtime
    );
    assert_eq!(lamp(readiness, app.ended_with_undelivered(agent)), lens);
    let decision = app.readiness_decision(agent);
    let step = decision.person_action(&agent.spec.runtime, &agent.spec.name);
    assert_eq!(
        app.signal_tip(agent, &decision),
        step.or_else(|| (decision.fix == Fix::WaitForCheckIn).then(|| decision.hint().to_owned()))
    );
    let view = seen(app.session_rows(&[agent], Colors::new(false)));
    let name = &view.control(&format!("session-{}", agent.id)).unwrap().1;
    let words = state.words(agent, Utc::now());
    assert!(
        name.contains(&words) && view.texts.iter().any(|t| t.contains(&words)),
        "{name:?} {:?}",
        view.texts
    );
    view
}

#[test]
fn every_runtime_says_its_own_tool_and_decision_without_guessing_a_model() {
    let mut app = window();
    for runtime in agentdocker_core::runtime::RUNTIMES {
        let mut agent = session(runtime.name);
        agent.spec.model = Some("launch-choice".into());
        agent
            .spec
            .labels
            .insert("session_id".into(), "current".into());
        agent.reported_model = Some(ReportedModel {
            session: "former".into(),
            model: "earlier-turn".into(),
            turn: "one".into(),
            source: ReportSource::of_runtime(runtime.name),
            observed_at: Utc::now(),
        });
        let decision = app.readiness_decision(&agent);
        let view = check(&mut app, &agent, decision.state, Lamp::Amber);
        assert!(
            view.texts.contains(&agent_tool_label(&agent)),
            "{}",
            runtime.name
        );
        assert!(
            view.reads("launch-choice") && !view.reads("earlier-turn"),
            "{}",
            runtime.name
        );
        assert!(
            view.control(&format!("session-standing-{}", agent.id))
                .is_some()
        );
        agent.spec.model = None;
        let without_spec = check(&mut app, &agent, decision.state, Lamp::Amber);
        assert!(
            !without_spec.reads("launch-choice") && !without_spec.reads("earlier-turn"),
            "{}",
            runtime.name
        );
    }
}

#[test]
fn agents_mark_only_known_full_access() {
    let app = window();
    let marked = |agent: &AgentRecord| {
        seen(app.session_row(agent, Layout::Table, Utc::now(), Colors::new(false)))
            .reads("Full access")
    };
    let mut agent = session("codex");
    assert!(!marked(&agent));
    agent.spec.full_access = true;
    assert!(!marked(&agent));
    agent.spec.labels.insert(
        agentdocker_core::agent::LAUNCHED_BY_LABEL.into(),
        agentdocker_core::HUMAN.into(),
    );
    assert!(marked(&agent));
}

#[test]
fn agents_view_model_prefers_reported_over_launch_spec_and_blanks_unknown() {
    let app = window();
    let make = |spec_model: Option<&str>, session_id: &str, reported: Option<(&str, &str)>| {
        let mut agent = session("codex");
        agent.spec.model = spec_model.map(str::to_owned);
        agent
            .spec
            .labels
            .insert("session_id".into(), session_id.into());
        agent.reported_model = reported.map(|(s, m)| ReportedModel {
            session: s.into(),
            model: m.into(),
            turn: "one".into(),
            source: ReportSource::CodexHook,
            observed_at: Utc::now(),
        });
        agent
    };

    // 1. Reported model only.
    let reported_only = make(None, "s1", Some(("s1", "gpt-5.4")));
    let view = seen(app.session_row(
        &reported_only,
        Layout::Table,
        Utc::now(),
        Colors::new(false),
    ));
    assert!(view.reads("gpt-5.4"));

    // 2. Launch spec model only.
    let spec_only = make(Some("o3"), "s2", None);
    let view = seen(app.session_row(&spec_only, Layout::Table, Utc::now(), Colors::new(false)));
    assert!(view.reads("o3"));

    // 3. Both set and differing: reported wins.
    let both = make(Some("o3"), "s3", Some(("s3", "gpt-5.4")));
    let view = seen(app.session_row(&both, Layout::Table, Utc::now(), Colors::new(false)));
    assert!(view.reads("gpt-5.4") && !view.reads("o3"));

    // 4. Neither known (stale other-session report ignored): empty cell.
    let neither = make(None, "s4", Some(("s-former", "stale-model")));
    let view = seen(app.session_row(&neither, Layout::Table, Utc::now(), Colors::new(false)));
    assert!(!view.reads("stale-model"));
}

#[test]
fn evidence_changes_the_lenses_and_words_on_the_same_runtime() {
    let mut app = window();
    let mut agent = session("antigravity");
    let first = check(&mut app, &agent, State::AwaitsFirstPrompt, Lamp::Amber);
    assert!(!first.reads("Copy command"));
    assert!(
        app.signal_tip(&agent, &app.readiness_decision(&agent))
            .unwrap()
            .contains("Type \"ready\"")
    );
    let now = Utc::now();
    let born = agent.process_started_at.unwrap();
    agent.standby = Some(Standby {
        bound_secs: 600,
        set_by: agentdocker_core::HUMAN.into(),
        launched: false,
        standing_by: Some(StandingBy {
            since: now,
            until: now + Duration::minutes(5),
            pid: 42,
            born,
        }),
        listening_until: None,
        ended: None,
    });
    check(&mut app, &agent, State::StandingBy, Lamp::Green);
    let standby = agent.standby.as_mut().unwrap();
    standby.standing_by = None;
    standby.ended = Some(StandbyEnded {
        at: now,
        reason: StandbyEnd::Closed,
    });
    let expired = check(&mut app, &agent, State::StandbyEnded, Lamp::Red);
    let step = app
        .signal_tip(&agent, &app.readiness_decision(&agent))
        .unwrap();
    assert!(step.contains("Type a line in test-antigravity's terminal"));
    assert!(!expired.reads("Copy command"));
    agent.standby = None;
    let mut pty = PtyChannelRecord::new(born, PtyChannelSurface::TerminalWrapper, now);
    pty.has_matched_idle = true;
    pty.screen = PtyScreenObservation::DraftPresent;
    agent.pty_channel = Some(pty);
    check(&mut app, &agent, State::HeldForDraft, Lamp::Amber);
    agent.pty_channel = None;
    agent.input_delivery = Some(InputDelivery {
        retained: None,
        process_started_at: born,
        paused: false,
        pause_reason: None,
        reported_at: now,
        received: None,
        received_at: None,
        typing_until: Some(now + Duration::minutes(1)),
    });
    check(&mut app, &agent, State::HeldForTyping, Lamp::Amber);
    agent.input_delivery.as_mut().unwrap().typing_until = None;
    check(
        &mut app,
        &agent,
        State::Ready { receiving: false },
        Lamp::Green,
    );
    app.awaiting_receipt.insert(agent.id.to_string(), 1);
    assert_eq!(lamp(app.input_readiness(&agent), false), Lamp::Amber);
    assert!(seen(app.session_rows(&[&agent], Colors::new(true))).reads(Readiness::Sending.label()));
    app.awaiting_receipt.clear();
    let mut claude = session("claude-code");
    claude.process_started_at = Some(born);
    claude.input_delivery = agent.input_delivery.clone();
    let delivery = claude.input_delivery.as_mut().unwrap();
    delivery.received = Some(agentdocker_core::ReceivedInput {
        messages: vec!["m1".to_owned().into()],
        receipt: agentdocker_core::InputReceipt::ClaudeChannel,
    });
    delivery.received_at = Some(now);
    check(
        &mut app,
        &claude,
        State::Ready { receiving: true },
        Lamp::Green,
    );
    agent.process_started_at = Some(born - Duration::minutes(1));
    check(&mut app, &agent, State::Silent, Lamp::Red);
    agent.process_started_at = Some(born);
    agent.input_delivery.as_mut().unwrap().paused = true;
    check(&mut app, &agent, State::Paused, Lamp::Red);
    agent.provider_availability = Some(ProviderAvailability::blocked(
        born,
        now,
        ProviderIssue::local(ProviderIssueKind::Rate),
        0,
    ));
    check(
        &mut app,
        &agent,
        State::ProviderBlocked(ProviderIssueKind::Rate),
        Lamp::Red,
    );
    agent.status = AgentStatus::Exited { code: Some(0) };
    app.queued_inputs.insert(agent.id.to_string(), 0);
    check(&mut app, &agent, State::Ended, Lamp::Dark);
    app.queued_inputs.insert(agent.id.to_string(), 2);
    assert!(check(&mut app, &agent, State::Ended, Lamp::Red).reads("2 not delivered"));
}

#[test]
fn a_retained_offer_keeps_review_even_under_a_provider_limit() {
    let mut app = window();
    let mut agent = recovery::paused_receiver();
    for state in [
        State::Paused,
        State::ProviderBlocked(ProviderIssueKind::Usage),
    ] {
        if let State::ProviderBlocked(kind) = state {
            agent.provider_availability = Some(ProviderAvailability::blocked(
                agent.process_started_at.unwrap(),
                Utc::now(),
                ProviderIssue::local(kind),
                0,
            ));
        }
        let view = check(&mut app, &agent, state, Lamp::Red);
        assert_eq!(app.readiness_decision(&agent).fix, Fix::ReviewRetained);
        assert_eq!(
            view.control(&format!("row-review-delivery-{}", agent.id))
                .unwrap()
                .1,
            "Review delivery"
        );
        assert_eq!(view.controls.iter().filter(|c| c.3).count(), 2);
    }
}

#[test]
fn the_card_keys_and_report_belong_to_this_session_across_projects() {
    let mut app = window();
    let mut a = session("codex");
    let mut b = session("opencode");
    a.project = Some(ProjectRef::directory("/work/one"));
    b.project = Some(ProjectRef::directory("/work/two"));
    a.spec.labels.insert("session_id".into(), "current".into());
    a.reported_model = Some(ReportedModel {
        session: "current".into(),
        model: "reported-turn".into(),
        turn: "one".into(),
        source: ReportSource::CodexHook,
        observed_at: Utc::now(),
    });
    let now = Utc::now();
    let hold = |key: &str, until| HeldCard {
        id: key.to_owned().into(),
        key: key.into(),
        until,
    };
    let later = now + Duration::minutes(5);
    app.held_cards.insert(
        a.id.to_string(),
        vec![hold("A-0", now), hold("A-1", later), hold("A-2", later)],
    );
    app.held_cards
        .insert(b.id.to_string(), vec![hold("B-1", later)]);
    assert!(app.all_projects());
    for dark in [false, true] {
        let view = seen(app.session_rows(&[&a, &b], Colors::new(dark)));
        let first = &view.control(&format!("session-{}", a.id)).unwrap().1;
        let second = &view.control(&format!("session-{}", b.id)).unwrap().1;
        assert!(first.contains("A-1, A-2") && first.contains("reported-turn"));
        assert!(!first.contains("B-1") && second.contains("B-1") && !second.contains("A-1"));
        assert!(view.texts.contains(&"+1".into()) && !view.reads("A-0"));
        assert!(!view.texts.contains(&"A-2".into()));
        assert!(!seen(app.session_row(&a, Layout::Table, later, Colors::new(dark))).reads("A-1"));
    }
    app.link.lost(link::Report::Stream, "gone".into());
    let view = seen(app.session_rows(&[&a, &b], Colors::new(false)));
    assert!(view.reads("Readiness unavailable") && !view.reads("B-1"));
    assert_eq!(lamp(app.input_readiness(&b), false), Lamp::Amber);
}

#[test]
fn task_events_queue_one_activity_refresh_and_a_change_after_dispatch_can_follow() {
    let (tx, commands) = queue::channel();
    let (_, rx) = std::sync::mpsc::channel();
    let mut app = App::bare(tx, rx);
    let now = Utc::now();
    let task = agentdocker_core::TaskId::generate();
    let project = ProjectRef::directory("/work/one").id();
    let lease = Lease {
        id: agentdocker_core::LeaseId::generate(),
        resource: agentdocker_core::ResourceKey::new(format!("task:{task}")),
        holder: session("codex").id,
        mode: agentdocker_core::LeaseMode::Exclusive,
        acquired_at: now,
        held_since: None,
        change_seq: None,
        expires_at: now + Duration::minutes(5),
        note: None,
        amount: 0,
        automatic: false,
        actor: None,
    };
    let refreshes = || {
        commands
            .try_iter()
            .filter(|cmd| matches!(cmd, Cmd::Activity))
            .count()
    };
    for event in [
        EventKind::LeaseClaimed {
            lease: lease.clone(),
        },
        EventKind::LeaseRenewed {
            lease: lease.clone(),
        },
        EventKind::LeaseExpired {
            lease: lease.clone(),
        },
        EventKind::LeaseReleased { lease },
        EventKind::TaskUpdated {
            task: task.clone(),
            project: project.clone(),
            by: "a".into(),
            fields: vec!["assignee".into()],
        },
        EventKind::TaskMoved {
            task: task.clone(),
            project: project.clone(),
            by: "a".into(),
            column: agentdocker_core::Column::Done,
            lane: None,
        },
        EventKind::TaskArchived {
            task,
            project,
            by: "a".into(),
        },
    ] {
        app.on_event(Event::new(event.clone(), now));
        app.on_event(Event::new(event, now));
        assert_eq!(refreshes(), 1);
    }
}

#[test]
#[cfg(unix)]
fn standby_tip_and_copy_use_the_same_resolved_command_only_while_connected() {
    let mut app = window();
    let mut a = session("antigravity");
    a.id = "0123456789abcdef0123456789abcdef".into();
    let birth = a.process_started_at.unwrap();
    a.adapter_contacts.insert(
        agentdocker_core::AdapterKind::Hooks,
        agentdocker_core::AdapterContact {
            process_started_at: birth,
            observed_at: birth,
        },
    );
    app.aliases.insert(a.spec.name.clone(), "other".into());
    let row = check(&mut app, &a, State::WaitsForPrompt, Lamp::Amber);
    let d = app.readiness_decision(&a);
    let command = "agentdocker standby 0123456789ab 8h";
    let step = app.signal_tip(&a, &d).unwrap();
    assert!(step.contains(command));
    assert_eq!(d.command(&a.spec.runtime).as_deref(), Some(command));
    assert_eq!(
        row.texts
            .iter()
            .filter(|text| text.as_str() == "Copy command")
            .count(),
        1
    );
    assert!(
        row.control(&format!("reconnect-copy-row-{}", a.id))
            .unwrap()
            .3
    );
    let details = seen(app.fix_view(&a, "details", Colors::new(false)).unwrap());
    assert!(details.reads(command));
    assert!(!row.reads(command));
    for width in [980., 979., 580., 579.] {
        let element = app.session_row(&a, Layout::for_width(width), Utc::now(), Colors::new(true));
        let visible = crate::app::view::testing::seen_at(element, width);
        let label = &visible.control(&format!("session-{}", a.id)).unwrap().1;
        assert!(label.contains(d.state.label()));
        assert!(visible.reads(d.state.label()) && visible.reads("Copy command"));
    }
    app.link.lost(link::Report::Stream, "gone".into());
    assert!(app.signal_tip(&a, &d).is_none());
    assert!(app.fix_view(&a, "details", Colors::new(false)).is_none());
    let offline = seen(app.session_rows(&[&a], Colors::new(false)));
    assert!(!offline.reads("Copy command"));
}
