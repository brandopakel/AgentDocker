//! Pointer and keyboard interaction, driven through the whole window the
//! way Iced's event loop drives it (see `view::testing::Window`): where
//! the focus lands, and whether it shows a ring, after a click that also
//! changes what is on screen.
use super::view::testing::{Focused, Window};
use super::*;
use agentdocker_core::{AgentSpec, AgentStatus, ProjectRef};

mod chat;
mod controls_audit;
mod history;

fn app() -> App {
    let (commands, _requests) = queue::channel();
    let (_messages, results) = std::sync::mpsc::sync_channel(MESSAGE_CAPACITY);
    let mut app = App::bare(commands, results);
    app.link.open();
    // As on a real resize, the panes need the window's width before
    // the first frame. Otherwise the first press itself reflows the list.
    let _ = app.update(Message::Event(iced::Event::Window(
        iced::window::Event::Resized(iced::Size::new(1400., 900.)),
    )));
    app.screen = Screen::Agents;
    app
}

/// An absolute folder for a fixture project, on every platform.
fn fixture_root(name: &str) -> String {
    if cfg!(windows) {
        format!(r"C:\work\{name}")
    } else {
        format!("/work/{name}")
    }
}

fn session(app: &mut App, name: &str, root: &str) -> String {
    let mut agent = AgentRecord::new(
        AgentSpec {
            name: name.into(),
            runtime: "claude-code".into(),
            ..Default::default()
        },
        false,
        Utc::now(),
    );
    agent.status = AgentStatus::Running;
    agent.project = Some(ProjectRef::directory(root));
    let id = agent.id.to_string();
    app.agents.push(agent);
    id
}

fn window(app: &App) -> Window {
    let mut window = Window::new(
        app.shell.width / app.scale_factor(),
        app.shell.height / app.scale_factor(),
    );
    window.show(app);
    window
}

fn centre(bounds: iced::Rectangle) -> iced::Point {
    bounds.center()
}

/// A session row in All projects, under its project's heading, opens the
/// session when clicked: the project's page, the same row now selected in
/// a list with no headings and the details beside it. The row lands in
/// fresh widget state there, and the click's focus is applied after the
/// view is rebuilt. However the click comes — a tap whose press and
/// release reach the window together, or a press and a release a frame
/// apart — the row is focused without a ring.
#[test]
fn a_clicked_session_row_that_moves_is_focused_without_a_ring() {
    for (tap, width) in [(true, 1400.), (false, 1400.), (true, 1180.), (false, 1180.)] {
        let mut app = app();
        if width != app.shell.width {
            let _ = app.update(Message::Event(iced::Event::Window(
                iced::window::Event::Resized(iced::Size::new(width, 900.)),
            )));
        }
        session(&mut app, "kestrel", &fixture_root("minio-lab"));
        session(&mut app, "heron", &fixture_root("keel"));
        let id = session(&mut app, "osprey", &fixture_root("minio-lab"));
        assert!(app.all_projects());
        let mut window = window(&app);
        let row = window
            .bounds(&app, &format!("session-{id}"))
            .expect("the row in All projects");
        let heard = if tap {
            window.tap(&mut app, centre(row))
        } else {
            window.click(&mut app, centre(row))
        };
        assert!(
            heard.iter().any(|m| m.starts_with("OpenSession")),
            "the click opened the session: {heard:?}"
        );
        assert!(!app.all_projects(), "the project's page is on view");
        assert_eq!(app.shell.selected.as_deref(), Some(id.as_str()));
        let focused = window.focused(&app);
        assert!(
            focused.iter().all(|f| !f.ringed),
            "tap={tap}: a click leaves no ring: {focused:?}"
        );
    }
}

/// The same in a project's own list: selecting a session puts its
/// details beside the list, which moves the list in the widget tree.
#[test]
fn selecting_a_session_in_a_project_leaves_no_ring() {
    let mut app = app();
    let id = session(&mut app, "kestrel", &fixture_root("minio-lab"));
    session(&mut app, "heron", &fixture_root("minio-lab"));
    app.shell
        .catalog
        .remember(ProjectRef::directory(fixture_root("minio-lab")), false)
        .unwrap();
    let _ = app.update(Message::SelectProject(fixture_root("minio-lab").into()));
    app.screen = Screen::Agents;
    assert!(!app.all_projects());
    let mut window = window(&app);
    let row = window
        .bounds(&app, &format!("session-{id}"))
        .expect("the row");
    window.tap(&mut app, centre(row));
    assert_eq!(app.shell.selected.as_deref(), Some(id.as_str()));
    let focused = window.focused(&app);
    assert_eq!(
        focused,
        [Focused {
            id: format!("session-{id}"),
            ringed: false
        }],
        "the clicked row has the focus, without a ring"
    );
}

