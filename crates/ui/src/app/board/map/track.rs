//! One non-interactive drawing per row. The enclosing card owns the
//! accessible words and the press, including during a drag.
use super::*;
use crate::app::motion::{Ink, Player};
use iced::{
    Border, Rectangle, Size,
    advanced::{
        Layout, Renderer as _, Widget, layout, mouse, renderer,
        text::{self, Renderer as _},
        widget::Tree,
    },
};
use iced::{
    Event,
    advanced::{Clipboard, Shell},
    window,
};

pub(in crate::app::board) struct Track {
    pub grid: Grid,
    pub route: Route,
    pub initial: String,
    pub colors: Colors,
    pub dense: bool,
    pub player: Player,
}

fn bounds(x: f32, y: f32, w: f32, h: f32) -> Rectangle {
    Rectangle {
        x,
        y,
        width: w,
        height: h,
    }
}

struct Paint<'a>(&'a mut iced::Renderer);

impl Paint<'_> {
    fn shape(&mut self, bounds: Rectangle, radius: f32, fill: Color, edge: Color, width: f32) {
        self.0.fill_quad(
            renderer::Quad {
                bounds,
                border: Border {
                    radius: radius.into(),
                    color: edge,
                    width,
                },
                ..Default::default()
            },
            fill,
        );
    }

    fn fill(&mut self, bounds: Rectangle, fill: Color) {
        self.shape(bounds, 0., fill, fill, 0.);
    }

    fn label(&mut self, bounds: Rectangle, value: &str, font: iced::Font, size: f32, color: Color) {
        self.0.fill_text(
            text::Text {
                content: value.to_owned(),
                bounds: bounds.size(),
                font,
                size: size.into(),
                line_height: text::LineHeight::Absolute(size.into()),
                align_x: text::Alignment::Center,
                align_y: iced::alignment::Vertical::Center,
                shaping: if value.is_ascii() {
                    text::Shaping::Basic
                } else {
                    text::Shaping::Advanced
                },
                wrapping: text::Wrapping::None,
            },
            bounds.center(),
            color,
            bounds,
        );
    }
}

pub(super) fn key_width(card: &OpenBlocker) -> f32 {
    let suffix = card.additional.checked_ilog10().map_or(0, |n| n + 3);
    (card.handle.chars().count() + suffix as usize) as f32 * 8. + 18.
}

impl Track {
    pub(in crate::app::board) fn height(&self) -> f32 {
        if self.dense { 32. } else { 44. }
    }
    fn draw_track(&self, p: &mut Paint<'_>, area: Rectangle) {
        let c = self.colors;
        let (black, _) = c.header();
        let y = area.center_y();
        let x = area.x + self.player.position() * self.grid.pitch;
        let width = self.grid.track();
        let cancelled = self.route.word == "CANCELLED";
        p.fill(bounds(area.x, y - 3., width, 6.), c.line);
        if cancelled {
            p.fill(bounds(area.x, y - 4., x - area.x, 8.), c.ground);
            let mut start = area.x;
            while start < x {
                p.fill(bounds(start, y - 4., (x - start).min(10.), 8.), c.done);
                start += 18.;
            }
        } else {
            p.fill(bounds(area.x, y - 4., x - area.x, 8.), self.route.fill);
        }
        // tiny-skia compares quads by index within a layer. Dropping a
        // dash at the edge would invalidate every row below this one.
        // Give each cell one quad, clipped to the untravelled line.
        let end = area.x + width;
        let ahead = self.player.ahead();
        let mut cell = area.x;
        while cell < end {
            let at = cell + ahead.unwrap_or_default();
            let start = at.max(x).min(end);
            let length = if ahead.is_some() {
                ((at + 8.).min(end) - start).max(0.)
            } else {
                0.
            };
            p.fill(
                bounds(if length > 0. { start } else { cell }, y - 3., length, 6.),
                self.route.fill,
            );
            cell += 16.;
        }
        for i in 0..self.grid.stations {
            let at = area.x + self.grid.center(i);
            p.shape(bounds(at - 8., y - 8., 16., 16.), 8., c.card, c.text, 4.);
        }
        if cancelled {
            let end = bounds(x - 13., y - 13., 26., 26.);
            p.shape(end, 13., c.ground, c.muted, 3.);
            p.label(end, "×", style::HEADING, 20., c.muted);
            return;
        }
        let train = bounds(x.max(area.x + 19.) - 19., y - 12., 38., 24.);
        let (fill, ink) = if self.player.red() {
            (c.red, if c.dark { style::INK } else { Color::WHITE })
        } else {
            (self.route.fill, self.route.ink)
        };
        p.shape(train, 7., fill, if c.dark { c.ground } else { c.text }, 3.);
        p.label(train, &self.initial, style::HEADING, 12., ink);
        if self.route.waiting || self.route.word == "BLOCKED" {
            let signal = area.x + self.grid.center(self.route.station) + 32.;
            p.shape(
                bounds(signal - 10., y - 10., 20., 20.),
                10.,
                black,
                c.line,
                if c.dark { 1. } else { 0. },
            );
            let lamp = if self.route.word != "BLOCKED" {
                style::LAMPS[1]
            } else {
                style::LAMPS[0]
            };
            p.shape(bounds(signal - 5., y - 5., 10., 10.), 5., lamp, lamp, 0.);
            if let Some(card) = &self.route.blocker {
                let w = key_width(card);
                let mut handle = card.handle.clone();
                if card.additional > 0 {
                    handle.push_str(&format!(" +{}", card.additional));
                }
                let pill = bounds(signal + 14., y - 11., w, 22.);
                let (fill, ink) = Colors::route(c.dark, route(&card.id));
                p.shape(pill, 11., fill, fill, 0.);
                p.label(pill, &handle, style::HEADING, 13., ink);
            }
        }
    }
}
fn draw_word(player: &Player, p: &mut Paint<'_>, start: f32, y: f32, c: Colors) {
    let (black, white) = c.header();
    let split = if c.dark { c.line } else { c.muted };
    for i in 0..9 {
        let face = player.tile(i);
        let letters = match face.ink {
            Ink::Alarm => style::DARK_LETTERS[1],
            Ink::Cancelled => style::DARK_LETTERS[2],
            Ink::Normal => white,
        };
        let x = start + 18. * i as f32;
        // Keep the same two quads and one glyph per tile even when
        // turning edge-on or going from a short word to a long one.
        let h = if face.turning { 6. } else { 24. };
        let tile = bounds(x, y - h / 2., 16., h);
        p.shape(tile, 2., black, c.line, if c.dark { 1. } else { 0. });
        p.label(
            tile,
            &face.letter.to_string(),
            style::MONO_BOLD,
            13.,
            letters,
        );
        p.fill(bounds(x, y, 16., 1.), split);
    }
}

