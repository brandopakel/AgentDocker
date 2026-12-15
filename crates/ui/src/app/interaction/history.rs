//! Fixture evidence through the actual view and AccessKit collector.
use super::*;
use crate::app::{style::Colors, view::testing::seen};
use agentdocker_core::{JournalKind, ResourceKey};
use iced::window::RedrawRequest::{At, Wait};

fn history(n: u64) -> App {
    let mut app = mapped_board();
    app.screen = Screen::Journal;
    app.shell.motion_allowed = true;
    app.journal_project = app.selected_project_id();
    let agent = session(&mut app, "Orchard", &fixture_root("garden"));
    let base = Utc::now();
    app.journal = (1..=n).map(|seq| {
        serde_json::from_value(serde_json::json!({
            "project": app.journal_project, "seq": seq, "at": base - chrono::Duration::minutes((n-seq) as i64),
            "agent": agent, "agent_name":"old name", "kind":"note", "summary_source":"explicit",
            "summary": format!("Checked the planting plan on GR-{}.", seq % 6 + 1)
        })).unwrap()
    }).collect();
    app
}

#[test]
fn journal_facts_and_kinds_reach_each_label_once() {
    let mut app = history(7);
    let kinds = [
        (JournalKind::Commit, "Commit"),
        (JournalKind::Release, "Finished work"),
        (JournalKind::Note, "Note"),
        (JournalKind::Join, "Joined"),
        (JournalKind::Leave, "Left"),
        (JournalKind::Handoff, "Hand-off"),
        (JournalKind::Review, "Channel"),
    ];
    for (entry, (kind, _)) in app.journal.iter_mut().zip(kinds) {
        entry.kind = kind;
    }
    let commit = &mut app.journal[0];
    commit.agent = None;
    commit.agent_name = "external".into();
    commit.branch = Some("seed".into());
    commit.head_after = Some("a01b2345678".into());
    commit.worktree = Some("/repo/bed".into());
    let release = &mut app.journal[1];
    release.paths = ["a", "b", "c", "d"].map(Into::into).into();
    release.paths_total = 6;
    app.journal[3].branch = Some("bulbs".into());
    app.journal[3].summary = "joined on bulbs".into();
    app.journal[4].summary = "failed: ExitReport { code: Some(8), signal: None }".into();
    for dark in [false, true] {
        app.shell.catalog.dark = dark;
        for (width, size) in [(1400., 14.), (760., 14.), (720., 24.)] {
            app.shell.width = width;
            app.settings.text_size = size;
            app.panes.window_width(width / app.scale_factor());
            let mut w = window(&app);
            let mut labels = Vec::new();
            for (i, (_, kind)) in kinds.iter().enumerate() {
                let id = format!("history-{}", i + 1);
                let node = w.node(&app, &id);
                assert_eq!(node.role(), accesskit::Role::Label);
                assert!(!node.supports_action(accesskit::Action::Focus));
                assert!(node.live().is_none());
                let label = node.label().unwrap();
                assert!(label.contains(&format!(", {kind}, ")), "{label}");
                assert!(!label.contains("old name"));
                labels.push(label.to_owned());
            }
            assert!(labels[0].contains("external, Commit, GR-2, Checked the planting plan on GR-2. · seed · a01b234 · worktree bed"));
            assert!(labels[1].contains("Orchard, Finished work, GR-3, finished with a, b, c (+3 more): \"Checked the planting plan on GR-3.\""));
            assert_eq!(labels[3].matches("bulbs").count(), 1);
            assert!(labels[4].ends_with("failed: it ended with exit code 8"));
        }
    }
}