/// A click lands while the list changes under it: a session that has just
/// started takes the top row, and every row below moves down one. The
/// clicked row's focus is applied to the row's new place, whose widget
/// state was the row above's until this frame; it is still the pointer's
/// focus, with no ring.
#[test]
fn a_row_clicked_while_a_new_session_pushes_it_down_shows_no_ring() {
    let mut app = app();
    let root = &fixture_root("minio-lab");
    let first = session(&mut app, "kestrel", root);
    let clicked = session(&mut app, "heron", root);
    session(&mut app, "osprey", root);
    app.shell
        .catalog
        .remember(ProjectRef::directory(root), false)
        .unwrap();
    let _ = app.update(Message::SelectProject(root.into()));
    app.screen = Screen::Agents;
    // The details are open already, so selecting another session keeps
    // the list where it is in the tree.
    let _ = app.update(Message::SelectSession(first));
    let mut window = window(&app);
    let row = window
        .bounds(&app, &format!("session-{clicked}"))
        .expect("the row");
    let messages = window.dispatch(&app, &super::view::testing::tap(centre(row)), {
        iced::mouse::Cursor::Available(centre(row))
    });
    // The same pass of the event loop brings the new session.
    let mut newest = AgentRecord::new(
        AgentSpec {
            name: "plover".into(),
            runtime: "codex".into(),
            ..Default::default()
        },
        false,
        Utc::now() + chrono::Duration::seconds(5),
    );
    newest.status = AgentStatus::Running;
    newest.project = Some(ProjectRef::directory(root));
    app.agents.push(newest);
    window.deliver(&mut app, messages);
    assert_eq!(app.shell.selected.as_deref(), Some(clicked.as_str()));
    assert_eq!(
        window.focused(&app),
        [Focused {
            id: format!("session-{clicked}"),
            ringed: false
        }],
    );
}

fn project_page(app: &mut App, root: &str) {
    app.shell
        .catalog
        .remember(ProjectRef::directory(root), false)
        .unwrap();
    let _ = app.update(Message::SelectProject(root.into()));
    app.screen = Screen::Agents;
}

#[test]
fn header_and_rosters_keep_names_and_actions_at_both_widths() {
    use super::view::testing::seen;
    let mut app = app();
    let root = fixture_root("garden");
    project_page(&mut app, &root);
    let id = session(&mut app, "reader", &root);
    app.activity
        .insert(id.clone(), Activity::Working { since: Utc::now() });
    let tool = agent_tool_label(&app.agents[0]);
    for width in [1400.0, 760.0] {
        app.shell.width = width;
        app.panes.window_width(width);
        for (screen, prefix) in [(Screen::Agents, "session"), (Screen::Chat, "chat-agent")] {
            app.screen = screen;
            let mut window = window(&app);
            for control in [
                "history-back",
                "project-tab-Chat",
                "project-tab-Agents",
                "project-tab-Board",
                "project-more",
            ] {
                let bounds = window.bounds(&app, control).expect(control);
                assert!(
                    bounds.y >= 0. && bounds.y + bounds.height <= 64.,
                    "{control}: {bounds:?}"
                );
            }
            let view = seen(app.view());
            assert!(
                view.texts.contains(&tool),
                "missing {tool} on {screen:?} at {width}"
            );
            let label = &view.control(&format!("{prefix}-{id}")).unwrap().1;
            assert!(
                label.contains("reader") && label.contains("Working"),
                "{label}"
            );
        }
    }
}

#[test]
fn working_rows_only_schedule_while_visible_focused_and_motion_is_allowed() {
    use iced::window::RedrawRequest;
    let mut app = app();
    let root = fixture_root("garden");
    project_page(&mut app, &root);
    let id = session(&mut app, "reader", &root);
    let mut window = window(&app);
    app.shell.motion_allowed = true;
    assert_eq!(window.redraw(&app), RedrawRequest::Wait);
    app.activity
        .insert(id.clone(), Activity::Working { since: Utc::now() });
    assert!(matches!(window.redraw(&app), RedrawRequest::At(_)));
    app.shell.unfocused = true;
    assert_eq!(window.redraw(&app), RedrawRequest::Wait);
    app.shell.unfocused = false;
    let _ = app.update(Message::MotionAllowed(false));
    assert_eq!(window.redraw(&app), RedrawRequest::Wait);
    let _ = app.update(Message::MotionAllowed(true));
    app.screen = Screen::Settings;
    assert_eq!(window.redraw(&app), RedrawRequest::Wait);
}

fn named(key: iced::keyboard::key::Named) -> iced::keyboard::Key {
    iced::keyboard::Key::Named(key)
}

/// A menu opened from the keyboard takes the focus to its first entry,
/// and keeps it there through the frames that follow; Escape closes it
/// and gives the focus, ringed, back to the control that opened it.
#[test]
fn escape_gives_a_keyboard_opened_menu_back_to_its_opener() {
    use iced::keyboard::key::Named;
    let mut app = app();
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    window.deliver(&mut app, vec![Message::Focus("project-more".into())]);
    window.key(&mut app, named(Named::Enter));
    assert!(app.shell.menu_is(&Menu::More), "Enter opened the menu");
    let ringed = |id: &str| {
        [Focused {
            id: id.into(),
            ringed: true,
        }]
    };
    assert_eq!(window.focused(&app), ringed("project-tab-Journal"));
    window.show(&app);
    assert_eq!(
        window.focused(&app),
        ringed("project-tab-Journal"),
        "the entry keeps the focus once the view is built again"
    );
    window.key(&mut app, named(Named::Escape));
    assert!(!app.shell.menu_is(&Menu::More), "Escape closed it");
    assert_eq!(window.focused(&app), ringed("project-more"));
}

