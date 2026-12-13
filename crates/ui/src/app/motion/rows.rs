//! Transient paint history, keyed by identity instead of a widget's
//! position. A view rebuild (including an accessibility collection) must
//! neither restart a journey nor advance a frame.
use super::super::{App, Message, Screen, activity_meter::FRAME, shell::BoardLayout};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

pub(in crate::app) fn step(now: Instant) -> (u64, Instant) {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let elapsed = now.saturating_duration_since(*START.get_or_init(|| now));
    let remainder = Duration::from_nanos((elapsed.as_nanos() % FRAME.as_nanos()) as u64);
    (
        (elapsed.as_nanos() / FRAME.as_nanos()) as u64,
        now + (FRAME - remainder),
    )
}

impl App {
    pub(in crate::app) fn moves(&self) -> bool {
        self.shell.motion_allowed
            && !self.shell.unfocused
            && !self.shell.launch
            && !self.shell.palette.open
    }
}

#[derive(PartialEq)]
struct Scope {
    screen: Screen,
    project: Option<String>,
    board: Option<String>,
}

#[derive(Default)]
pub(in crate::app) struct Rows {
    scope: RefCell<Option<Scope>>,
    rows: RefCell<HashMap<String, Rc<RefCell<Row>>>>,
    generation: Cell<u64>,
    opening: Cell<bool>,
    arrived: Cell<bool>,
    notify: Rc<Cell<bool>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct Target {
    pub word: String,
    pub label: String,
    pub standing: Option<agentdocker_core::standing::Standing>,
    pub station: Option<(String, usize)>,
}

struct Row {
    seen: u64,
    visible: bool,
    settled: Target,
    target: Target,
    flip: Option<u64>,
    journey: Option<(u64, f32)>,
    alarm: Option<u64>,
    position: f32,
}

impl Rows {
    pub(in crate::app) fn begin(&self, app: &App) {
        let map = app.screen == Screen::Board && app.shell.board_layout == BoardLayout::Lanes;
        let scope = Scope {
            screen: app.screen,
            project: app.selected_project_root(),
            board: (app.screen == Screen::Board)
                .then(|| app.board_on_view().map(|b| b.slug))
                .flatten(),
        };
        let mut current = self.scope.borrow_mut();
        if current.as_ref() != Some(&scope) {
            self.rows.borrow_mut().clear();
            *current = Some(scope);
            self.arrived.set(false);
        }
        let previous = self.generation.get();
        self.rows
            .borrow_mut()
            .retain(|_, row| row.borrow().seen == previous);
        self.generation.set(previous.wrapping_add(1));
        self.opening
            .set((map || app.screen == Screen::Journal) && !self.arrived.get());
    }

    pub(in crate::app) fn published(&self) {
        self.notify.set(false);
    }

    /// A single silent journey for the whole History line. Forgetting it
    /// on a refresh leaves the scope's opening spent.
    pub(in crate::app) fn history(&self, animate: bool) -> Player {
        self.player(
            "history".into(),
            Target {
                word: String::new(),
                label: String::new(),
                standing: None,
                station: Some(("history".into(), 0)),
            },
            animate,
            false,
        )
    }

    pub(in crate::app) fn journal_refreshed(&self) {
        self.rows.borrow_mut().remove("history");
    }

    /// A receipt moves only on forward evidence. Losing evidence snaps
    /// back, and closing or reopening a line has no journey at all. A
    /// constant empty word means no flap, alarm or speech on this row.
    pub(in crate::app) fn delivery(
        &self,
        key: String,
        station: Option<usize>,
        animate: bool,
    ) -> Player {
        let forward = self
            .rows
            .borrow()
            .get(&key)
            .is_none_or(|r| r.borrow().target.station.as_ref().map(|(_, i)| *i) <= station);
        self.player(
            key,
            Target {
                word: String::new(),
                label: String::new(),
                standing: None,
                station: station.map(|i| (i.to_string(), i)),
            },
            animate && forward,
            false,
        )
    }

    pub(in crate::app) fn player(
        &self,
        key: String,
        target: Target,
        animate: bool,
        ahead: bool,
    ) -> Player {
        self.at(key, target, animate, ahead, step(Instant::now()).0)
    }

