//! A switch drawn in the bar's own palette.
//!
//! libcosmic's `toggler` takes its colours and its animation from the desktop
//! theme, which is the same mismatch [`crate::slider`] exists to fix: on a
//! Catppuccin card it would be the one control that does not belong. This one
//! is a `surface1` track with a knob in the muted text colour when off, and an
//! accent track with a knob in the card's own background when on.
//!
//! It does not flip itself. A press publishes the message it was built with and
//! the switch keeps drawing the state it was given, until whoever owns that
//! state says otherwise; a switch that is refused never shows as on.

use cosmic::iced::advanced::widget::{Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use cosmic::iced::{Background, Border, Color, Event, Length, Rectangle, Shadow, Size, touch};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;
use crate::theme::Palette;

const WIDTH: f32 = 30.0;
const HEIGHT: f32 = 18.0;
/// Between the knob and the track's edge.
const INSET: f32 = 3.0;
/// A switch that cannot be pressed keeps its state legible at this opacity.
const DISABLED_ALPHA: f32 = 0.45;

pub struct Toggle {
    on: bool,
    on_press: Option<Message>,
    palette: Palette,
}

/// A switch showing `on`; `on_press` of `None` draws it disabled.
pub fn toggle(on: bool, on_press: Option<Message>, palette: Palette) -> Toggle {
    Toggle {
        on,
        on_press,
        palette,
    }
}

#[derive(Debug, Default)]
struct State {
    hovered: bool,
}

impl Widget<Message, Theme, Renderer> for Toggle {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(WIDTH), Length::Fixed(HEIGHT))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, WIDTH, HEIGHT)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                if let Some(message) = &self.on_press
                    && cursor.is_over(layout.bounds())
                {
                    shell.publish(message.clone());
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let hovered = self.on_press.is_some() && cursor.is_over(layout.bounds());
                if hovered != state.hovered {
                    state.hovered = hovered;
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorLeft) if state.hovered => {
                state.hovered = false;
                shell.request_redraw();
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        match self.on_press.is_some() && cursor.is_over(layout.bounds()) {
            true => mouse::Interaction::Pointer,
            false => mouse::Interaction::default(),
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let alpha = match self.on_press.is_some() {
            true => 1.0,
            false => DISABLED_ALPHA,
        };
        let fade = |color: Color| Color {
            a: color.a * alpha,
            ..color
        };
        let (track, knob) = match self.on {
            true => (self.palette.accent(), self.palette.base),
            false => (self.palette.surface1, self.palette.muted()),
        };
        let track = match state.hovered {
            true => self.palette.hover_over(track),
            false => track,
        };
        let radius = HEIGHT / 2.0 - INSET;
        let centre_x = match self.on {
            true => bounds.x + bounds.width - INSET - radius,
            false => bounds.x + INSET + radius,
        };
        let mut quad = |rect: Rectangle, radius: f32, color: Color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: rect,
                    border: Border {
                        radius: radius.into(),
                        width: 0.0,
                        color: Color::TRANSPARENT,
                    },
                    shadow: Shadow::default(),
                    snap: false,
                },
                Background::Color(fade(color)),
            );
        };
        quad(bounds, bounds.height / 2.0, track);
        quad(
            Rectangle {
                x: centre_x - radius,
                y: bounds.y + INSET,
                width: 2.0 * radius,
                height: 2.0 * radius,
            },
            radius,
            knob,
        );
    }
}

impl<'a> From<Toggle> for Element<'a, Message> {
    fn from(toggle: Toggle) -> Self {
        Element::new(toggle)
    }
}