/// Opened by the pointer, a menu leaves the focus with its trigger,
/// quietly; Escape or a press elsewhere closes it with no ring anywhere.
#[test]
fn a_pointer_opened_menu_closes_leaving_no_ring() {
    use iced::keyboard::key::Named;
    for escape in [true, false] {
        let mut app = app();
        project_page(&mut app, &fixture_root("keel"));
        let mut window = window(&app);
        let more = window.bounds(&app, "project-more").expect("the More tab");
        window.tap(&mut app, more.center());
        assert!(app.shell.menu_is(&Menu::More));
        if escape {
            window.key(&mut app, named(Named::Escape));
        } else {
            // The page's own margin: nothing to press there.
            window.tap(&mut app, iced::Point::new(1395.0, 895.0));
        }
        assert!(!app.shell.menu_is(&Menu::More), "escape={escape}: closed");
        let focused = window.focused(&app);
        assert!(
            focused.iter().all(|f| !f.ringed),
            "escape={escape}: {focused:?}"
        );
        assert_eq!(app.shell.menu_opener, None);
    }
}

/// A menu the keyboard opened and the pointer closed, by a press on
/// nothing, does not hand the focus back: the pointer has moved on.
#[test]
fn a_keyboard_opened_menu_closed_by_the_pointer_leaves_no_ring() {
    use iced::keyboard::key::Named;
    let mut app = app();
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    window.deliver(&mut app, vec![Message::Focus("project-more".into())]);
    window.key(&mut app, named(Named::Enter));
    assert!(app.shell.menu_is(&Menu::More));
    window.tap(&mut app, iced::Point::new(1395.0, 895.0));
    assert!(!app.shell.menu_is(&Menu::More));
    let focused = window.focused(&app);
    assert!(focused.iter().all(|f| !f.ringed), "{focused:?}");
}

/// A click in a field's words puts the caret there, and typing goes in
/// there: the focus the click asks for does not move the caret to the end
/// of the draft.
#[test]
fn a_click_in_a_field_keeps_the_caret_where_it_was_put() {
    let mut app = app();
    session(&mut app, "kestrel", &fixture_root("keel"));
    app.shell.search = "hello world".into();
    let mut window = window(&app);
    let field = window.bounds(&app, "session-search").expect("the search");
    // Just inside the field's left padding: before the first letter.
    window.tap(&mut app, iced::Point::new(field.x + 11.0, field.center_y()));
    window.typed(&mut app, "X");
    assert_eq!(app.shell.search, "Xhello world");
}

/// The launch dialog takes the focus into its task field as it opens, so
/// nothing under its scrim keeps the focus — or answers Enter and Space
/// typed into the dialog.
#[test]
fn the_launch_dialog_takes_the_focus_from_the_page_under_it() {
    let mut app = app();
    session(&mut app, "kestrel", &fixture_root("keel"));
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    let filter = window
        .bounds(&app, "sessions-attention")
        .expect("the Needs input filter");
    window.tap(&mut app, filter.center());
    assert_eq!(
        window.focused(&app),
        [Focused {
            id: "sessions-attention".into(),
            ringed: false
        }],
    );
    window.deliver(&mut app, vec![Message::ShowLaunch]);
    assert!(app.shell.launch);
    assert_eq!(window.focused(&app), [], "no control under the scrim");
    window.typed(&mut app, "x");
    assert_eq!(app.shell.launch_prompt, "x", "typing goes to the task");
}

/// A press on a row that the list's edge cuts in half focuses it where it
/// is: the list does not scroll under the pointer between the press and
/// the release, which would move the row away from the click.
#[test]
fn a_press_on_a_half_hidden_row_does_not_scroll_the_list() {
    let mut app = app();
    let ids: Vec<String> = (0..40)
        .map(|n| session(&mut app, &format!("worker-{n}"), &fixture_root("keel")))
        .collect();
    project_page(&mut app, &fixture_root("keel"));
    // Fit the viewport to a real row. A fixed height can land in the
    // gap between two rows, depending on the fonts and row padding.
    let mut initial = window(&app);
    let (list, _) = initial.scrollable(&app, "workspace-scroll").unwrap();
    let (id, row) = ids
        .iter()
        .find_map(|id| {
            let row = initial.bounds(&app, &format!("session-{id}"))?;
            (row.center_y() >= list.center_y() && row.center_y() < list.y + list.height)
                .then_some((id, row))
        })
        .expect("a row in the lower half of the list");
    app.shell.height += (row.center_y() - list.y - list.height) * app.scale_factor();

    let mut window = window(&app);
    let row = window.bounds(&app, &format!("session-{id}")).unwrap();
    let (list, before) = window.scrollable(&app, "workspace-scroll").unwrap();
    let bottom = list.y + list.height;
    assert!(row.y < bottom - 4.0 && row.y + row.height > bottom + 4.0);
    let heard = window.click(&mut app, iced::Point::new(row.center_x(), row.y + 2.0));
    assert_eq!(
        window.scrollable(&app, "workspace-scroll").unwrap().1,
        before
    );
    assert!(
        heard.iter().any(|m| m == &format!("SelectSession({id:?})")),
        "the click landed: {heard:?}"
    );
}

fn ringed(id: &str) -> [Focused; 1] {
    [Focused {
        id: id.into(),
        ringed: true,
    }]
}