    pub(in crate::app) fn at(
        &self,
        key: String,
        target: Target,
        animate: bool,
        ahead: bool,
        tick: u64,
    ) -> Player {
        let generation = self.generation.get();
        let destination = target.position();
        let row = self
            .rows
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| {
                let arrive = animate
                    && self.opening.get()
                    && target.station.is_some()
                    && target.word != "CANCELLED";
                self.arrived.set(true);
                Rc::new(RefCell::new(Row {
                    seen: generation,
                    visible: false,
                    settled: target.clone(),
                    target: target.clone(),
                    flip: None,
                    journey: arrive.then_some((tick, 0.)),
                    alarm: None,
                    position: if arrive { 0. } else { destination },
                }))
            })
            .clone();
        {
            let mut r = row.borrow_mut();
            let moving = animate && r.visible && generation.wrapping_sub(r.seen) <= 1;
            if !animate || generation.wrapping_sub(r.seen) > 1 {
                r.journey = None;
                r.alarm = None;
                r.flip = None;
                r.position = destination;
            }
            if r.target.station != target.station || target.word == "CANCELLED" {
                let changed =
                    matches!((&r.target.station,&target.station),(Some((a,_)),Some((b,_))) if a!=b);
                r.journey = (moving
                    && changed
                    && target.word != "CANCELLED"
                    && r.target.word != "CANCELLED")
                    .then_some((tick, r.position));
                if r.journey.is_none() {
                    r.position = destination;
                }
            }
            if r.target.word != target.word {
                r.flip = (moving && r.settled.word != target.word).then_some(tick);
                r.alarm = (moving && target.word == "CHANGES").then_some(tick);
            }
            if r.flip.is_none() {
                r.settled = target.clone();
            }
            r.target = target;
            r.seen = generation;
        }
        Player {
            row,
            generation,
            notify: self.notify.clone(),
            ahead: animate && ahead,
            tick,
        }
    }
}

impl Target {
    fn position(&self) -> f32 {
        self.station.as_ref().map_or(0.5, |(_, i)| *i as f32 + 0.5)
    }
}

pub(in crate::app) struct Player {
    row: Rc<RefCell<Row>>,
    generation: u64,
    notify: Rc<Cell<bool>>,
    ahead: bool,
    tick: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Ink {
    Normal,
    Alarm,
    Cancelled,
}

pub(in crate::app) struct Tile {
    pub letter: char,
    pub turning: bool,
    pub ink: Ink,
}

impl Player {
    pub(in crate::app) fn settled(&self) -> Target {
        self.row.borrow().settled.clone()
    }
    pub(in crate::app) fn position(&self) -> f32 {
        self.row.borrow().position
    }
    pub(in crate::app) fn ahead(&self) -> Option<f32> {
        self.ahead.then_some((self.tick % 4) as f32 * 4.)
    }
    pub(in crate::app) fn red(&self) -> bool {
        let r = self.row.borrow();
        r.target.word == "CHANGES" && !r.alarm.is_some_and(|t| self.tick.saturating_sub(t) == 1)
    }
    /// Edge-on, the middle of a hinged tile closes to the rule.
    pub(in crate::app) fn tile(&self, i: usize) -> Tile {
        let r = self.row.borrow();
        let phase = r.flip.map_or(10, |t| self.tick.saturating_sub(t));
        let boundary = (i / 2) as u64;
        let old = r.settled.word.as_str();
        let new = r.target.word.as_str();
        let word = if phase < boundary { old } else { new };
        let turning = phase == boundary && old.as_bytes().get(i) != new.as_bytes().get(i);
        Tile {
            letter: if turning {
                ' '
            } else {
                word.as_bytes().get(i).copied().map_or(' ', char::from)
            },
            turning,
            ink: match word {
                "BLOCKED" | "CHANGES" | "OVERDUE" | "FAILED" => Ink::Alarm,
                "CANCELLED" => Ink::Cancelled,
                _ => Ink::Normal,
            },
        }
    }

    pub(in crate::app) fn advance(&mut self, tick: u64, visible: bool) -> (bool, bool) {
        let mut r = self.row.borrow_mut();
        if r.seen != self.generation {
            return (false, false);
        }
        self.tick = tick;
        r.visible = visible;
        if let Some((start, from)) = r.journey {
            let t = if visible {
                (tick.saturating_sub(start) as f32 / 7.).min(1.)
            } else {
                1.
            };
            r.position = from + (r.target.position() - from) * (1. - (1. - t).powi(3));
            if t >= 1. {
                r.journey = None;
            }
        }
        if !visible || r.alarm.is_some_and(|t| tick.saturating_sub(t) >= 2) {
            r.alarm = None;
        }
        let settle = r
            .flip
            .is_some_and(|t| !visible || tick.saturating_sub(t) >= 5);
        if settle {
            r.flip = None;
            r.settled = r.target.clone();
        }
        (
            visible && (self.ahead || r.flip.is_some() || r.journey.is_some() || r.alarm.is_some()),
            settle && !self.notify.replace(true),
        )
    }

