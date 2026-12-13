//! The ring and five bars share one clock and one redraw request. The
//! name between them remains ordinary text, with its hint and clipping.
use super::{
    App, Message,
    style::{self, Colors},
};
use agentdocker_core::{AgentRecord, standing::Standing};
use iced::{
    Border, Color, Element, Event, Fill, Length, Rectangle, Size,
    advanced::{
        Clipboard, Layout, Renderer as _, Shell, Widget, layout, mouse, renderer, widget::Tree,
    },
    widget::{container, stack, text},
    window,
};
use std::time::{Duration, Instant};

// Leave time for input even when the backend repaints the entire window.
pub(super) const FRAME: Duration = Duration::from_millis(200);
const RING: f32 = 30.0;
const PULSE: f32 = 10.0;
const BARS: f32 = 28.0;

impl App {
    /// The face is still in a message. Only the live meter paints a pulse.
    fn role_face(
        &self,
        agent: Option<&AgentRecord>,
        human: bool,
        c: Colors,
    ) -> iced::widget::Container<'static, Message> {
        let letter = if human {
            "Y".to_owned()
        } else {
            agent
                .and_then(|a| self.role_names(a).first().and_then(|name| initial(name)))
                .unwrap_or_default()
        };
        container(text(letter).font(style::HEADING).size(13).color(if human {
            c.ground
        } else {
            c.text
        }))
        .center(RING)
    }

    pub(super) fn sender_ring(&self, from: &str, c: Colors) -> Element<'static, Message> {
        let human = self.is_human(from);
        let agent = self.naming().record(from);
        let edge = if human || agent.is_some() {
            c.text
        } else {
            style::LISTENING
        };
        self.role_face(agent, human, c)
            .style(move |_| container::Style {
                background: Some(if human { c.text } else { c.raised }.into()),
                border: Border::default().rounded(RING).color(edge).width(4.),
                ..Default::default()
            })
            .into()
    }

    pub(super) fn metered_name<'a>(
        &self,
        agent: &AgentRecord,
        standing: Standing,
        name: impl Into<Element<'a, Message>>,
        width: Length,
        c: Colors,
    ) -> Element<'a, Message> {
        let activity = Meter {
            working: standing == Standing::Working,
            animate: self.moves(),
            ink: c.text,
            time: None,
        };
        let ring = self.role_face(Some(agent), false, c);
        let row = iced::widget::row![
            ring,
            container(container(name).width(width).clip(true))
                .padding(iced::padding::right(BARS + 6.0)),
        ]
        .spacing(PULSE)
        .align_y(iced::Center);
        // Reserve the full pulse inside a clipped row, even when still.
        container(stack![row, Element::new(activity)].width(width))
            .padding(iced::Padding::new(PULSE).right(0))
            .width(width)
            .into()
    }
}

fn initial(role: &str) -> Option<String> {
    role.trim()
        .chars()
        .next()?
        .to_uppercase()
        .next()
        .map(|ch| ch.to_string())
}

struct Meter {
    working: bool,
    animate: bool,
    ink: Color,
    time: Option<f32>,
}

impl Meter {
    // All rows see the same RedrawRequested instant. Incidental input
    // frames must neither advance the animation nor postpone its deadline.
    fn schedule(
        &mut self,
        now: Instant,
        bounds: Rectangle,
        viewport: &Rectangle,
    ) -> Option<Instant> {
        self.time = None;
        if !self.working
            || !self.animate
            || bounds.width < RING + BARS
            || !bounds.intersects(viewport)
        {
            return None;
        }
        let (step, deadline) = super::motion::step(now);
        self.time = Some(step as f32 * FRAME.as_secs_f32());
        Some(deadline)
    }

    fn heights(&self) -> [f32; 5] {
        if !self.working {
            return [4.0; 5];
        }
        std::array::from_fn(|i| {
            let i = i as f32;
            let scale = self.time.map_or(1.0, |t| {
                let phase = (t + i * 0.09) / (0.42 + i * 0.1);
                0.65 - 0.35 * (std::f32::consts::PI * phase).cos()
            });
            ((6.0 + 3.0 * i) * scale).round()
        })
    }

    fn paint(&self, renderer: &mut iced::Renderer, bounds: Rectangle) {
        if bounds.width < RING + BARS {
            return;
        }
        let ink = if self.working {
            self.ink
        } else {
            style::LISTENING
        };
        let ring = Rectangle {
            x: bounds.x,
            y: bounds.center_y() - RING / 2.0,
            width: RING,
            height: RING,
        };
        let mut circle = |bounds, width, color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border {
                        radius: RING.into(),
                        width,
                        color,
                    },
                    ..Default::default()
                },
                Color::TRANSPARENT,
            );
        };
        if let Some(time) = self.time {
            let phase = (time / 1.6).fract();
            let spread = PULSE * (1.0 - (1.0 - phase).powi(2));
            circle(
                ring.expand(spread),
                spread,
                style::alpha(ink, 0.45 * (1.0 - phase)),
            );
        }
        circle(ring, 4.0, ink);
        for (i, height) in self.heights().into_iter().enumerate() {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: bounds.x + bounds.width - BARS + i as f32 * 6.0,
                        y: bounds.center_y() + 9.0 - height,
                        width: 4.0,
                        height,
                    },
                    ..Default::default()
                },
                ink,
            );
        }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for Meter {
    fn size(&self) -> Size<Length> {
        Size::new(Fill, Fill)
    }

    fn layout(
        &mut self,
        _: &mut Tree,
        _: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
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
        if let Event::Window(window::Event::RedrawRequested(now)) = event
            && let Some(next) = self.schedule(*now, layout.bounds(), viewport)
        {
            shell.request_redraw_at(next);
        }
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
        if layout.bounds().intersects(viewport) {
            self.paint(renderer, layout.bounds());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_letter_always_means_a_role() {
        assert_eq!(initial(" reviewer").as_deref(), Some("R"));
        assert_eq!(initial(""), None);
    }

    #[test]
    fn only_visible_work_requests_frames_and_a_still_meter_keeps_its_state() {
        let mut meter = Meter {
            working: false,
            animate: true,
            ink: Color::BLACK,
            time: None,
        };
        let now = Instant::now();
        let rect = Rectangle::with_size(Size::new(150.0, RING));
        let hidden = Rectangle { y: 200.0, ..rect };
        assert_eq!(meter.schedule(now, rect, &rect), None);
        assert_eq!(meter.heights(), [4.0; 5]);
        meter.working = true;
        assert_eq!(meter.schedule(now, rect, &hidden), None);
        let deadline = meter.schedule(now, rect, &rect).unwrap();
        assert!(deadline > now && deadline <= now + FRAME);
        assert_eq!(
            meter.schedule(deadline, rect, &rect),
            Some(deadline + FRAME)
        );
        let heights = meter.heights();
        assert_eq!(
            meter.schedule(deadline + FRAME / 2, rect, &rect),
            Some(deadline + FRAME)
        );
        assert_eq!(heights, meter.heights());
        meter.animate = false;
        assert_eq!(meter.schedule(now, rect, &rect), None);
        assert_eq!(meter.heights(), [6.0, 9.0, 12.0, 15.0, 18.0]);
    }
}

#[cfg(test)]
mod sample;
