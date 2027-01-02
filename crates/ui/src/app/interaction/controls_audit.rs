//! Automated gate audit walking every control built by the window's screens
//! directly from the live accessibility tree (`Collect`), verifying:
//! - Every acting control changes visually on Hover and Pressed (distinct from
//!   Rest and from each other), shows the pointing-hand (or text) cursor on
//!   hover, and has a distinct keyboard focus ring.
//! - Every disabled control and standalone non-interactive label keeps the
//!   default cursor and does not change visually under the pointer.
//! - Reduced motion changes how a look arrives, never whether it shows.
//! - Copy / Send / Pause controls show immediate in-control confirmation
//!   (`"Copied"`, `"Sending…"`, `"Pausing…"`), with generation-numbered timers
//!   and zero idle redraws.
//! - No screen outside `crates/ui/src/controls*` constructs raw Iced button,
//!   text input, or text editor widgets directly.

use super::*;
use crate::accessibility::Semantic;
use accesskit::Role;
use iced::{Point, Rectangle, Size, mouse};
use iced_tiny_skia::{Layer, graphics::damage};
use std::path::PathBuf;

fn audit_size() -> Size {
    Size::new(1400.0, 2200.0)
}

fn is_acting(s: &Semantic) -> bool {
    match s.role {
        Role::Button => s.action.is_some(),
        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput => s.change.is_some(),
        _ => false,
    }
}

fn is_disabled_control(s: &Semantic) -> bool {
    match s.role {
        Role::Button => s.action.is_none(),
        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput => s.change.is_none(),
        _ => false,
    }
}

fn is_default_cursor(interaction: mouse::Interaction) -> bool {
    matches!(
        interaction,
        mouse::Interaction::None | mouse::Interaction::Idle
    )
}

fn rect_contains_rect(outer: Rectangle, inner: Rectangle) -> bool {
    inner.x >= outer.x - 1.0
        && inner.y >= outer.y - 1.0
        && inner.x + inner.width <= outer.x + outer.width + 1.0
        && inner.y + inner.height <= outer.y + outer.height + 1.0
}

fn layer_primitive_bounds(layer: &Layer) -> Vec<Rectangle> {
    let mut rects = Vec::new();
    for (quad, _) in &layer.quads {
        rects.push(quad.bounds);
    }
    for group in &layer.text {
        for item in group.as_slice() {
            if let Some(b) = item.visible_bounds() {
                rects.push(b);
            }
        }
    }
    rects
}

fn damage_hits(before: &[Layer], after: &[Layer], bounds: Rectangle) -> bool {
    damage::diff(before, after, layer_primitive_bounds, Layer::damage)
        .into_iter()
        .any(|r| r.intersects(&bounds))
}

/// Pick a point inside `bounds` (clipped to `viewport`) that is not occluded by
/// any control rendered later in tree order.
fn unobstructed_point(
    index: usize,
    bounds: Rectangle,
    all: &[(Semantic, Rectangle)],
    viewport: Rectangle,
) -> Option<Point> {
    let visible = bounds.intersection(&viewport)?;
    if visible.width < 4.0 || visible.height < 4.0 {
        return None;
    }
    let inset_x = (visible.width * 0.1).min(2.0);
    let inset_y = (visible.height * 0.1).min(2.0);
    let candidates = [
        Point::new(
            visible.x + visible.width * 0.5,
            visible.y + visible.height * 0.5,
        ),
        Point::new(visible.x + inset_x + 1.0, visible.y + visible.height * 0.5),
        Point::new(
            visible.x + visible.width - inset_x - 1.0,
            visible.y + visible.height * 0.5,
        ),
        Point::new(visible.x + visible.width * 0.5, visible.y + inset_y + 1.0),
        Point::new(
            visible.x + visible.width * 0.5,
            visible.y + visible.height - inset_y - 1.0,
        ),
        Point::new(
            visible.x + visible.width * 0.2,
            visible.y + visible.height * 0.5,
        ),
        Point::new(
            visible.x + visible.width * 0.8,
            visible.y + visible.height * 0.5,
        ),
    ];
    let later = &all[index + 1..];
    candidates.into_iter().find(|pt| {
        !later.iter().any(|(other, other_bounds)| {
            (is_acting(other) || is_disabled_control(other)) && other_bounds.contains(*pt)
        })
    })
}