/// Focus `id` from the keyboard, as Tab would leave it.
fn keyboard_focus(window: &mut Window, app: &mut App, id: &str) {
    window.deliver(app, vec![Message::Focus(id.into())]);
    assert_eq!(window.focused(app), ringed(id));
}

/// An entry chosen with Enter in a menu the keyboard opened, when the
/// choice closes the menu, gives the focus back to the menu's opener.
#[test]
fn enter_on_a_menu_entry_gives_the_focus_back_to_its_opener() {
    use iced::keyboard::key::Named;
    let mut app = app();
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    keyboard_focus(&mut window, &mut app, "project-more");
    window.key(&mut app, named(Named::Enter));
    assert_eq!(window.focused(&app), ringed("project-tab-Journal"));
    window.key(&mut app, named(Named::Enter));
    assert!(
        !app.shell.menu_is(&Menu::More),
        "the choice closed the menu"
    );
    assert_eq!(app.screen, Screen::Journal, "and went to History");
    assert_eq!(window.focused(&app), ringed("project-more"));
}

/// The roles menu, opened from the keyboard, takes the focus to its first
/// role; choosing one keeps the menu open and the focus in it; Escape
/// gives the focus back to the tag that opened it.
#[test]
fn the_roles_menu_takes_and_gives_back_the_keyboards_focus() {
    use iced::keyboard::key::Named;
    let mut app = app();
    let root = &fixture_root("orchard");
    let id = session(&mut app, "reviewer-one", root);
    project_page(&mut app, root);
    app.palettes_asked.insert(root.into());
    let palette =
        agentdocker_core::role::defaults(&agentdocker_core::ProjectId::from("orchard"), Utc::now());
    let first = palette[0].role.clone();
    app.palettes.insert(root.into(), Some(palette));
    let _ = app.update(Message::SelectSession(id.clone()));
    let mut window = window(&app);
    keyboard_focus(&mut window, &mut app, "session-roles");
    window.key(&mut app, named(Named::Enter));
    assert_eq!(app.shell.roles_menu(), Some(id.as_str()));
    let pick = format!("role-pick-{id}-{first}");
    assert_eq!(window.focused(&app), ringed(&pick));
    window.key(&mut app, named(Named::Escape));
    assert_eq!(app.shell.roles_menu(), None);
    assert_eq!(window.focused(&app), ringed("session-roles"));
}

/// The model and effort menus take the keyboard's focus to their first
/// entry when the keyboard opens them, and leave it alone for the pointer.
#[test]
fn the_launch_choice_menus_take_the_focus_only_from_the_keyboard() {
    use super::shell::ChoiceMenu;
    for (which, key) in [(ChoiceMenu::Model, "model"), (ChoiceMenu::Effort, "effort")] {
        let mut app = app();
        let _ = app.update(Message::LaunchChoiceMenu(Some(which)));
        assert_eq!(
            app.shell.menu_opener.as_deref(),
            Some(&*format!("launch-{key}"))
        );
        let _ = app.update(Message::LaunchChoiceMenu(None));
        assert_eq!(app.shell.menu_opener, None, "closed: nothing to give back");
        let _ = app.update(Message::Pressed(format!("launch-{key}")));
        let _ = app.update(Message::LaunchChoiceMenu(Some(which)));
        assert_eq!(app.shell.menu_opener, None, "the pointer opened it");
    }
}

/// Back and Forward pressed with the pointer leave no ring, on the arrow
/// or on the place they land on, and what had the focus where the person
/// went does not follow them back.
#[test]
fn back_and_forward_by_the_pointer_leave_no_ring() {
    let mut app = app();
    let id = session(&mut app, "kestrel", &fixture_root("keel"));
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    let row = window
        .bounds(&app, &format!("session-{id}"))
        .expect("the row");
    window.tap(&mut app, row.center());
    let board = window
        .bounds(&app, "project-tab-Board")
        .expect("the Board tab");
    window.tap(&mut app, board.center());
    assert_eq!(app.screen, Screen::Board);
    // Something on the board has the keyboard when the person goes back.
    keyboard_focus(&mut window, &mut app, "project-tab-Chat");
    for (arrow, screen) in [
        ("history-back", Screen::Agents),
        ("history-forward", Screen::Board),
        ("history-back", Screen::Agents),
    ] {
        let at = window.bounds(&app, arrow).expect("the arrow");
        window.tap(&mut app, at.center());
        assert_eq!(app.screen, screen, "{arrow}");
        let focused = window.focused(&app);
        assert!(focused.iter().all(|f| !f.ringed), "{arrow}: {focused:?}");
    }
    assert_eq!(app.shell.selected.as_deref(), Some(id.as_str()));
}

/// A menu opened by a click and closed with Escape, opened again with
/// Enter straight away, is the keyboard's: Enter takes the focus into it,
/// though Escape and Enter were both taken by controls and the app's own
/// key handling never heard them.
#[test]
fn enter_after_a_click_and_escape_opens_the_menu_for_the_keyboard() {
    use iced::keyboard::key::Named;
    let mut app = app();
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    let more = window.bounds(&app, "project-more").expect("the More tab");
    window.tap(&mut app, more.center());
    assert!(app.shell.menu_is(&Menu::More), "the click opened it");
    window.key(&mut app, named(Named::Escape));
    assert!(!app.shell.menu_is(&Menu::More), "Escape closed it");
    window.key(&mut app, named(Named::Enter));
    assert!(app.shell.menu_is(&Menu::More), "Enter opened it again");
    assert_eq!(window.focused(&app), ringed("project-tab-Journal"));
    assert_eq!(app.shell.menu_opener.as_deref(), Some("project-more"));
}

