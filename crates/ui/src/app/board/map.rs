//! The lane view. The header, rows and drop targets share one horizontal
//! scroll. Actual membership governs moves, even when the train is held
//! at a station in another lane.
use super::*;
use crate::app::view::{heading, quiet_scroll};
use agentdocker_core::{
    Board as Workflow,
    timing::{OpenBlocker, Prerequisites},
};
use iced::{
    Color, Length,
    widget::{column, scrollable},
};

mod track;
pub(super) use track::Track;
#[cfg(test)]
pub(in crate::app) use track::sample_track;
pub(in crate::app) use track::{DeliveryTrack, Flap};

const RESERVE: f32 = 108.;
const STATE: f32 = 164.;
pub(super) const SINCE: f32 = 80.;
const GAP: f32 = 12.;

#[derive(Clone, Copy)]
pub(super) struct Grid {
    stations: usize,
    pitch: f32,
    pub(super) title: f32,
    reserve: f32,
    tail: f32,
    pub(super) viewport: f32,
}

impl Grid {
    pub(super) fn new(board: &Workflow, viewport: f32) -> Self {
        let stations = board
            .lanes
            .iter()
            .filter(|l| l.category.is_station())
            .count();
        let reserve = (board.lanes.len() - stations) as f32 * RESERVE;
        let viewport = viewport.max(1.);
        let space = viewport - STATE - SINCE - GAP - reserve;
        // Give the track its minimum pitch before growing the title.
        // Do not force a scroll when all the columns already fit.
        let title = (space * 0.40).min(space - stations as f32 * 86.).max(238.);
        let pitch = ((space - title) / stations.max(1) as f32).max(86.);
        Self {
            stations,
            pitch,
            title,
            reserve,
            tail: 0.,
            viewport,
        }
    }

    fn track(self) -> f32 {
        self.stations as f32 * self.pitch
    }
    pub(super) fn width(self) -> f32 {
        self.title + self.track() + self.reserve + self.tail + GAP + STATE + SINCE
    }
    fn center(self, station: usize) -> f32 {
        (station as f32 + 0.5) * self.pitch
    }
}

/// FNV-1a over the stable id. A title, lane or holder change never
/// changes the route, and neither does reopening a card.
pub(in crate::app) fn route(id: &TaskId) -> usize {
    let hash = id.as_str().bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    (hash % 6) as usize
}

/// A live hold takes its colour from the same route as the map. A key
/// without an id has no route.
pub(in crate::app) fn held_pill(id: &TaskId, key: String, c: Colors) -> Element<'static, Message> {
    let (fill, ink) = if id.as_str().is_empty() {
        (c.raised, c.text)
    } else {
        Colors::route(c.dark, route(id))
    };
    pill(key, Some(fill), ink)
}

fn pill(key: String, fill: Option<Color>, ink: Color) -> Element<'static, Message> {
    container(
        text(key)
            .size(13)
            .font(style::HEADING)
            .color(ink)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
    )
    .padding([4, 9])
    .style(move |_| container::Style {
        background: fill.map(Into::into),
        border: iced::Border::default()
            .rounded(30)
            .color(style::LISTENING)
            .width(if fill.is_none() { 2. } else { 0. }),
        ..Default::default()
    })
    .into()
}

fn station(board: &Workflow, task: &Task, times: Option<&CardTimes>) -> usize {
    let slug = if task.column.is_station() {
        Some(board.lane_of(task).slug.as_str())
    } else {
        times.and_then(|t| t.prior_lane.as_deref())
    };
    board
        .lanes
        .iter()
        .filter(|l| l.category.is_station())
        .position(|l| Some(l.slug.as_str()) == slug)
        .unwrap_or(0)
}

fn blocker(task: &Task, times: Option<&CardTimes>, loaded: &[Task]) -> Option<OpenBlocker> {
    if task.column.terminal() || task.blocked_by.is_empty() {
        return None;
    }
    if let Some(facts) = times.and_then(|t| t.prerequisites.as_ref()) {
        return facts.first_open.clone();
    }
    Prerequisites::of(task, |id| {
        loaded
            .iter()
            .find(|t| &t.id == id && t.project == task.project && t.open())
            .map(Task::handle)
    })
    .first_open
}

pub(super) struct Route {
    pub(super) station: usize,
    pub(super) word: String,
    pub(super) waiting: bool,
    pub(super) blocker: Option<OpenBlocker>,
    fill: Color,
    ink: Color,
}

