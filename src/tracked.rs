//! Popup anchors in visible surface coordinates, including scrolled bar regions.
//!
//! Each clickable cell writes where it is drawn into a table the bar shares,
//! straight from the widget. The table is read in one place, when a popup is
//! anchored, so a cell moving is not news anybody has to be woken for: as a
//! message, every shift of the cells (a clock growing a digit, a window
//! opening in the taskbar) cost one more relayout and repaint of every bar.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use cosmic::iced::advanced::widget::{Operation, Tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};

use crate::bar::{Message, TrackedRect};

/// Where every tracked cell was last drawn, by surface and module. Shared
/// between the bar and the widgets it builds, all on the UI thread.
#[derive(Debug, Clone, Default)]
pub struct Tracker {
    rects: Rc<RefCell<HashMap<TrackedRect, Rectangle>>>,
}

impl Tracker {
    pub fn container<'a>(
        &self,
        key: TrackedRect,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        Element::new(Tracked {
            key,
            content: content.into(),
            tracker: self.clone(),
        })
    }

    /// Where `key`'s cell is on screen, if it is visible.
    pub fn get(&self, key: &TrackedRect) -> Option<Rectangle> {
        self.rects.borrow().get(key).copied()
    }

    /// Forget every cell `keep` turns down, such as a removed surface's.
    pub fn retain(&self, mut keep: impl FnMut(&TrackedRect) -> bool) {
        self.rects.borrow_mut().retain(|key, _| keep(key));
    }

    /// `None` is a cell scrolled or clipped out of sight.
    fn record(&self, key: TrackedRect, bounds: Option<Rectangle>) {
        let mut rects = self.rects.borrow_mut();
        match bounds {
            Some(bounds) => {
                rects.insert(key, bounds);
            }
            None => {
                rects.remove(&key);
            }
        }
    }
}

struct Tracked<'a> {
    key: TrackedRect,
    content: Element<'a, Message>,
    tracker: Tracker,
}

fn visible_bounds(layout: Layout<'_>, viewport: &Rectangle) -> Option<Rectangle> {
    layout
        .bounds()
        .intersection(viewport)
        .filter(|bounds| bounds.width > 0.0 && bounds.height > 0.0)
        .map(|bounds| Rectangle {
            x: bounds.x - layout.virtual_offset().x,
            y: bounds.y - layout.virtual_offset().y,
            ..bounds
        })
}