/// Model and Effort sit inside the launch dialog: a choice made from the
/// keyboard, with Enter or Space, gives the focus back to the chip that
/// opened the menu — the dialog was open before the choice, so it does not
/// count as a layer the choice opened.
#[test]
fn a_keyboard_choice_in_the_launch_dialog_returns_to_its_chip() {
    use agentdocker_core::model_choice::{ModelChoices, ModelOption};
    use iced::keyboard::key::Named;
    for (key, chooses) in [("model", Named::Enter), ("effort", Named::Space)] {
        let mut app = app();
        project_page(&mut app, &fixture_root("keel"));
        let _ = app.update(Message::ShowLaunch);
        assert!(app.shell.launch);
        app.shell.launch_runtime = Some("claude-code".into());
        app.shell.launch_choices = Some((
            "claude-code".into(),
            ModelChoices {
                default_model: Some("a".into()),
                default_effort: Some("low".into()),
                models: vec![ModelOption {
                    id: "a".into(),
                    name: "A".into(),
                    efforts: vec!["low".into(), "high".into()],
                }],
                efforts: vec![],
            },
        ));
        let mut window = window(&app);
        let chip = format!("launch-{key}");
        keyboard_focus(&mut window, &mut app, &chip);
        window.key(&mut app, named(Named::Enter));
        assert!(
            matches!(app.shell.menu, Some(Menu::LaunchChoice(_))),
            "{key}: opened"
        );
        assert_eq!(window.focused(&app), ringed(&format!("{chip}-default")));
        window.key(&mut app, named(chooses));
        assert_eq!(app.shell.menu, None, "{key}: chosen");
        assert!(app.shell.launch, "the dialog stays");
        assert_eq!(window.focused(&app), ringed(&chip), "{key}");
    }
}

/// A keyboard choice that opens a dialog leaves the focus to the dialog:
/// **Launch agent**'s menu, opened from the keyboard, launches with the
/// chosen tool into the dialog's task field, not back to the menu's button
/// under the scrim.
#[test]
fn a_keyboard_choice_that_opens_the_dialog_leaves_the_focus_there() {
    use iced::keyboard::key::Named;
    let mut app = app();
    let (support_tier, missing_capabilities) = agentdocker_core::runtime::support_of("claude-code");
    app.runtimes = vec![agentdocker_core::runtime::RuntimeInfo {
        name: "claude-code".into(),
        vendor: "fixture".into(),
        label: runtime_label("claude-code"),
        cli: Some("/fixture/provider".into()),
        version: None,
        apps: vec![],
        extensions: vec![],
        incomplete: vec![],
        config_dir: None,
        mcp: agentdocker_core::runtime::Wiring::Missing,
        hooks: agentdocker_core::runtime::Wiring::Missing,
        hooks_missing: vec![],
        shell: agentdocker_core::runtime::Wiring::Unsupported,
        running: 0,
        support_tier,
        missing_capabilities,
        unfinished_setup: None,
    }];
    project_page(&mut app, &fixture_root("keel"));
    let mut window = window(&app);
    keyboard_focus(&mut window, &mut app, "launch-menu");
    window.key(&mut app, named(Named::Enter));
    assert!(app.shell.menu_is(&Menu::LaunchTools));
    assert_eq!(window.focused(&app), ringed("launch-with-claude-code"));
    window.key(&mut app, named(Named::Enter));
    assert!(app.shell.launch, "the choice opened the dialog");
    assert_eq!(window.focused(&app), [], "the task field has the focus");
    assert_eq!(app.shell.menu_opener, None);
}

fn mapped_board() -> App {
    use agentdocker_core::{Board as Workflow, Column, Task};
    let mut app = app();
    let root = fixture_root("garden");
    project_page(&mut app, &root);
    app.screen = Screen::Board;
    app.panes.window_width(app.shell.width);
    let project = ProjectRef::directory(&root).id();
    let workflow = Workflow::from_template(
        project.clone(),
        "main",
        "Garden",
        "agents",
        "GR",
        Utc::now(),
    )
    .unwrap();
    app.boards.insert(root.clone(), vec![workflow]);
    let templates = [
        ("approved", Column::Ready, "Choose a site"),
        ("analyst", Column::InProgress, "Measure the shade"),
        ("blocked", Column::Blocked, "Plant the bulbs"),
        ("testing", Column::Review, "Test the irrigation"),
        ("done", Column::Done, "Order seeds"),
        ("cancelled", Column::Cancelled, "Replace the trellis"),
    ];
    let mut cards: Vec<_> = templates
        .iter()
        .enumerate()
        .map(|(i, (lane, column, title))| {
            let mut card = Task::new(
                project.clone(),
                title,
                "",
                Some(*column),
                "user",
                vec![],
                Utc::now(),
            )
            .unwrap();
            card.key = format!("GR-{}", i + 1);
            card.lane = Some((*lane).into());
            card
        })
        .collect();
    cards[0].external_blocker = "Surveyor".into();
    cards[1].tags.push("garden".into());
    cards[2].blocked_by = vec![cards[3].id.clone()];
    let mut times: Vec<_> = cards
        .iter()
        .map(|t| agentdocker_core::timing::card_times(t, &[], true, Utc::now()))
        .collect();
    times[2].prior_lane = Some("analyst".into());
    app.tasks = super::remote::Remote::ready(Board {
        project: root,
        cards,
        times,
        ..Default::default()
    });
    app
}