fn draw_layers(
    ui: &mut iced_runtime::UserInterface<'_, Message, iced::Theme, iced::Renderer>,
    theme: &iced::Theme,
    cursor: mouse::Cursor,
) -> Vec<Layer> {
    let mut renderer = iced::Renderer::new(style::UI, 14.0.into());
    // Iced 0.14's Button/TextInput/TextEditor widgets latch their visual Status
    // on RedrawRequested right before draw(), just like the real event loop.
    let _ = update_interaction(
        ui,
        &[iced::Event::Window(iced::window::Event::RedrawRequested(
            Instant::now(),
        ))],
        cursor,
        &mut renderer,
    );
    ui.draw(&mut renderer, theme, &Default::default(), cursor);
    renderer.layers().to_vec()
}

fn update_interaction(
    ui: &mut iced_runtime::UserInterface<'_, Message, iced::Theme, iced::Renderer>,
    events: &[iced::Event],
    cursor: mouse::Cursor,
    renderer: &mut iced::Renderer,
) -> mouse::Interaction {
    let mut messages = Vec::new();
    let (state, _) = ui.update(
        events,
        cursor,
        renderer,
        &mut iced::advanced::clipboard::Null,
        &mut messages,
    );
    match state {
        iced_runtime::user_interface::State::Updated {
            mouse_interaction, ..
        } => mouse_interaction,
        iced_runtime::user_interface::State::Outdated => mouse::Interaction::None,
    }
}

#[derive(Default)]
struct AuditTotals {
    acting: usize,
    disabled: usize,
    passive: usize,
    skipped_acting: Vec<(String, String, Rectangle)>,
}

/// Acting controls intentionally allowed to be skipped during a specific
/// screen's walk, each with its explicit reason. Anything else that cannot be
/// hit-tested fails the gate so no new control can silently evade coverage.
const ALLOWED_SKIPPED_ACTING: &[(&str, &str, &str)] = &[];

fn expected_cursor(s: &Semantic) -> mouse::Interaction {
    if !is_acting(s) {
        return mouse::Interaction::None;
    }
    match s.role {
        Role::TextInput | Role::MultilineTextInput | Role::PasswordInput => {
            mouse::Interaction::Text
        }
        _ => mouse::Interaction::Pointer,
    }
}

/// Walk every control discovered by `Collect` on `app`'s current screen and
/// verify its visual Rest/Hover/Pressed/Focused/Disabled behaviour and cursor.
fn audit_screen(app: &App, screen_name: &str, totals: &mut AuditTotals) {
    audit_view(
        || app.view(),
        app.theme(),
        app.shell.catalog.dark,
        screen_name,
        totals,
    );
}

