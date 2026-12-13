use super::*;
use crate::app::{style::Colors, view::testing::seen};
use agentdocker_core::{
    ArchivedMessage, ConversationId, Destination, Envelope, HUMAN, InputDelivery, MessageId,
    delivery::{Recipient, State as D},
};

fn chat() -> App {
    let mut app = mapped_board();
    app.screen = Screen::Chat;
    app.shell.motion_allowed = true;
    app
}

fn message(app: &mut App, seq: u64, from: &str, body: &str) -> MessageId {
    let key = app.shell.conversation.clone().unwrap();
    let mut envelope = Envelope::new(
        from,
        Destination::Broadcast,
        "chat",
        serde_json::json!({"text":body}),
        None,
        Utc::now(),
    );
    envelope.id = MessageId::from(format!("m{seq}"));
    let id = envelope.id.clone();
    app.history
        .entry(key.clone())
        .or_default()
        .push(ArchivedMessage {
            seq,
            conversation: ConversationId::from(key.clone()),
            envelope,
            replies: 0,
        });
    app.history_complete.insert(key);
    id
}

fn deliver(app: &mut App, id: &MessageId, states: &[D]) {
    app.deliveries.insert(
        id.clone(),
        states
            .iter()
            .enumerate()
            .map(|(i, state)| Recipient {
                agent: format!("agent-{i}").as_str().into(),
                name: None,
                runtime: None,
                queued_at: Utc::now(),
                offered_at: None,
                received_at: None,
                taken_at: None,
                reply: None,
                state: *state,
            })
            .collect(),
    );
}

#[test]
fn delivery_words_counts_and_recipient_details_reach_accesskit_unchanged() {
    let mut app = chat();
    let id = message(&mut app, 0, HUMAN, "Send this");
    let mut w = window(&app);
    let mut check = |states: &[D], expected: &str| {
        deliver(&mut app, &id, states);
        let node = w.node(&app, "delivery-m0");
        assert_eq!(node.label(), Some(expected));
        assert!(node.live().is_none());
        let detail = node.value().unwrap();
        assert_eq!(detail.lines().count(), states.len());
        for (line, state) in detail.lines().zip(states) {
            assert!(line.ends_with(state.label()));
        }
        for dark in [false, true] {
            let rendered = seen(app.messages_pane(Colors::new(dark)));
            assert!(rendered.texts.iter().any(|s| s == expected));
            assert_eq!(
                rendered.control("delivery-m0").unwrap().2.as_deref(),
                Some(detail)
            );
        }
    };
    for state in [
        D::Answered,
        D::Delivered,
        D::Received,
        D::Shown,
        D::Unreachable,
        D::WaitingForPrompt,
        D::WaitsForCheckIn,
        D::WaitingToTake,
        D::HeldForTyping,
        D::HeldForDraft,
        D::Paused,
        D::Blocked,
        D::Silent,
        D::Ended,
        D::Gone,
        D::Unknown,
    ] {
        let word = state.word();
        check(&[state], word);
        check(&[state, state], &format!("{word} · 2"));
        if state != D::Answered {
            check(&[D::Answered, state], &format!("{word} · 1 of 2"));
        }
    }
    check(&[D::Delivered, D::Shown], "Delivered · 1 of 2");
    check(&[D::Shown, D::Delivered], "Shown · 1 of 2");
    check(
        &[D::WaitingToTake, D::WaitingForPrompt, D::Answered],
        "Waiting · 2 of 3",
    );
    check(&[D::Ended, D::Gone], "Not delivered · 2");
}