#[test]
fn map_accesskit_publishes_one_settled_word_and_keeps_the_wait() {
    let mut app = mapped_board();
    app.shell.motion_allowed = true;
    let id = format!("task-{}", app.tasks.value().unwrap().cards[0].id);
    let mut w = window(&app);
    keyboard_focus(&mut w, &mut app, &id);
    w.redraw(&app);
    let mut changes = vec![];
    let mut observe = |w: &mut Window, app: &App| {
        let node = w.node(app, &id);
        assert!(node.live().is_none());
        let name = node.label().unwrap().to_owned();
        assert!(name.contains("Surveyor"));
        if changes.last() != Some(&name) {
            changes.push(name.clone());
        }
        name
    };
    let first = observe(&mut w, &app);
    assert!(first.contains("WAITING"));
    let past = chrono::Local::now().date_naive().pred_opt().unwrap();
    app.tasks.value_mut().unwrap().cards[0].due = Some(past);
    assert_eq!(observe(&mut w, &app), first);
    w.redraw(&app);
    app.tasks.value_mut().unwrap().times[0].work = Some(agentdocker_core::card_state::Work {
        changes: true,
        ..Default::default()
    });
    assert_eq!(observe(&mut w, &app), first);
    let later = iced::time::Instant::now() + Duration::from_secs(3);
    let (_, messages) = w.frame(&app, later);
    assert!(matches!(&messages[..], [Message::WordsSettled]));
    w.deliver(&mut app, messages);
    let settled = observe(&mut w, &app);
    assert!(settled.contains("CHANGES"));
    assert_eq!(observe(&mut w, &app), settled);
    assert!(w.frame(&app, later).1.is_empty());
    assert_eq!(changes, [first, settled]);

    app.shell.unfocused = true;
    app.tasks.value_mut().unwrap().times[0].work = None;
    assert!(w.node(&app, &id).label().unwrap().contains("OVERDUE"));
    app.shell.unfocused = false;
    app.shell.motion_allowed = false;
    app.tasks.value_mut().unwrap().cards[0].due = None;
    assert!(w.node(&app, &id).label().unwrap().contains("WAITING"));
    assert!(w.frame(&app, later).1.is_empty());
}

#[test]
fn a_comment_and_another_cards_move_leave_a_settled_row_alone() {
    let mut app = mapped_board();
    app.shell.motion_allowed = true;
    let mut w = window(&app);
    w.redraw(&app);
    let later = iced::time::Instant::now() + Duration::from_secs(3);
    assert!(w.frame(&app, later).1.is_empty());
    let cards = &app.tasks.value().unwrap().cards;
    let project = cards[0].project.clone();
    let first = cards[0].id.clone();
    let second = cards[1].id.clone();
    let id = format!("task-{first}");
    let name = w.node(&app, &id).label().unwrap().to_owned();
    for event in [
        EventKind::TaskCommented {
            task: first,
            project: project.clone(),
            by: "user".into(),
            comment: String::from("test").into(),
        },
        EventKind::TaskMoved {
            task: second,
            project,
            by: "user".into(),
            column: agentdocker_core::Column::Review,
            lane: Some("testing".into()),
        },
    ] {
        app.on_event(Event::new(event, Utc::now()));
        let (request, msgs) = w.frame(&app, later);
        assert_eq!(request, iced::window::RedrawRequest::Wait);
        assert!(msgs.is_empty());
        assert_eq!(w.node(&app, &id).label(), Some(name.as_str()));
    }
}

#[test]
fn a_lapsed_review_keeps_its_round_and_names_the_absent_holder() {
    let mut app = mapped_board();
    let board = app.tasks.value_mut().unwrap();
    board.cards[3].assignee = Some(agentdocker_core::AgentId::from("reader"));
    board.times[3].work = Some(agentdocker_core::card_state::Work {
        requests: Some(1),
        ..Default::default()
    });
    let id = format!("task-{}", board.cards[3].id);
    let mut w = window(&app);
    let node = w.node(&app, &id);
    let name = node.label().unwrap();
    assert!(
        name.contains("ROUND 2") && name.contains("not being worked on"),
        "{name}"
    );
    assert!(!name.contains("UNHELD"));
}