    pub(in crate::app) fn update(
        &mut self,
        now: Instant,
        visible: bool,
        shell: &mut iced::advanced::Shell<'_, Message>,
    ) {
        let (tick, next) = step(now);
        let (more, settled) = self.advance(tick, visible);
        if more {
            shell.request_redraw_at(next);
        }
        if settled {
            shell.publish(Message::WordsSettled);
        }
    }
}

#[cfg(test)]
impl Rows {
    pub(in crate::app) fn sample_arrival(target: Target) -> Player {
        let rows = Rows::default();
        rows.opening.set(true);
        rows.at("row".into(), target, true, false, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(word: &str, slug: &str, index: usize) -> Target {
        Target {
            word: word.into(),
            label: format!("{word} in {slug}"),
            standing: None,
            station: Some((slug.into(), index)),
        }
    }

    #[test]
    fn tile_ink_stays_with_the_visible_word_through_a_flip() {
        let rows = Rows::default();
        let show = |word, tick| rows.at("row".into(), target(word, "review", 2), true, false, tick);
        show("ROUND 2", 0).advance(0, true);
        let mut player = show("CHANGES", 1);
        player.advance(2, true);
        let first = player.tile(0);
        let last = player.tile(6);
        assert_eq!((first.letter, first.ink), ('C', Ink::Alarm));
        assert_eq!((last.letter, last.ink), ('2', Ink::Normal));
        assert!(player.tile(2).turning);
        player.advance(6, true);
        let last = player.tile(6);
        assert_eq!((last.letter, last.ink), ('S', Ink::Alarm));
    }

    #[test]
    fn interrupted_journeys_use_the_current_position_and_only_the_last_word_settles() {
        let rows = Rows::default();
        let show = |w: &str, s: &str, i, t| {
            rows.generation.set(rows.generation.get() + 1);
            rows.at("row".into(), target(w, s, i), true, false, t)
        };
        rows.opening.set(true);
        let mut a = show("WORKING", "work", 1, 0);
        rows.opening.set(false);
        assert_eq!(a.position(), 0.);
        assert_eq!(a.advance(7, true), (false, false));
        assert_eq!(a.position(), 1.5);
        let mut b = show("ROUND 123", "review", 2, 8);
        assert!(b.tile(0).turning);
        assert_eq!(b.tile(4).letter, 'I');
        assert_eq!(b.advance(10, true), (true, false));
        let pos = b.position();
        assert!(pos > 1.5 && pos < 2.5);
        let mut c = show("CHANGES", "work", 1, 11);
        assert_eq!(c.position(), pos);
        assert!(c.red());
        assert_eq!(b.advance(18, true), (false, false));
        assert_eq!(c.settled().word, "WORKING");
        assert_eq!(c.advance(12, true), (true, false));
        assert!(!c.red());
        let mut same = show("CHANGES", "work", 1, 13);
        assert!(same.red());
        assert_eq!(same.advance(16, true), (true, true));
        assert_eq!(same.settled().word, "CHANGES");
        assert_eq!(same.advance(18, true), (false, false));
        assert_eq!(same.position(), 1.5);
        rows.published();
        let mut reorder = show("CHANGES", "work", 3, 19);
        assert_eq!(reorder.advance(19, true), (false, false));
        assert_eq!(reorder.position(), 3.5);
        let mut hidden = show("DONE", "done", 4, 20);
        assert_eq!(hidden.advance(20, false), (false, true));
        assert_eq!(hidden.settled().word, "DONE");
        assert_eq!(hidden.advance(21, true), (false, false));
    }

    #[test]
    fn ahead_shares_the_step_and_stops_when_hidden_or_reduced() {
        let rows = Rows::default();
        let make = |animate| rows.at("row".into(), target("WORKING", "work", 1), animate, true, 0);
        let mut active = make(true);
        assert_eq!(active.advance(1, true), (true, false));
        assert_eq!(active.ahead(), Some(4.));
        assert_eq!(active.advance(2, false), (false, false));
        let mut reduced = make(false);
        assert_eq!(reduced.advance(3, true), (false, false));
        assert_eq!(reduced.ahead(), None);
        let now = Instant::now();
        let current = step(now).0;
        assert_eq!(step(now + FRAME).0, current + 1);
    }
}