#[test]
fn project_keys_keep_the_body_whole_and_never_escape_their_project_or_pane() {
    let mut app = chat();
    let body = "Hold GR-1 until GR-2 merges.\nThen check (GR-3).";
    let id = message(&mut app, 0, HUMAN, body);
    let key = app.shell.conversation.clone().unwrap();
    let mut w = window(&app);
    let label = "chat-body-m0";
    let node = w.node(&app, label);
    assert_eq!(node.label(), Some(body));
    assert!(!node.supports_action(accesskit::Action::Click));
    let view = |app: &App| seen(app.messages_pane(Colors::new(false)));
    assert!(view(&app).texts.contains(&"GR-1".into()));
    let long = format!("{} GR-168", "a".repeat(595));
    let cut = message(&mut app, 1, HUMAN, &long);
    assert!(view(&app).control("chat-body-m1").is_none());
    assert!(view(&app).reads("GR-1…"));
    app.shell.message_detail = Some(cut);
    assert!(view(&app).reads(&long));

    app.shell.thread = Some(id);
    app.thread = Some((app.history[&key][0].clone(), vec![]));
    let thread = seen(app.thread_pane(Colors::new(false)));
    assert!(thread.control(label).is_none() && thread.texts.iter().any(|s| s == body));
    app.screen = Screen::Questions;
    assert!(view(&app).control(label).is_none() && view(&app).texts.iter().any(|s| s == body));
    app.screen = Screen::Chat;
    app.tasks.value_mut().unwrap().project = fixture_root("elsewhere");
    assert!(view(&app).control(label).is_none());
    app.tasks.forget();
    assert!(view(&app).control(label).is_none());
}

#[test]
fn only_a_visible_forward_delivery_requests_frames() {
    use iced::window::RedrawRequest::{At, Wait};
    let mut app = chat();
    let id = message(&mut app, 0, HUMAN, "A message");
    deliver(&mut app, &id, &[D::WaitingToTake]);
    let mut w = window(&app);
    // On entry the composer requests its initial status paint.
    w.redraw(&app);
    assert_eq!(w.redraw(&app), Wait);
    deliver(&mut app, &id, &[D::Delivered, D::Shown]);
    assert_eq!(w.redraw(&app), Wait);
    deliver(&mut app, &id, &[D::Delivered, D::Answered]);
    assert!(matches!(w.redraw(&app), At(_)));
    let (request, announced) = w.frame(&app, Instant::now() + Duration::from_secs(2));
    assert_eq!(request, Wait);
    assert!(announced.is_empty());
    assert_eq!(w.redraw(&app), Wait);
    deliver(&mut app, &id, &[D::Paused]);
    assert_eq!(w.redraw(&app), Wait);
    deliver(&mut app, &id, &[D::Answered]);
    assert!(matches!(w.redraw(&app), At(_)));
    deliver(&mut app, &id, &[D::Gone]);
    assert_eq!(w.redraw(&app), Wait);
    app.shell.motion_allowed = false;
    deliver(&mut app, &id, &[D::Delivered]);
    assert_eq!(w.redraw(&app), Wait);
    app.shell.motion_allowed = true;
    app.screen = Screen::Agents;
    w.show(&app);
    app.screen = Screen::Chat;
    deliver(&mut app, &id, &[D::Answered]);
    w.redraw(&app);
    assert_eq!(w.redraw(&app), Wait);
}

#[test]
fn both_rosters_name_each_runtime_and_its_actual_readiness() {
    let mut app = chat();
    let root = fixture_root("garden");
    let id = session(&mut app, "Orchard", &root);
    let now = Utc::now();
    app.agents[0].process_started_at = Some(now);
    let check = |app: &mut App| {
        let agent = &app.agents[0];
        let readiness = app.input_readiness(agent).chip_for("", agent).words;
        let tool = agent_tool_label(agent);
        for (width, compact) in [(1400., false), (740., true)] {
            app.shell.width = width;
            app.panes.window_width(width);
            assert_eq!(app.messages_compact(), compact);
            for dark in [false, true] {
                let view = seen(app.project_chat_view(Colors::new(dark)));
                let name = &view.control(&format!("chat-agent-{id}")).unwrap().1;
                assert!(name.contains(&readiness) && name.contains(&tool), "{name}");
                let prefix = if compact { "chat-strip" } else { "chat" };
                assert!(view.control(&format!("{prefix}-standing-{id}")).is_some());
                assert!(view.control("chat-all-agents").is_some());
            }
        }
        readiness
    };
    for runtime in agentdocker_core::runtime::RUNTIMES {
        app.agents[0].spec.runtime = runtime.name.into();
        check(&mut app);
    }
    app.agents[0].spec.runtime = "codex".into();
    app.agents[0].input_delivery = Some(InputDelivery {
        retained: None,
        process_started_at: now,
        paused: false,
        pause_reason: None,
        reported_at: now,
        received: None,
        received_at: None,
        typing_until: None,
    });
    let ready = check(&mut app);
    app.agents[0].input_delivery.as_mut().unwrap().paused = true;
    let paused = check(&mut app);
    assert_ne!(ready, paused);
}