/// Walk every control discovered by `Collect` in any built view element.
fn audit_view<'a>(
    build: impl Fn() -> iced::Element<'a, Message>,
    theme: iced::Theme,
    dark: bool,
    screen_name: &str,
    totals: &mut AuditTotals,
) {
    let size = audit_size();
    let viewport = Rectangle::with_size(size);

    let mut measure_renderer = iced::Renderer::new(style::UI, 14.0.into());
    let mut measure_ui = iced_runtime::UserInterface::build(
        build(),
        size,
        Default::default(),
        &mut measure_renderer,
    );
    let controls = crate::accessibility::test_controls(&mut measure_ui, &measure_renderer);
    assert!(
        !controls.is_empty(),
        "{screen_name}: accessibility tree produced zero controls"
    );

    for (idx, (semantic, bounds)) in controls.iter().enumerate() {
        let Some(pt) = unobstructed_point(idx, *bounds, &controls, viewport) else {
            if is_acting(semantic) {
                totals
                    .skipped_acting
                    .push((screen_name.to_owned(), semantic.id.clone(), *bounds));
            }
            continue;
        };
        let cursor = mouse::Cursor::Available(pt);

        if is_acting(semantic) {
            totals.acting += 1;
            let mut renderer = iced::Renderer::new(style::UI, 14.0.into());
            let mut ui = iced_runtime::UserInterface::build(
                build(),
                size,
                Default::default(),
                &mut renderer,
            );
            let rest_layers = draw_layers(&mut ui, &theme, mouse::Cursor::Unavailable);

            // 1. Hover: visual change + expected cursor.
            let interaction = update_interaction(
                &mut ui,
                &[iced::Event::Mouse(mouse::Event::CursorMoved {
                    position: pt,
                })],
                cursor,
                &mut renderer,
            );
            let hover_layers = draw_layers(&mut ui, &theme, cursor);
            assert_eq!(
                interaction,
                expected_cursor(semantic),
                "{screen_name} (dark={dark}) acting control {:?} ({:?}): wrong hover cursor",
                semantic.id,
                semantic.role
            );
            assert!(
                damage_hits(&rest_layers, &hover_layers, *bounds),
                "{screen_name} (dark={dark}) acting control {:?} ({:?}): Hover drew identically to Rest",
                semantic.id,
                semantic.role
            );

            // 2. Pressed (held mouse down): differs from both Rest and Hover.
            let _ = update_interaction(
                &mut ui,
                &[iced::Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                ))],
                cursor,
                &mut renderer,
            );
            let pressed_layers = draw_layers(&mut ui, &theme, cursor);
            assert!(
                damage_hits(&rest_layers, &pressed_layers, *bounds),
                "{screen_name} (dark={dark}) acting control {:?} ({:?}): Pressed drew identically to Rest",
                semantic.id,
                semantic.role
            );
            assert!(
                damage_hits(&hover_layers, &pressed_layers, *bounds),
                "{screen_name} (dark={dark}) acting control {:?} ({:?}): Pressed drew identically to Hover",
                semantic.id,
                semantic.role
            );

            // 3. Keyboard focus (for focusable buttons): distinct from both Rest and Hover.
            if semantic.role == Role::Button {
                let mut focus_renderer = iced::Renderer::new(style::UI, 14.0.into());
                let mut focus_ui = iced_runtime::UserInterface::build(
                    build(),
                    size,
                    Default::default(),
                    &mut focus_renderer,
                );
                let focus_rest = draw_layers(&mut focus_ui, &theme, mouse::Cursor::Unavailable);
                let _ = update_interaction(
                    &mut focus_ui,
                    &[iced::Event::Mouse(mouse::Event::CursorMoved {
                        position: pt,
                    })],
                    cursor,
                    &mut focus_renderer,
                );
                let focus_hover = draw_layers(&mut focus_ui, &theme, cursor);
                let mut op = iced::advanced::widget::operation::focusable::focus::<()>(
                    iced::advanced::widget::Id::from(semantic.id.clone()),
                );
                focus_ui.operate(&focus_renderer, &mut op);
                let focused_layers = draw_layers(&mut focus_ui, &theme, mouse::Cursor::Unavailable);
                assert!(
                    damage_hits(&focus_rest, &focused_layers, *bounds),
                    "{screen_name} (dark={dark}) button {:?}: Keyboard focus drew identically to Rest",
                    semantic.id
                );
                assert!(
                    damage_hits(&focus_hover, &focused_layers, *bounds),
                    "{screen_name} (dark={dark}) button {:?}: Keyboard focus must not reuse Hover look",
                    semantic.id
                );
            }
        } else if is_disabled_control(semantic) {
            totals.disabled += 1;
            let mut renderer = iced::Renderer::new(style::UI, 14.0.into());
            let mut ui = iced_runtime::UserInterface::build(
                build(),
                size,
                Default::default(),
                &mut renderer,
            );
            let rest_layers = draw_layers(&mut ui, &theme, mouse::Cursor::Unavailable);
            let interaction = update_interaction(
                &mut ui,
                &[iced::Event::Mouse(mouse::Event::CursorMoved {
                    position: pt,
                })],
                cursor,
                &mut renderer,
            );
            let hover_layers = draw_layers(&mut ui, &theme, cursor);
            assert!(
                is_default_cursor(interaction),
                "{screen_name} (dark={dark}) disabled control {:?}: must keep default cursor, got {interaction:?}",
                semantic.id
            );
            assert!(
                !damage_hits(&rest_layers, &hover_layers, *bounds),
                "{screen_name} (dark={dark}) disabled control {:?}: must not change visually under pointer",
                semantic.id
            );
        } else if semantic.role == Role::Label {
            // Standalone non-interactive labels (not nested inside an acting row/button)
            // must neither highlight nor switch to pointing-hand cursor under pointer.
            let inside_acting = controls
                .iter()
                .enumerate()
                .any(|(other_idx, (other, other_b))| {
                    other_idx != idx && is_acting(other) && rect_contains_rect(*other_b, *bounds)
                });
            if inside_acting {
                continue;
            }
            totals.passive += 1;
            let mut renderer = iced::Renderer::new(style::UI, 14.0.into());
            let mut ui = iced_runtime::UserInterface::build(
                build(),
                size,
                Default::default(),
                &mut renderer,
            );
            let rest_layers = draw_layers(&mut ui, &theme, mouse::Cursor::Unavailable);
            let interaction = update_interaction(
                &mut ui,
                &[iced::Event::Mouse(mouse::Event::CursorMoved {
                    position: pt,
                })],
                cursor,
                &mut renderer,
            );
            let hover_layers = draw_layers(&mut ui, &theme, cursor);
            assert!(
                is_default_cursor(interaction),
                "{screen_name} (dark={dark}) non-interactive label {:?}: must keep default cursor, got {interaction:?}",
                semantic.id
            );
            assert!(
                !damage_hits(&rest_layers, &hover_layers, *bounds),
                "{screen_name} (dark={dark}) non-interactive label {:?}: must not change under pointer",
                semantic.id
            );
        }
    }
}