#[test]
fn resource_precedes_prose_and_only_one_proven_card_gets_a_pill() {
    let mut app = history(1);
    let tasks = &app.tasks.value().unwrap().cards;
    let first = ResourceKey::new(format!("task:{}", tasks[0].id));
    let second = ResourceKey::new(format!("task:{}", tasks[1].id));
    let mut w = window(&app);
    let mut check = |app: &mut App, summary: &str, resources: Vec<ResourceKey>, expected: &str| {
        let entry = &mut app.journal[0];
        entry.summary = summary.into();
        entry.resources = resources;
        let node = w.node(app, "history-1");
        let label = node.label().unwrap();
        assert!(
            label.contains(&format!(", Note, {expected}noted: ")),
            "{label}"
        );
    };
    check(
        &mut app,
        "GR-2",
        vec![first.clone(), first.clone()],
        "GR-1, ",
    );
    check(&mut app, "GR-3", vec![first, second], "");
    check(&mut app, "GR-2", vec![ResourceKey::new("task:missing")], "");
    check(&mut app, "see (GR-2), GR-2.", vec![], "GR-2, ");
    for summary in [
        "GR-1 GR-2",
        "GR-2 GR-90",
        "GR-90",
        "/path/GR-1",
        "GR-1/more",
        "no key",
    ] {
        check(&mut app, summary, vec![], "");
    }
    app.journal[0].branch = Some("GR-2".into());
    check(&mut app, "on GR-2", vec![], "");
    app.tasks.value_mut().unwrap().project = fixture_root("orchard");
    check(&mut app, "GR-1", vec![], "");
    app.tasks = Default::default();
    check(&mut app, "GR-1", vec![], "");
}

#[test]
fn time_and_named_day_rule_agree_across_local_midnight() {
    let mut app = history(2);
    let zone = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
    for (e, stamp) in app
        .journal
        .iter_mut()
        .zip(["2026-01-01T18:29:00Z", "2026-01-01T18:30:00Z"])
    {
        e.at = stamp.parse().unwrap();
    }
    let rows = seen(app.journal_in(Colors::new(false), &zone));
    let ids: Vec<_> = rows.controls.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "day-Fri 2 Jan 2026",
            "history-2",
            "day-Thu 1 Jan 2026",
            "history-1"
        ]
    );
    let (before, after) = if crate::clock::hour12() {
        ("11:59 PM", "12:00 AM")
    } else {
        ("23:59", "00:00")
    };
    assert!(
        rows.controls[1]
            .1
            .starts_with(&format!("Fri 2 Jan 2026, {after} · "))
    );
    assert!(
        rows.controls[3]
            .1
            .starts_with(&format!("Thu 1 Jan 2026, {before} · "))
    );
}

#[test]
fn one_silent_arrival_per_opening_and_none_on_refresh_or_focus() {
    let mut app = history(4);
    let mut w = window(&app);
    let first = w.node(&app, "history-4");
    assert!(matches!(w.redraw(&app), At(_)));
    w.show(&app);
    let (deadline, messages) = w.frame(&app, Instant::now() + Duration::from_secs(2));
    assert_eq!(deadline, Wait);
    assert!(messages.is_empty());
    assert_eq!(first.label(), w.node(&app, "history-4").label());
    assert_eq!(w.redraw(&app), Wait);
    let mut reopen = |app: &mut App| {
        app.screen = Screen::Agents;
        w.show(app);
        app.screen = Screen::Journal;
        w.redraw(app)
    };
    app.shell.motion_allowed = false;
    assert_eq!(reopen(&mut app), Wait);
    app.shell.motion_allowed = true;
    assert!(matches!(reopen(&mut app), At(_)));
    app.shell.unfocused = true;
    assert_eq!(w.redraw(&app), Wait);
    app.shell.unfocused = false;
    assert_eq!(w.redraw(&app), Wait);
    for live in [true, false] {
        app.screen = Screen::Agents;
        w.show(&app);
        app.screen = Screen::Journal;
        assert!(matches!(w.redraw(&app), At(_)));
        let mut entry = app.journal.last().unwrap().clone();
        entry.seq += 1;
        let id = format!("history-{}", entry.seq);
        if live {
            app.on_event(Event::new(EventKind::JournalAppended { entry }, Utc::now()));
        } else {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            app.rx = rx;
            tx.send(Msg::Journal(
                entry.project.to_string(),
                Some(entry.seq),
                vec![entry],
            ))
            .unwrap();
            app.drain();
        }
        assert!(w.node(&app, &id).live().is_none());
        assert_eq!(w.redraw(&app), Wait);
    }
}

