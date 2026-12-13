//! One non-interactive drawing per row. The enclosing card owns the
//! accessible words and the press, including during a drag.
use super::*;
use iced::{
    Border, Rectangle, Size,
    advanced::{
        Layout, Renderer as _, Widget, layout, mouse, renderer,
        text::{self, Renderer as _},
        widget::Tree,
    },
};

pub(in crate::app::board) struct Track {
    pub grid: Grid,
    pub route: Route,
    pub initial: String,
    pub colors: Colors,
    pub dense: bool,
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
                shaping: text::Shaping::Advanced,
                wrapping: text::Wrapping::None,
            },
            bounds.center(),
            color,
            bounds,
        );
    }
}

impl Track {
    fn key_width(&self, card: &OpenBlocker) -> f32 {
        // Count the space and plus sign only when there is a suffix.
        let suffix = card.additional.checked_ilog10().map_or(0, |n| n + 3);
        let chars = card.handle.chars().count() + suffix as usize;
        (chars as f32 * 8. + 18.).min(self.grid.track())
    }

    /// Keep the key beside the signal when there is room. Near the
    /// next ring or the end of the line, lift it above the signal.
    fn lift_key(&self) -> bool {
        let clear = if self.route.station + 1 == self.grid.stations {
            self.grid.pitch / 2.
        } else {
            self.grid.pitch - 12.
        };
        self.route
            .blocker
            .as_ref()
            .is_some_and(|card| 46. + self.key_width(card) > clear)
    }

    pub(in crate::app::board) fn height(&self) -> f32 {
        if self.lift_key() {
            56.
        } else if self.dense {
            32.
        } else {
            44.
        }
    }

    fn draw_track(&self, p: &mut Paint<'_>, area: Rectangle) {
        let c = self.colors;
        let (black, _) = c.header();
        let x = area.x + self.grid.center(self.route.station);
        let lift = self.lift_key();
        let y = if lift { area.y + 39. } else { area.center_y() };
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
        let train = bounds(x - 19., y - 12., 38., 24.);
        p.shape(
            train,
            7.,
            self.route.fill,
            if c.dark { c.ground } else { c.text },
            3.,
        );
        p.label(train, &self.initial, style::HEADING, 12., self.route.ink);
        if matches!(self.route.word, "WAITING" | "BLOCKED") {
            let signal = x + 32.;
            p.shape(
                bounds(signal - 10., y - 10., 20., 20.),
                10.,
                black,
                c.line,
                if c.dark { 1. } else { 0. },
            );
            let lamp = if self.route.word == "WAITING" {
                style::LAMPS[1]
            } else {
                style::LAMPS[0]
            };
            p.shape(bounds(signal - 5., y - 5., 10., 10.), 5., lamp, lamp, 0.);
            if let Some(card) = &self.route.blocker {
                let w = self.key_width(card);
                let mut handle = card.handle.clone();
                if card.additional > 0 {
                    handle.push_str(&format!(" +{}", card.additional));
                }
                let pill = if lift {
                    bounds(
                        area.x + (signal - area.x - w / 2.).clamp(0., width - w),
                        area.y + 3.,
                        w,
                        22.,
                    )
                } else {
                    bounds(signal + 14., y - 11., w, 22.)
                };
                let (fill, ink) = Colors::route(c.dark, route(&card.id));
                p.shape(pill, 11., fill, fill, 0.);
                p.label(pill, &handle, style::HEADING, 13., ink);
            }
        }
    }

    fn draw_word(&self, p: &mut Paint<'_>, area: Rectangle) {
        let c = self.colors;
        let (black, white) = c.header();
        let letters = match self.route.word {
            "BLOCKED" => style::DARK_LETTERS[1],
            "CANCELLED" => style::DARK_LETTERS[2],
            _ => white,
        };
        let split = if c.dark { c.line } else { c.muted };
        let start = area.x + self.grid.track() + self.grid.reserve + GAP;
        for i in 0..9 {
            let tile = bounds(start + 18. * i as f32, area.center_y() - 12., 16., 24.);
            p.shape(tile, 2., black, c.line, if c.dark { 1. } else { 0. });
            if let Some(letter) = self.route.word.get(i..i + 1) {
                p.label(tile, letter, style::MONO_BOLD, 13., letters);
            }
            p.fill(bounds(tile.x, area.center_y(), 16., 1.), split);
        }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for Track {
    fn size(&self) -> Size<Length> {
        Size::new(
            Length::Fixed(self.grid.track() + self.grid.reserve + GAP + STATE),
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
            self.draw_word(&mut p, area);
        }
    }
}