fn populated_app(dark: bool) -> (App, PathBuf, String) {
    let mut app = app();
    let _ = app.update(Message::Event(iced::Event::Window(
        iced::window::Event::Resized(audit_size()),
    )));
    app.shell.catalog.dark = dark;
    let root = fixture_root("orchard");
    let path = PathBuf::from(&root);
    let project = ProjectRef::directory(&root);
    app.shell.catalog.remember(project.clone(), true).unwrap();
    app.shell.catalog.selected = Some(path.clone());

    let agent_id = session(&mut app, "builder", &root);
    if let Some(a) = app.agents.iter_mut().find(|a| a.id.as_str() == agent_id) {
        a.vcs = Some(agentdocker_core::VcsState {
            branch: Some("feat/controls".into()),
            head: None,
            dirty: None,
            updated_at: Utc::now(),
        });
    }
    if let Some(key) = crate::pull_request::Key::new(&path, "feat/controls") {
        app.shell.pull_requests.answered(
            vec![(
                key,
                Ok(Some(crate::pull_request::PullRequest {
                    number: 42,
                    url: "https://github.com/example/repo/pull/42".into(),
                    status: crate::pull_request::Status::Passed,
                    target_hold: None,
                    head: None,
                })),
            )],
            Instant::now(),
        );
    }

    // Add a second ended session so Earlier + reconnect/copy controls render too.
    let ended_id = session(&mut app, "former", &root);
    if let Some(a) = app.agents.iter_mut().find(|a| a.id.as_str() == ended_id) {
        a.status = AgentStatus::Exited { code: Some(0) };
        a.finished_at = Some(Utc::now() - chrono::Duration::minutes(10));
    }

    // Populate a board with cards (including an open card with links).
    let board = agentdocker_core::Board::from_template(
        project.id(),
        agentdocker_core::board::MAIN,
        "Main",
        "classic",
        "ORC",
        Utc::now(),
    )
    .unwrap();
    let mut card = agentdocker_core::Task::new(
        project.id(),
        "Audit control states",
        "",
        Some(agentdocker_core::Column::InProgress),
        "user",
        Vec::new(),
        Utc::now(),
    )
    .unwrap();
    card.column = agentdocker_core::Column::InProgress;
    card.lane = board
        .first(agentdocker_core::Column::InProgress)
        .map(|l| l.slug.clone());
    card.links.push(agentdocker_core::Link::new(
        agentdocker_core::LinkKind::Url,
        "https://example.com/spec",
    ));
    let card_id = card.id.clone();
    app.boards.insert(root.clone(), vec![board.clone()]);
    app.tasks = super::remote::Remote::ready(super::Board {
        project: root.clone(),
        cards: vec![card.clone()],
        times: Vec::new(),
        more: false,
        pending_more: None,
    });
    app.task_open = Some(card_id);
    app.card = super::remote::Remote::ready(super::CardDetail {
        task: card,
        board,
        comments: Vec::new(),
        history: Vec::new(),
        blockers: Vec::new(),
        children: Vec::new(),
        plan: None,
        files: Vec::new(),
        times: None,
    });

    // Populate an open question with ordinary + destructive choices and free text.
    let qid = agentdocker_core::MessageId::from("q-audit-1".to_owned());
    app.questions.push(agentdocker_core::Question {
        id: qid,
        from: agent_id.clone(),
        to: agentdocker_core::Destination::Agent(agentdocker_core::HUMAN.into()),
        text: "Proceed with release?".into(),
        asked_at: Utc::now(),
        expires_at: Utc::now() + chrono::Duration::minutes(10),
        form: agentdocker_core::QuestionForm {
            kind: agentdocker_core::QuestionKind::Question,
            options: vec![
                agentdocker_core::QuestionOption {
                    label: "Approve".into(),
                    description: "Continue the build".into(),
                },
                agentdocker_core::QuestionOption {
                    label: "Deny".into(),
                    description: "Stop and discard".into(),
                },
            ],
            allow_other: true,
            multi_select: false,
            ..Default::default()
        },
        presentation: None,
        stale_since: None,
    });

    // Populate a plan draft so Plans screen builds its Markdown editor & segments.
    let plan = agentdocker_core::Plan {
        id: "plan-1".into(),
        project: project.id(),
        title: "Interaction states".into(),
        status: agentdocker_core::PlanStatus::Active,
        body: "# Plan\nAll controls share one table.".into(),
        created_by: agentdocker_core::HUMAN.into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        revision: 1,
        edits: Vec::new(),
    };
    app.workspaces.insert(
        root.clone(),
        super::Workspace {
            plans: vec![plan.clone()],
            ..Default::default()
        },
    );
    app.shell.plan = super::shell::PlanPane::Open(Box::new(super::shell::OpenPlan {
        draft: super::shell::PlanDraft::of(&plan),
        base: plan.revision,
        plan,
        cards: Vec::new(),
    }));

    (app, path, agent_id)
}