#[test]
fn map_keeps_the_actual_lanes_and_reveals_opened_cards() {
    use super::view::testing::seen;
    let mut app = mapped_board();
    let ids: Vec<_> = app
        .tasks
        .value()
        .unwrap()
        .cards
        .iter()
        .map(|t| t.id.clone())
        .collect();
    let row = |i: usize| format!("task-{}", ids[i]);
    for dark in [false, true] {
        let shown = seen(app.board_view(style::Colors::new(dark)));
        for slug in [
            "backlog",
            "approved",
            "analyst",
            "in_progress",
            "testing",
            "uat",
            "done",
            "blocked",
            "cancelled",
        ] {
            assert!(
                shown.control(&format!("lane-add-card-{slug}")).is_some(),
                "{slug}"
            );
        }
        assert!(shown.control(&row(0)).unwrap().1.contains("Surveyor"));
        assert!(shown.control(&row(0)).unwrap().1.contains("WAITING"));
        assert!(shown.control(&row(2)).unwrap().1.contains("GR-4"));
        assert!(shown.control(&row(4)).is_none() && shown.control(&row(5)).is_none());
        assert!(
            shown
                .control("lane-fold-done")
                .unwrap()
                .1
                .contains("Done 1")
        );
        let order: Vec<_> = shown
            .controls
            .iter()
            .filter(|c| ids.iter().any(|id| c.0 == format!("task-{id}")))
            .map(|c| c.0.clone())
            .collect();
        assert_eq!(order, vec![row(0), row(1), row(2), row(3)]);
    }
    let view = |app: &App| seen(app.board_view(style::Colors::new(false)));
    let _ = app.update(Message::BoardQuery("seeds".into()));
    assert!(view(&app).control(&row(4)).is_some());
    assert!(
        view(&app)
            .control("lane-fold-cancelled")
            .unwrap()
            .1
            .contains("Cancelled 0")
    );
    let _ = app.update(Message::BoardQuery(String::new()));
    let _ = app.update(Message::BoardLayout);
    assert!(
        view(&app)
            .control(&format!("task-row-{}", ids[4]))
            .is_some()
    );
    let _ = app.update(Message::TaskOpen(ids[4].clone()));
    let _ = app.update(Message::BoardLayout);
    assert!(view(&app).control(&row(4)).is_some());
    assert!(
        view(&app)
            .control(&format!("task-archive-{}", ids[4]))
            .is_some()
    );
    let _ = app.update(Message::BoardFold("done".into(), false));
    assert!(app.task_open.is_none() && view(&app).control(&row(4)).is_none());
    let _ = app.update(Message::TaskOpen(ids[5].clone()));
    assert!(view(&app).control(&row(5)).is_some());
    let _ = app.update(Message::BoardDense);
    assert!(!view(&app).texts.iter().any(|text| text == "garden"));
}

#[test]
fn map_filters_before_folding_and_opens_a_card_by_keyboard() {
    use super::{shell::BoardFilterKind, view::testing::seen};
    use iced::keyboard::key::Named;
    let mut app = mapped_board();
    let view = |app: &App| seen(app.board_view(style::Colors::new(false)));
    let cards = &app.tasks.value().unwrap().cards;
    let row = format!("task-{}", cards[0].id);
    let id = cards[1].id.clone();
    let tagged = format!("task-{id}");
    let done = |app: &App| view(app).texts.iter().any(|s| s == "Done");
    assert!(done(&app), "stats count the folded card");
    let filter = || Message::BoardFilter(BoardFilterKind::Blocked);
    let _ = app.update(filter());
    assert!(view(&app).control(&row).is_some() && view(&app).control(&tagged).is_none());
    assert!(!done(&app));
    let _ = app.update(filter());
    let _ = app.update(Message::TagFilter("garden".into()));
    assert!(view(&app).control(&row).is_none() && view(&app).control(&tagged).is_some());
    assert!(
        view(&app)
            .control("lane-fold-done")
            .unwrap()
            .1
            .contains("Done 0")
    );
    let mut w = window(&app);
    keyboard_focus(&mut w, &mut app, &tagged);
    w.key(&mut app, named(Named::Enter));
    assert_eq!(app.task_open, Some(id));
}

#[test]
fn map_returns_to_the_open_row_below_the_fold() {
    let mut app = mapped_board();
    app.shell.height = 490.;
    let id = app.tasks.value().unwrap().cards[4].id.clone();
    let mut w = window(&app);
    w.deliver(
        &mut app,
        vec![Message::BoardLayout, Message::TaskOpen(id.clone())],
    );
    w.deliver(&mut app, vec![Message::BoardLayout]);
    let visible = |w: &mut Window, app: &App| {
        let row = w.bounds(app, &format!("task-{id}")).unwrap();
        let (viewport, offset) = w.scrollable(app, "workspace-scroll").unwrap();
        assert!(offset.y > 0.);
        assert!(row.y - offset.y >= viewport.y - 1.);
        assert!(
            row.y + row.height - offset.y <= viewport.y + viewport.height + 1.,
            "{row:?} {offset:?} {viewport:?}"
        );
    };
    visible(&mut w, &app);
    w.deliver(&mut app, vec![Message::BoardFold("done".into(), false)]);
    w.deliver(&mut app, vec![Message::GoBack]);
    visible(&mut w, &app);
}