/// The three stops under a project message. The adjacent chip owns
/// all the words, including the per-recipient detail.
pub(in crate::app) struct DeliveryTrack {
    pub player: Player,
    pub colors: Colors,
    pub closed: bool,
    pub muted: bool,
}

impl Widget<Message, iced::Theme, iced::Renderer> for DeliveryTrack {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(96.), Length::Fixed(24.))
    }
    fn layout(
        &mut self,
        _: &mut Tree,
        _: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = self.size();
        layout::Node::new(limits.resolve(size.width, size.height, Size::ZERO))
    }
    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &iced::Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let area = layout.bounds();
        if area.intersects(viewport) {
            let mut p = Paint(renderer);
            let c = self.colors;
            let y = area.center_y();
            if self.closed {
                p.shape(
                    bounds(area.x, y - 5., area.width, 10.),
                    5.,
                    Color::TRANSPARENT,
                    style::LISTENING,
                    2.,
                );
                return;
            }
            let ink = if self.muted { c.muted } else { c.text };
            let station = |index: f32| area.x + 9. + (area.width - 18.) * index / 2.;
            let x = station(self.player.position() - 0.5);
            p.fill(bounds(area.x, y - 2., area.width, 4.), c.line);
            p.fill(bounds(area.x, y - 2., x - area.x, 4.), ink);
            for i in 0..3 {
                p.shape(
                    bounds(station(i as f32) - 5., y - 5., 10., 10.),
                    5.,
                    c.raised,
                    ink,
                    3.,
                );
            }
            p.shape(bounds(x - 9., y - 6., 18., 12.), 4., ink, ink, 0.);
        }
    }
    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            self.player
                .update(*now, layout.bounds().intersects(viewport), shell);
        }
    }
}

/// The same nine tiles in a session row, without a track.
pub(in crate::app) struct Flap {
    pub player: Player,
    pub colors: Colors,
}

impl Widget<Message, iced::Theme, iced::Renderer> for Flap {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(160.), Length::Fixed(24.))
    }
    fn layout(
        &mut self,
        _: &mut Tree,
        _: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = self.size();
        layout::Node::new(limits.resolve(size.width, size.height, Size::ZERO))
    }
    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &iced::Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let area = layout.bounds();
        if area.intersects(viewport) {
            draw_word(
                &self.player,
                &mut Paint(renderer),
                area.x,
                area.center_y(),
                self.colors,
            );
        }
    }
    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            self.player
                .update(*now, layout.bounds().intersects(viewport), shell);
        }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for Track {
    fn size(&self) -> Size<Length> {
        Size::new(
            Length::Fixed(self.grid.track() + self.grid.reserve + self.grid.tail + GAP + STATE),
            Length::Fixed(self.height()),
        )
    }

    fn layout(
        &mut self,
        _: &mut Tree,
        _: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = self.size();
        layout::Node::new(limits.resolve(size.width, size.height, Size::ZERO))
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &iced::Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let area = layout.bounds();
        if area.intersects(viewport) {
            let mut p = Paint(renderer);
            self.draw_track(&mut p, area);
            draw_word(
                &self.player,
                &mut p,
                area.x + self.grid.track() + self.grid.reserve + self.grid.tail + GAP,
                area.center_y(),
                self.colors,
            );
        }
    }
    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            self.player
                .update(*now, layout.bounds().intersects(viewport), shell);
        }
    }
}

#[cfg(test)]
pub(in crate::app) fn sample_track(
    renderer: &mut iced::Renderer,
    area: Rectangle,
    c: Colors,
    (fill, ink): (Color, Color),
    player: Player,
) {
    let mut p = Paint(renderer);
    let track = Track {
        grid: Grid {
            stations: 4,
            pitch: 90.,
            title: 0.,
            reserve: 0.,
            tail: 0.,
            viewport: area.width,
        },
        route: Route {
            station: 1,
            word: "WORKING".into(),
            waiting: false,
            blocker: None,
            fill,
            ink,
        },
        initial: "R".into(),
        colors: c,
        dense: false,
        player,
    };
    track.draw_track(&mut p, area);
    draw_word(
        &track.player,
        &mut p,
        area.x + track.grid.track() + GAP,
        area.center_y(),
        c,
    );
}