impl Route {
    pub(super) fn new(
        task: &Task,
        board: &Workflow,
        times: Option<&CardTimes>,
        loaded: &[Task],
        held: bool,
        c: Colors,
    ) -> Self {
        let blocker = blocker(task, times, loaded);
        let waiting = !task.column.terminal()
            && (blocker.is_some() || !task.external_blocker.trim().is_empty());
        let word = agentdocker_core::card_state::word(
            task,
            board,
            times,
            waiting,
            held,
            chrono::Local::now().date_naive(),
        );
        let (fill, ink) = if task.column.terminal() {
            (c.done, if c.dark { style::INK } else { Color::WHITE })
        } else {
            Colors::route(c.dark, route(&task.id))
        };
        Self {
            station: station(board, task, times),
            word,
            waiting,
            blocker,
            fill,
            ink,
        }
    }

    pub(super) fn title(&self, task: &Task, grid: Grid, c: Colors) -> Element<'static, Message> {
        use iced::widget::{rich_text, span};
        let closed = task.column == Column::Cancelled;
        let pill = pill(
            task.handle(),
            (!closed).then_some(self.fill),
            if closed { c.muted } else { self.ink },
        );
        let title = first_line(&task.title, 120);
        let label: Element<'_, Message> = if closed {
            rich_text![
                span::<(), iced::Font>(title)
                    .strikethrough(true)
                    .color(c.muted)
            ]
            .size(15)
            .font(style::UI)
            .wrapping(iced::widget::text::Wrapping::None)
            .into()
        } else {
            text(title)
                .size(15)
                .font(style::UI)
                .wrapping(iced::widget::text::Wrapping::None)
                .into()
        };
        let mut head = row![pill].spacing(8).align_y(Center);
        if task.priority == Priority::High {
            head = head.push(tip(icon(Icon::Alert, c.text, 14.), "High priority", c));
        }
        container(head.push(container(label).width(Fill).clip(true)))
            .padding(iced::padding::right(10))
            .width(grid.title)
            .clip(true)
            .into()
    }
}

impl App {
    fn fold_open(&self, board: &Workflow, lane: &Lane) -> bool {
        self.shell
            .board_folds
            .get(&(board.project.clone(), board.slug.clone(), lane.slug.clone()))
            .copied()
            .unwrap_or_else(|| !self.shell.board_query.trim().is_empty())
    }

    pub(in crate::app) fn set_board_fold(&mut self, slug: String, open: bool) {
        let Some(board) = self.board_on_view() else {
            return;
        };
        if self.shell.dragging.is_some()
            || !board.lane(&slug).is_some_and(|l| l.category.terminal())
        {
            return;
        }
        if !open
            && self.task_open.as_ref().is_some_and(|id| {
                self.tasks.value().is_some_and(|b| {
                    b.cards
                        .iter()
                        .any(|t| t.id == *id && board.lane_of(t).slug == slug)
                })
            })
        {
            self.close_card();
        }
        self.shell
            .board_folds
            .insert((board.project, board.slug, slug), open);
    }

    /// A refresh can move the open card into a fold below the viewport.
    /// An unchanged lane leaves the reader's scroll in the editor alone.
    pub(in crate::app) fn open_map_lane(&self) -> Option<(Column, Option<String>)> {
        let id = self.task_open.as_ref()?;
        let task = self.tasks.value()?.cards.iter().find(|t| t.id == *id)?;
        Some((task.column, task.lane.clone()))
    }

    /// Table spans the project. Return to the card's own board and
    /// bring its key into view, even when a horizontal scroll was left
    /// at the far end of the track.
    pub(in crate::app) fn reveal_map_card(&mut self) -> iced::Task<Message> {
        if self.screen == Screen::Board
            && self.shell.board_layout == crate::app::shell::BoardLayout::Lanes
            && let Some(id) = &self.task_open
            && let Some(loaded) = self.tasks.value()
            && self.selected_project_root().as_deref() == Some(&loaded.project)
            && let Some(task) = loaded.cards.iter().find(|t| &t.id == id)
        {
            self.shell.board_choice.insert(
                loaded.project.clone(),
                task.board.clone().unwrap_or_else(|| board::MAIN.to_owned()),
            );
            return crate::controls::reveal(format!("map-key-{id}"));
        }
        iced::Task::none()
    }