#[test]
fn more_marks_the_current_place_and_fits_all_seven_rows() {
    use iced::keyboard::key::Named;
    let mut app = history(1);
    for dark in [false, true] {
        app.shell.catalog.dark = dark;
        app.shell.width = 720.;
        app.shell.height = 540.;
        app.settings.text_size = 24.;
        let scale = app.scale_factor();
        app.panes.window_width(app.shell.width / scale);
        let mut w = window(&app);
        keyboard_focus(&mut w, &mut app, "project-more");
        w.key(&mut app, named(Named::Enter));
        assert_eq!(w.focused(&app), ringed("project-tab-Journal"));
        let mut end = 0.;
        for (id, label) in [
            ("project-tab-Plans", "Plans"),
            ("project-tab-Journal", "History"),
            ("project-tab-Leases", "Files in use"),
            ("project-tab-Usage", "Usage"),
            ("project-tab-Console", "AgentDocker commands"),
            ("pin-selected", "Pin project"),
            ("forget-project", "Forget project"),
        ] {
            let node = w.node(&app, id);
            assert_eq!(node.label(), Some(label));
            assert_eq!(
                node.is_selected(),
                id.starts_with("project-tab-")
                    .then_some(id == "project-tab-Journal")
            );
            let rect = w.bounds(&app, id).unwrap();
            assert!(
                rect.x >= 0.
                    && rect.x + rect.width <= app.shell.width / scale
                    && rect.y >= end - 0.1
                    && rect.height >= 24.,
                "{id} {rect:?}"
            );
            end = rect.y + rect.height;
        }
        assert!(end <= app.shell.height / scale);
        w.key(&mut app, named(Named::Escape));
        assert_eq!(w.focused(&app), ringed("project-more"));
        let opener = w.bounds(&app, "project-more").unwrap();
        w.tap(&mut app, opener.center());
        assert!(app.shell.menu_is(&Menu::More));
        w.tap(&mut app, iced::Point::new(1., 1.));
        assert!(!app.shell.menu_is(&Menu::More));
    }
}

#[test]
fn the_other_places_keep_their_controls_and_resource() {
    let mut app = history(1);
    let now = Utc::now();
    app.leases.push(
        serde_json::from_value(serde_json::json!({
            "id":"lease", "resource": "task:irrigation", "holder": app.agents[0].id,
            "mode":"exclusive", "acquired_at": now, "expires_at": now + chrono::Duration::minutes(4)
        }))
        .unwrap(),
    );
    app.screen = Screen::Leases;
    assert!(seen(app.view()).reads("task: irrigation"));
    app.screen = Screen::Usage;
    let mut w = window(&app);
    for id in [
        "usage-since-24h",
        "usage-since-7d",
        "usage-since-30d",
        "usage-by-Agent",
        "usage-by-Model",
        "usage-by-Provider",
        "usage-by-Hour",
    ] {
        assert!(w.bounds(&app, id).is_some(), "{id}");
    }
    app.screen = Screen::Console;
    for id in [
        "console-command",
        "previous-command",
        "next-command",
        "run-command",
    ] {
        assert!(w.bounds(&app, id).is_some(), "{id}");
    }
}

#[test]
#[ignore = "tiny-skia timings, run in release with --nocapture"]
fn two_hundred_entries() {
    measure_frames(history(200), "entries", |app, phase| {
        if phase == 0 {
            app.shell.motion = Default::default();
        }
    });
}