/// Measure the actual log, including layout and AccessKit-independent
/// view building, at two physical pixels per point. Every sample begins
/// with waiting evidence, then advances a single visible train.
#[test]
#[ignore = "tiny-skia timings, run in release with --nocapture"]
fn two_hundred_messages() {
    use iced::{Rectangle, Size, mouse::Cursor};
    use iced_tiny_skia::{
        Layer,
        graphics::{Viewport, damage, text::font_system},
    };
    for font in style::FACES {
        font_system()
            .write()
            .unwrap()
            .load_font(std::borrow::Cow::Borrowed(font));
    }
    let mut app = chat();
    let agent = session(&mut app, "Orchard", &fixture_root("garden"));
    for i in 0..200 {
        let from = if i % 2 == 1 { HUMAN } else { &agent };
        let body = if i % 4 == 0 {
            "Hold GR-1 until GR-2 merges."
        } else {
            "The latest revision is ready to check."
        };
        let id = message(&mut app, i, from, body);
        if from == HUMAN {
            deliver(&mut app, &id, &[D::Delivered]);
        }
    }
    let last = MessageId::from("m199".to_owned());
    let size = Size::new(2800, 1800);
    let viewport = Viewport::with_physical_size(size, 2.);
    let bounds = Rectangle::with_size(viewport.logical_size());
    let mut pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
    let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
    let c = Colors::new(false);
    let mut renderer = iced::Renderer::new(style::UI, 14.0.into());
    for fresh in [false, true] {
        let mut previous: Vec<Layer> = Vec::new();
        let mut times = Vec::new();
        let mut cache = Default::default();
        for frame in 0..128 {
            let phase = frame % 8;
            if phase == 0 {
                deliver(&mut app, &last, &[D::WaitingToTake]);
            }
            if phase == 1 {
                deliver(&mut app, &last, &[D::Delivered]);
            }
            let start = Instant::now();
            let mut ui =
                iced_runtime::UserInterface::build(app.view(), bounds.size(), cache, &mut renderer);
            let now = start + Duration::from_millis(200 * phase);
            let (state, _) = ui.update(
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    now,
                ))],
                Cursor::Unavailable,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Vec::new(),
            );
            if phase == 3 {
                assert!(matches!(
                    state,
                    iced_runtime::user_interface::State::Updated {
                        redraw_request: iced::window::RedrawRequest::At(_),
                        ..
                    }
                ));
            }
            ui.draw(
                &mut renderer,
                &c.theme(),
                &Default::default(),
                Cursor::Unavailable,
            );
            let dirty = if fresh {
                pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
                vec![bounds]
            } else {
                damage::diff(
                    &previous,
                    renderer.layers(),
                    |l| vec![l.bounds],
                    Layer::damage,
                )
            };
            previous = renderer.layers().to_vec();
            renderer.draw(
                &mut pixels.as_mut(),
                &mut mask,
                &viewport,
                &damage::group(dirty, bounds),
                c.ground,
            );
            cache = ui.into_cache();
            if frame >= 8 && phase != 0 {
                times.push(start.elapsed().as_secs_f64() * 1000.);
            }
        }
        times.sort_by(f64::total_cmp);
        println!(
            "200 messages, 2x, fresh={fresh}, n={} median {:.3} ms p95 {:.3} ms",
            times.len(),
            times[times.len() / 2],
            times[times.len() * 95 / 100]
        );
    }
}
