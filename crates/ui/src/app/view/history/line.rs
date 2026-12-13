//! Paint a single track through the actual centres of variable-height
//! rows. The column still owns layout, semantics and the clock tooltips.
use super::{Message, motion};
use iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, renderer,
    widget::{Operation, Tree},
};
use iced::{Border, Color, Element, Event, Length, Rectangle, Size, mouse};

pub(super) struct Rail {
    pub content: Element<'static, Message>,
    pub stations: Vec<Option<Color>>,
    pub x: f32,
    pub player: motion::Player,
    pub ink: Color,
    pub paper: Color,
}

impl Widget<Message, iced::Theme, iced::Renderer> for Rail {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event {
            self.player
                .update(*now, layout.bounds().intersects(viewport), shell);
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );

        let x = layout.bounds().x + self.x;
        let events = || {
            layout
                .children()
                .zip(&self.stations)
                .filter_map(|(child, station)| {
                    station.map(|color| (child.bounds().center_y(), color))
                })
        };
        let Some((first, _)) = events().next() else {
            return;
        };
        let last = events().next_back().map_or(first, |(y, _)| y);
        // Arrive across the viewport, not all 200 rows in one tick.
        let progress = self.player.position() * 2.;
        let end = if progress >= 1. {
            last
        } else {
            first + (last.min(viewport.y + viewport.height) - first).max(0.) * progress
        };
        if end > first {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: x - 3.,
                        y: first,
                        width: 6.,
                        height: end - first,
                    },
                    ..Default::default()
                },
                self.ink,
            );
        }
        for (y, color) in events() {
            if y > end || y > viewport.y + viewport.height + 9. {
                break;
            }
            if y + 9. < viewport.y {
                continue;
            }
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: x - 9.,
                        y: y - 9.,
                        width: 18.,
                        height: 18.,
                    },
                    border: Border::default().rounded(9).width(5).color(color),
                    ..Default::default()
                },
                self.paper,
            );
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}