/// Gate test: walks every control built by the desktop window across its screens
/// and overlays (discovered from `Collect`, never a hand-written list) in both
/// Light and Dark appearances — and under reduced motion — asserting every acting
/// control has distinct Hover, Pressed and Focused looks and the right cursor,
/// while disabled controls and standalone passive labels do not react to pointer.
#[test]
fn every_window_control_across_screens_has_hover_pressed_focus_disabled_and_cursor() {
    for (dark, reduced_motion) in [(false, false), (true, false), (false, true)] {
        let mut totals = AuditTotals::default();
        let (mut app, _path, agent_id) = populated_app(dark);
        app.shell.motion_allowed = !reduced_motion;

        // 1. Project Chat (header tabs, rail, palette trigger, PR chip, composer, send).
        app.screen = Screen::Chat;
        audit_screen(&app, "Chat", &mut totals);

        // 2. Agents (session rows, inspector details, copy-session-id, pause form).
        app.screen = Screen::Agents;
        app.shell.selected = Some(agent_id.clone());
        app.shell.session_details = true;
        audit_screen(&app, "Agents", &mut totals);

        // 3. Board (board card rows via InteractiveRow, open card detail, segments, links).
        app.screen = Screen::Board;
        audit_screen(&app, "Board", &mut totals);

        // 4. More menu overlay (selected & destructive menu items).
        app.screen = Screen::Plans;
        app.shell.menu = Some(super::menu::Menu::More);
        audit_screen(&app, "MoreMenu", &mut totals);
        app.shell.menu = None;

        // 5. Plans (plan list, segments, Markdown text_editor, memory inputs).
        app.screen = Screen::Plans;
        audit_screen(&app, "Plans", &mut totals);

        // 6. Inbox / Approvals (choice rows including destructive, composer, send).
        app.screen = Screen::Questions;
        audit_screen(&app, "Inbox", &mut totals);

        // 7. Settings (Light/Dark segments, Text size steppers, switches, palette swatches).
        app.screen = Screen::Settings;
        audit_screen(&app, "Settings", &mut totals);

        // 8. Tools & Console & Usage.
        app.screen = Screen::Runtimes;
        audit_screen(&app, "Tools", &mut totals);
        app.screen = Screen::Console;
        audit_screen(&app, "Commands", &mut totals);
        app.screen = Screen::Usage;
        audit_screen(&app, "Usage", &mut totals);

        // 9. Command palette & Launch dialog (audited directly above their modal scrims).
        app.screen = Screen::Chat;
        app.shell.palette.open = true;
        let palette_colors = style::Colors::new(dark);
        audit_view(
            || app.palette_view(palette_colors),
            app.theme(),
            dark,
            "CommandPalette",
            &mut totals,
        );
        app.shell.palette.open = false;
        audit_view(
            || app.launch_view(palette_colors),
            app.theme(),
            dark,
            "LaunchDialog",
            &mut totals,
        );

        // 10. All projects home.
        app.shell.catalog.selected = None;
        app.screen = Screen::Chat;
        audit_screen(&app, "AllProjects", &mut totals);

        let unexpected_skips: Vec<String> = totals
            .skipped_acting
            .iter()
            .filter(|(screen, id, _)| {
                !ALLOWED_SKIPPED_ACTING
                    .iter()
                    .any(|(s, allowed_id, reason)| {
                        *s == screen.as_str() && *allowed_id == id.as_str() && !reason.is_empty()
                    })
            })
            .map(|(screen, id, bounds)| {
                format!(
                    "{screen}:{id} ({:.1},{:.1} {:.1}x{:.1})",
                    bounds.x, bounds.y, bounds.width, bounds.height
                )
            })
            .collect();
        eprintln!(
            "controls_audit (dark={dark}, reduced={reduced_motion}): acting={} disabled={} passive={} skipped_acting={}",
            totals.acting,
            totals.disabled,
            totals.passive,
            totals.skipped_acting.len()
        );
        assert!(
            unexpected_skips.is_empty(),
            "dark={dark} reduced={reduced_motion}: acting controls were skipped without an allowlist reason ({}): {}",
            unexpected_skips.len(),
            unexpected_skips.join(", ")
        );
        assert!(
            totals.acting >= 40,
            "dark={dark} reduced={reduced_motion}: expected walker to audit at least 40 acting controls, saw {}",
            totals.acting
        );
        assert!(
            totals.disabled >= 3,
            "dark={dark} reduced={reduced_motion}: expected walker to audit disabled controls, saw {}",
            totals.disabled
        );
        assert!(
            totals.passive >= 2,
            "dark={dark} reduced={reduced_motion}: expected walker to audit passive labels, saw {}",
            totals.passive
        );
    }
}