impl Widget<Message, Theme, Renderer> for Tracked<'_> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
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
        renderer: &Renderer,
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
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        // Recorded before the content sees the event, so a click right after a
        // scroll anchors its popup where the cell is now, not where the last
        // draw left it.
        self.tracker
            .record(self.key, visible_bounds(layout, viewport));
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
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.tracker
            .record(self.key, visible_bounds(layout, viewport));
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::Point;

    #[test]
    fn scrolled_anchor_matches_visible_part_of_cell() {
        let node = layout::Node::new(Size::new(200.0, 24.0)).move_to(Point::new(150.0, 0.0));
        let layout = Layout::new(&node).with_virtual_offset(Vector::new(100.0, 0.0));
        let viewport = Rectangle {
            x: 180.0,
            y: 0.0,
            width: 100.0,
            height: 24.0,
        };
        assert_eq!(
            visible_bounds(layout, &viewport),
            Some(Rectangle {
                x: 80.0,
                y: 0.0,
                width: 100.0,
                height: 24.0
            })
        );
        let hidden = Rectangle {
            x: 400.0,
            ..viewport
        };
        assert_eq!(visible_bounds(layout, &hidden), None);
    }

    fn button(
        width: f32,
        parent: cosmic::iced::window::Id,
        module: crate::modules::ModuleId,
    ) -> Element<'static, Message> {
        cosmic::widget::button::custom(
            cosmic::widget::space::horizontal()
                .width(Length::Fixed(width))
                .height(Length::Fixed(24.0)),
        )
        .padding(0)
        .on_press(Message::Toggle(parent, module))
        .into()
    }

    #[test]
    fn reused_same_geometry_reports_its_new_module_key() {
        use crate::modules::ModuleId;
        let parent = cosmic::iced::window::Id::unique();
        let tracker = Tracker::default();
        let mut old = tracker.container(
            (parent, ModuleId::Cpu),
            button(100.0, parent, ModuleId::Cpu),
        );
        let mut tree = Tree::new(&old);
        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let node = old.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(100.0, 24.0)),
        );
        let viewport = Rectangle::new(Point::ORIGIN, node.size());
        let event = Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(10.0, 10.0),
        });
        let mut messages = Vec::new();
        old.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(10.0, 10.0)),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(tracker.get(&(parent, ModuleId::Cpu)).is_some());
        let mut replacement = tracker.container(
            (parent, ModuleId::Memory),
            button(100.0, parent, ModuleId::Memory),
        );
        replacement.as_widget_mut().diff(&mut tree);
        replacement.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(10.0, 10.0)),
            &renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(tracker.get(&(parent, ModuleId::Memory)).is_some());
    }

    #[test]
    fn click_after_scroll_publishes_visible_anchor_before_toggle() {
        use crate::modules::ModuleId;
        let parent = cosmic::iced::window::Id::unique();
        let tracker = Tracker::default();
        let left = cosmic::widget::Row::new()
            .push(tracker.container(
                (parent, ModuleId::Cpu),
                button(200.0, parent, ModuleId::Cpu),
            ))
            .push(tracker.container(
                (parent, ModuleId::Memory),
                button(200.0, parent, ModuleId::Memory),
            ))
            .into();
        let mut content = crate::regions::regions(
            [
                left,
                button(50.0, parent, ModuleId::Date),
                cosmic::widget::Row::new().into(),
                button(50.0, parent, ModuleId::Power),
            ],
            24.0,
            1.0,
            false,
        );
        let mut tree = Tree::new(&content);
        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, 24.0)),
        );
        let viewport = Rectangle::new(Point::ORIGIN, node.size());
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: -400.0, y: 0.0 },
            }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            content.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(20.0, 10.0)),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::Toggle(_, ModuleId::Memory))),
            "hidden cell becomes reachable"
        );
        let rect = tracker.get(&(parent, ModuleId::Memory)).expect("anchor");
        assert_eq!((rect.x, rect.width), (0.0, 88.0));
    }

    #[test]
    fn cached_scrolled_touch_anchor_is_published_using_transformed_cursor() {
        use crate::modules::ModuleId;
        let parent = cosmic::iced::window::Id::unique();
        let key = (parent, ModuleId::Memory);
        let tracker = Tracker::default();
        let mut content = tracker.container(key, button(200.0, parent, ModuleId::Memory));
        let mut tree = Tree::new(&content);
        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let node = content
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(200.0, 24.0)),
            )
            .move_to(Point::new(150.0, 0.0));
        let layout = Layout::new(&node).with_virtual_offset(Vector::new(100.0, 0.0));
        let viewport = Rectangle {
            x: 180.0,
            y: 0.0,
            width: 100.0,
            height: 24.0,
        };
        let mut messages = Vec::new();
        for event in [
            Event::Touch(cosmic::iced::touch::Event::FingerPressed {
                id: cosmic::iced::touch::Finger(1),
                position: Point::new(90.0, 10.0),
            }),
            Event::Touch(cosmic::iced::touch::Event::FingerLifted {
                id: cosmic::iced::touch::Finger(1),
                position: Point::new(90.0, 10.0),
            }),
        ] {
            content.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Available(Point::new(190.0, 10.0)),
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        let rect = tracker.get(&key).expect("anchor");
        assert_eq!((rect.x, rect.width), (80.0, 100.0));
        assert!(matches!(
            messages.last(),
            Some(Message::Toggle(_, ModuleId::Memory))
        ));
    }
}