#[test]
fn map_press_opens_and_closed_fold_accepts_a_drop() {
    use iced::mouse::{Button, Cursor, Event as Mouse};
    let mut app = mapped_board();
    let id = app.tasks.value().unwrap().cards[0].id.clone();
    let row = format!("task-{id}");
    let mut w = window(&app);
    let point = |w: &mut Window, app: &App| {
        let r = w.bounds(app, &row).unwrap();
        iced::Point::new(r.x + 40., r.center_y())
    };
    app.shell.motion_allowed = true;
    w.redraw(&app);
    app.tasks.value_mut().unwrap().cards[0]
        .external_blocker
        .clear();
    w.redraw(&app);
    let start = point(&mut w, &app);
    w.tap(&mut app, start);
    assert_eq!(app.task_open, Some(id.clone()));
    w.deliver(&mut app, vec![Message::TaskOpen(id.clone())]);
    let start = point(&mut w, &app);
    w.events(
        &mut app,
        &[
            iced::Event::Mouse(Mouse::CursorMoved { position: start }),
            iced::Event::Mouse(Mouse::ButtonPressed(Button::Left)),
        ],
        Cursor::Available(start),
    );
    assert_eq!(app.shell.dragging, Some(id.clone()));
    let (commands, requests) = queue::channel();
    app.tx = commands;
    let fold = w.bounds(&app, "lane-fold-done").unwrap();
    let end = iced::Point::new(fold.x + 30., fold.center_y());
    w.events(
        &mut app,
        &[iced::Event::Mouse(Mouse::CursorMoved { position: end })],
        Cursor::Available(end),
    );
    assert_eq!(app.shell.drag_target, Some(("done".into(), None)));
    w.events(
        &mut app,
        &[iced::Event::Mouse(Mouse::ButtonReleased(Button::Left))],
        Cursor::Available(end),
    );
    assert!(app.shell.dragging.is_none() && app.task_open.is_none());
    assert!(requests.try_iter().any(|cmd| matches!(
        cmd, Cmd::TaskMove { task, to, before: None, .. } if task == id && to == "done"
    )));

    // Dropping before a held train moves to its real lane, not the
    // station it was held at.
    let blocked = app.tasks.value().unwrap().cards[2].id.clone();
    w.deliver(
        &mut app,
        vec![
            Message::DragStart(id.clone()),
            Message::DragOver("blocked".into(), Some(blocked.clone())),
            Message::DragDrop,
        ],
    );
    assert!(requests.try_iter().any(|cmd| matches!(
        cmd, Cmd::TaskMove { task, to, before: Some(before), .. }
        if task == id && to == "blocked" && before == blocked
    )));
}

#[test]
fn agent_signal_flap_and_fix_fit_with_zoom_and_the_inspector() {
    use super::view::testing::seen;
    let mut app = app();
    let root = fixture_root("garden");
    project_page(&mut app, &root);
    let mut agent = recovery::paused_receiver();
    agent.project = Some(ProjectRef::directory(&root));
    agent.spec.name = "a-very-long-name-which-should-never-push-the-action-out".into();
    let id = agent.id.to_string();
    app.agents.push(agent);
    for dark in [false, true] {
        app.shell.catalog.dark = dark;
        for (width, size, inspector, table) in [
            (1440., 14., false, true),
            (1400., 14., true, false),
            (760., 18., false, false),
        ] {
            app.shell.width = width;
            app.settings.text_size = size;
            app.panes.window_width(width / app.scale_factor());
            app.shell.selected = inspector.then(|| id.clone());
            let mut window = window(&app);
            let bounds = window.bounds(&app, &format!("session-{id}")).unwrap();
            let flap = window
                .bounds(&app, &format!("session-standing-{id}"))
                .unwrap();
            let fix = window
                .bounds(&app, &format!("row-review-delivery-{id}"))
                .unwrap();
            assert!(
                flap.width >= 160. && fix.width > 80.,
                "{width} {flap:?} {fix:?}"
            );
            for child in [flap, fix] {
                assert!(
                    child.x >= bounds.x
                        && child.x + child.width <= bounds.x + bounds.width + 1.
                        && child.y >= bounds.y
                        && child.y + child.height <= bounds.y + bounds.height + 1.,
                    "{width} {child:?} in {bounds:?}"
                );
            }
            let view = seen(app.view());
            assert_eq!(view.texts.iter().any(|s| s == "MESSAGES"), table);
            assert!(
                view.control(&format!("session-{id}"))
                    .unwrap()
                    .1
                    .contains("Not receiving messages")
            );
            assert!(view.texts.iter().any(|s| s == "Not receiving messages"));
            if table {
                // The nested button must open review, not merely select
                // the enclosing row or interact with its retained offer.
                app.shell.review_delivery = false;
                window.tap(&mut app, centre(fix));
                assert_eq!(app.shell.selected.as_deref(), Some(id.as_str()));
                assert!(app.shell.review_delivery);
            }
        }
    }
}

/// Compare arrival and delivery on identical renderer, buffer and clock settings.
fn measure_frames(mut app: App, what: &str, mut prepare: impl FnMut(&mut App, u64)) {
    use super::style::Colors;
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
        let mut opening = Instant::now();
        for frame in 0..128 {
            let phase = frame % 8;
            prepare(&mut app, phase);
            let start = Instant::now();
            let mut ui =
                iced_runtime::UserInterface::build(app.view(), bounds.size(), cache, &mut renderer);
            // Feed exactly one map step per frame. A cold font cache can
            // take a whole journey to draw. Do not also advance by that
            // wall time when synthesising the next redraw.
            if phase == 0 {
                opening = start;
            }
            let now = opening + Duration::from_millis(200 * phase);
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
            "200 {what}, 2x, fresh={fresh}, n={} median {:.3} ms p95 {:.3} ms",
            times.len(),
            times[times.len() / 2],
            times[times.len() * 95 / 100]
        );
    }
}