/// Clicking a copy control immediately updates that control's own label to
/// `"Copied"`, uses generation-numbered one-shot clear timers so an older
/// timer never clears a newer copy, and leaves zero redraws at rest.
#[test]
fn copy_controls_show_in_control_copied_with_generation_numbered_clear_and_zero_idle_redraws() {
    let (mut app, _path, agent_id) = populated_app(false);
    app.screen = Screen::Agents;
    app.shell.selected = Some(agent_id);
    app.shell.session_details = true;

    let before = super::view::testing::seen(app.view());
    assert_eq!(
        before.control("copy-session-id").map(|c| c.1.as_str()),
        Some("Copy session ID")
    );

    let _ = app.update(Message::CopyFrom {
        control_id: "copy-session-id".into(),
        text: "abcdef123456".into(),
    });
    let first_seq = app.shell.copied_seq;
    let during = super::view::testing::seen(app.view());
    assert_eq!(
        during.control("copy-session-id").map(|c| c.1.as_str()),
        Some("Copied"),
        "copy button's own label changes to Copied in-control"
    );

    // A second copy advances the generation; the first timer arriving late must not wipe it.
    let _ = app.update(Message::CopyFrom {
        control_id: "card-link-copy-0".into(),
        text: "https://example.com/spec".into(),
    });
    let second_seq = app.shell.copied_seq;
    assert_ne!(first_seq, second_seq);
    let _ = app.update(Message::ClearCopied(first_seq));
    assert!(
        app.is_copied("card-link-copy-0"),
        "stale timer must not clear a newer copy"
    );
    let _ = app.update(Message::ClearCopied(second_seq));
    assert!(
        !app.is_copied("card-link-copy-0"),
        "matching generation clears Copied cleanly"
    );

    // Resting window requests zero redraws once timers settle.
    app.shell.motion_allowed = false;
    let mut w = window(&app);
    assert_eq!(w.redraw(&app), iced::window::RedrawRequest::Wait);
}