    pub(super) fn map_heading(&self, c: Colors) -> Element<'_, Message> {
        let mut title = row![heading("Board", 44)].spacing(14).align_y(Center);
        for agent in self.chat_agents() {
            let name = self.name_of(agent.id.as_str());
            let standing = self.standing(agent);
            title = title.push(said(
                format!("map-agent-{}", agent.id),
                format!("{name} · {}", standing.label()),
                self.metered_name(agent, standing, text(name).size(15), Length::Shrink, c),
            ));
        }
        title.wrap().vertical_spacing(4).into()
    }

    pub(super) fn board_map<'a>(
        &'a self,
        board: &Workflow,
        cards: &[&'a Task],
        times: &BTreeMap<&TaskId, &CardTimes>,
        c: Colors,
    ) -> Element<'a, Message> {
        // The vertical workspace scrollbar takes ten points and twelve
        // of spacing when the board is taller than the window.
        let mut grid = Grid::new(board, self.panes.workspace_width() - 22.);
        // Each pitch must clear the following station ring. Reserve the
        // same room after the terminus, before the drop targets.
        let loaded = self.tasks.value().map_or(&[][..], |b| b.cards.as_slice());
        for card in cards.iter().filter(|t| self.shown(t, board)) {
            if let Some(key) = blocker(card, times.get(&card.id).copied(), loaded) {
                let end = 46. + track::key_width(&key);
                if station(board, card, times.get(&card.id).copied()) + 1 == grid.stations {
                    grid.tail = grid.tail.max(end + 4. - grid.pitch / 2.);
                } else {
                    grid.pitch = grid.pitch.max(end + 12.);
                }
            }
        }
        let mut header = row![Space::new().width(grid.title)].align_y(iced::Bottom);
        for station in [true, false] {
            if !station {
                header = header.push(Space::new().width(grid.tail));
            }
            for lane in board
                .lanes
                .iter()
                .filter(|l| l.category.is_station() == station)
            {
                let count = cards
                    .iter()
                    .filter(|t| board.lane_of(t).slug == lane.slug)
                    .count();
                header = header.push(self.lane_header(
                    board,
                    lane,
                    count,
                    if station { grid.pitch } else { RESERVE },
                    c,
                ));
            }
        }
        header = header
            .push(Space::new().width(GAP))
            .push(heading("STATE", 13).width(STATE))
            .push(heading("SINCE", 13).width(SINCE).align_x(iced::Right));
        let rule =
            || container(Space::new().height(1).width(grid.width())).style(move |_| c.rule());
        let mut rows = column![
            header,
            container(Space::new().width(grid.width()).height(3))
                .style(move |_| container::Style::default().background(c.text))
        ];
        let shown: Vec<_> = cards
            .iter()
            .copied()
            .filter(|task| self.shown(task, board))
            .collect();
        // Legacy cards can lack a matching terminal lane. Keep them
        // visible at the fallback station instead of losing the row.
        let folded_lane = |task: &Task| {
            let lane = board.lane_of(task);
            (task.column.terminal() && lane.category == task.column).then_some(&lane.slug)
        };
        let mut active: Vec<_> = shown
            .iter()
            .copied()
            .filter(|t| folded_lane(t).is_none())
            .collect();
        active.sort_by(|a, b| {
            let key = |t: &Task| {
                (
                    station(board, t, times.get(&t.id).copied()),
                    t.column == Column::Blocked,
                )
            };
            key(a).cmp(&key(b)).then_with(|| board::order(a, b))
        });
        for task in active {
            rows = rows
                .push(self.card(task, board, grid, times.get(&task.id).copied(), c))
                .push(rule());
        }
        for lane in board.lanes.iter().filter(|l| l.category.terminal()) {
            let mut folded: Vec<_> = shown
                .iter()
                .copied()
                .filter(|t| folded_lane(t) == Some(&lane.slug))
                .collect();
            folded.sort_by(|a, b| board::order(a, b));
            let has = |id: &Option<TaskId>| folded.iter().any(|t| Some(&t.id) == id.as_ref());
            let expanded =
                self.fold_open(board, lane) || has(&self.task_open) || has(&self.shell.dragging);
            let label = format!("{} {}", lane.name, folded.len());
            let fold = custom_sized(
                format!("lane-fold-{}", lane.slug),
                format!("{} {label}", if expanded { "Collapse" } else { "Expand" }),
                row![
                    text(if expanded { "▾" } else { "▸" }).size(16),
                    heading(label, 14),
                    Space::new().width(Fill)
                ]
                .align_y(Center)
                .spacing(10),
                Some(Message::BoardFold(lane.slug.clone(), !expanded)),
                false,
                Kind::Quiet,
                [10, 6],
                grid.width().into(),
            );
            rows = rows.push(self.lane_drop(lane, fold, c)).push(rule());
            if expanded {
                for task in folded {
                    rows = rows
                        .push(self.card(task, board, grid, times.get(&task.id).copied(), c))
                        .push(rule());
                }
            }
        }
        let content = mouse_area(rows)
            .on_release(Message::DragDrop)
            .on_exit(Message::DragCancel);
        scrollable(content)
            .width(Fill)
            .id("board-map")
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default(),
            ))
            .style(move |theme, status| quiet_scroll(theme, status, c))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{ProjectId, timing::card_times};

    fn agents() -> Workflow {
        Workflow::from_template(
            ProjectId::from("p"),
            "ops",
            "Ops",
            "agents",
            "OP",
            Utc::now(),
        )
        .unwrap()
    }

    fn card(column: Column) -> Task {
        Task::new(
            ProjectId::from("p"),
            "A card",
            "",
            Some(column),
            "user",
            vec![],
            Utc::now(),
        )
        .unwrap()
    }

    #[test]
    fn station_geometry_follows_real_lanes_not_categories_or_exceptions() {
        let mut board = agents();
        let grid = Grid::new(&board, 1200.);
        assert_eq!((grid.stations, grid.reserve), (7, 2. * RESERVE));
        assert_eq!(Grid::new(&board, 1340.).width(), 1340.);
        let mut task = card(Column::Review);
        task.lane = Some("uat".into());
        assert_eq!(station(&board, &task, None), 5);
        board.lanes.swap(4, 5);
        board.lanes.rotate_right(2);
        assert_eq!(station(&board, &task, None), 4);
        assert_eq!(Grid::new(&board, 1200.).track(), grid.track());
        task.column = Column::Blocked;
        task.lane = Some("blocked".into());
        let mut times = card_times(&task, &[], true, Utc::now());
        times.prior_lane = Some("uat".into());
        assert_eq!(station(&board, &task, Some(&times)), 4);
        times.prior_lane = Some("removed".into());
        assert_eq!(station(&board, &task, Some(&times)), 0);
        board
            .lanes
            .retain(|l| matches!(l.slug.as_str(), "approved" | "in_progress" | "uat" | "done"));
        let grid = Grid::new(&board, 1060.);
        assert_eq!((grid.stations, grid.reserve), (4, 0.));
        for (i, at) in [0.125, 0.375, 0.625, 0.875].iter().enumerate() {
            assert!((grid.center(i) / grid.track() - at).abs() < 0.0001);
        }
    }

    #[test]
    fn stable_routes_reopen_in_the_same_colour() {
        let board = agents();
        for (id, index) in [
            ("000000000000", 1),
            ("111111111111", 5),
            ("babecafefeed", 4),
        ] {
            let mut task = card(Column::Ready);
            task.id = TaskId::from(id.to_owned());
            for dark in [false, true] {
                let colors = Colors::new(dark);
                for column in [
                    Column::Ready,
                    Column::Blocked,
                    Column::Done,
                    Column::InProgress,
                ] {
                    task.column = column;
                    let route = Route::new(&task, &board, None, &[], false, colors);
                    assert_eq!(
                        route.fill,
                        if column == Column::Done {
                            colors.done
                        } else {
                            Colors::route(dark, index).0
                        }
                    );
                    assert_ne!(route.fill, colors.red);
                }
            }
        }
    }

    #[test]
    fn ordinary_waits_and_blocks_have_different_words_and_alarms() {
        let board = agents();
        let colors = Colors::new(false);
        let mut task = card(Column::InProgress);
        assert_eq!(
            Route::new(&task, &board, None, &[], false, colors).word,
            "UNHELD"
        );
        task.assignee = Some("worker".into());
        assert_eq!(
            Route::new(&task, &board, None, &[], true, colors).word,
            "WORKING"
        );
        let other = card(Column::Ready);
        task.blocked_by.push(other.id.clone());
        let known = std::slice::from_ref(&other);
        let mut times = card_times(&task, &[], true, Utc::now());
        let row = Route::new(&task, &board, None, known, true, colors);
        assert_eq!(row.word, "WAITING");
        assert_eq!(row.blocker.unwrap().id, other.id);
        task.due = chrono::Local::now().date_naive().pred_opt();
        let alarm = Route::new(&task, &board, None, known, false, colors);
        assert_eq!(alarm.word, "OVERDUE");
        assert!(alarm.waiting && alarm.blocker.is_some());
        times.work = Some(agentdocker_core::card_state::Work {
            changes: true,
            ..Default::default()
        });
        let alarm = Route::new(&task, &board, Some(&times), known, false, colors);
        assert_eq!(alarm.word, "CHANGES");
        assert!(alarm.waiting && alarm.blocker.is_some());
        task.due = None;
        times.work = None;
        // A newer summary supersedes an older loaded page.
        times.prerequisites = Some(Prerequisites::default());
        assert_eq!(
            Route::new(&task, &board, Some(&times), known, true, colors).word,
            "WORKING"
        );
        task.external_blocker = "Supplier".into();
        let row = Route::new(&task, &board, Some(&times), known, true, colors);
        assert_eq!(row.word, "WAITING");
        assert_eq!(row.blocker, None);
        for (column, word) in [
            (Column::Blocked, "BLOCKED"),
            (Column::Cancelled, "CANCELLED"),
            (Column::Done, "DONE"),
        ] {
            task.column = column;
            assert_eq!(
                Route::new(&task, &board, Some(&times), known, true, colors).word,
                word
            );
        }
    }
}