/// Pausing a project and sending a chat message immediately show in-control
/// busy feedback (`"Pausing…"` / `"Sending…"`) and disable duplicate presses
/// until the daemon answers.
#[test]
fn pause_and_send_controls_show_in_control_busy_feedback() {
    let (commands, _requests) = queue::channel();
    let (_messages, results) = std::sync::mpsc::sync_channel(MESSAGE_CAPACITY);
    let mut app = App::bare(commands, results);
    app.link.open();
    let _ = app.update(Message::Event(iced::Event::Window(
        iced::window::Event::Resized(audit_size()),
    )));
    let root = fixture_root("orchard");
    let path = PathBuf::from(&root);
    let project = ProjectRef::directory(&root);
    app.shell.catalog.remember(project, true).unwrap();
    app.shell.catalog.selected = Some(path);
    let _ = session(&mut app, "builder", &root);
    app.screen = Screen::Chat;

    // 1. Pause: opening form and submitting flips `pause-submit` to "Pausing…" (disabled).
    let _ = app.update(Message::PauseStart(root.clone()));
    let _ = app.update(Message::PauseDraft(root.clone(), "Hold work".into()));
    let ready_view = super::view::testing::seen(app.view());
    assert_eq!(
        ready_view
            .control("pause-submit")
            .map(|c| (c.1.as_str(), c.3)),
        Some(("Pause agents", true))
    );
    let _ = app.update(Message::PauseSubmit(root.clone()));
    let pending_view = super::view::testing::seen(app.view());
    assert_eq!(
        pending_view
            .control("pause-submit")
            .map(|c| (c.1.as_str(), c.3)),
        Some(("Pausing…", false))
    );

    // If the pause form is closed while a pause is still in flight, the header
    // pause button itself shows "Pausing…" and stays disabled.
    if let Some(ctrl) = app.pause_states.get_mut(&root) {
        ctrl.draft = None;
    }
    let header_busy = super::view::testing::seen(app.view());
    assert_eq!(
        header_busy
            .control("pause-project")
            .map(|c| (c.1.as_str(), c.3)),
        Some(("Pausing…", false))
    );

    // 2. Chat send: typing and sending flips `send-<key>` to "Sending…" (disabled).
    let send_id = super::view::testing::seen(app.view())
        .controls
        .into_iter()
        .find(|c| c.0.starts_with("send-"))
        .map(|c| c.0)
        .expect("project chat send control");
    let key = send_id.strip_prefix("send-").unwrap().to_owned();
    let _ = app.update(Message::ConversationDraft(
        key.clone(),
        "Checking in".into(),
    ));
    let before_send = super::view::testing::seen(app.view());
    assert_eq!(
        before_send.control(&send_id).map(|c| (c.1.as_str(), c.3)),
        Some(("Send", true))
    );
    let _ = app.update(Message::SendConversation(key));
    let during_send = super::view::testing::seen(app.view());
    assert_eq!(
        during_send.control(&send_id).map(|c| (c.1.as_str(), c.3)),
        Some(("Sending…", false))
    );
}

/// Source backstop: no screen file outside `crates/ui/src/controls*` may
/// construct raw Iced buttons, text inputs or text editors directly.
#[test]
fn no_screen_outside_controls_constructs_raw_iced_controls() {
    let ui_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![ui_src.clone()];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "controls") {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path.strip_prefix(&ui_src).unwrap().display().to_string();
            if rel == "controls.rs"
                || rel.starts_with("app/interaction/")
                || rel == "app/interaction.rs"
                || rel == "app/view/testing.rs"
                || rel.ends_with("/tests.rs")
            {
                continue;
            }
            let content = std::fs::read_to_string(&path).unwrap();
            let prod = content
                .split("\n#[cfg(test)]")
                .next()
                .unwrap_or(content.as_str());
            for (line_no, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for forbidden in [
                    "iced::widget::button(",
                    "iced::widget::text_input(",
                    "iced::widget::text_editor(",
                ] {
                    if trimmed.contains(forbidden) {
                        violations.push(format!("{rel}:{}: {trimmed}", line_no + 1));
                    }
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "raw Iced controls found outside crates/ui/src/controls*:\n{}",
        violations.join("\n")
    );
}
