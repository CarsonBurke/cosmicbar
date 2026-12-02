//! A line exactly one physical pixel wide.
//!
//! A `1.0` logical-pixel line is `scale` physical pixels, and at a fractional
//! scale that is not a whole number: at 1.67 it covers one pixel fully and
//! two-thirds of the next, so it renders one or two pixels wide depending on
//! where it lands and the separators of one bar disagree with each other. This
//! widget is `1 / scale` logical pixels wide and puts its edges on the pixel
//! grid itself, so it is one device pixel at any scale, on either renderer:
//! wgpu's quad `snap` rounds edges to the grid but tiny-skia ignores it, which is
//! why the position is snapped here rather than left to the renderer.

use cosmic::iced::advanced::widget::{Tree, tree};
use cosmic::iced::advanced::{Layout, Widget, layout, mouse, renderer};
use cosmic::iced::{Background, Border, Color, Length, Rectangle, Shadow, Size};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;

/// A vertical hairline `length` logical pixels tall, for an output drawn at
/// `scale` physical pixels per logical one.
pub fn vertical<'a>(color: Color, length: f32, scale: f32) -> Element<'a, Message> {
    Element::new(Hairline {
        color,
        length,
        scale: sane(scale),
    })
}

struct Hairline {
    color: Color,
    length: f32,
    scale: f32,
}

/// How wide, in logical pixels, a hairline drawn at `scale` lays out.
pub fn width(scale: f32) -> f32 {
    1.0 / sane(scale)
}

/// A scale the compositor has not told us yet, or nonsense, draws as 1.
pub fn sane(scale: f32) -> f32 {
    match scale.is_finite() && scale > 0.0 {
        true => scale,
        false => 1.0,
    }
}

/// `at` moved to the nearest physical pixel boundary, in logical pixels.
pub fn snap(at: f32, scale: f32) -> f32 {
    (at * scale).round() / scale
}

impl Widget<Message, Theme, Renderer> for Hairline {
    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(1.0 / self.scale), Length::Fixed(self.length))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, 1.0 / self.scale, self.length)
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        let bounds = layout.bounds();
        let x = snap(bounds.x, self.scale);
        let top = snap(bounds.y, self.scale);
        let bottom = snap(bounds.y + bounds.height, self.scale);
        renderer.fill_quad(
            renderer::Quad {
                bounds: Rectangle {
                    x,
                    y: top,
                    width: 1.0 / self.scale,
                    height: bottom - top,
                },
                border: Border {
                    radius: 0.0.into(),
                    width: 0.0,
                    color: Color::TRANSPARENT,
                },
                shadow: Shadow::default(),
                snap: true,
            },
            Background::Color(self.color),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapped_edge_lands_on_a_whole_physical_pixel() {
        for scale in [1.0, 1.25, 1.5, 5.0 / 3.0, 2.0] {
            for at in [0.0, 10.3, 41.7, 99.99] {
                let physical = snap(at, scale) * scale;
                assert!((physical - physical.round()).abs() < 1e-3, "{at} @ {scale}");
                // Never more than half a pixel from where layout put it.
                assert!((snap(at, scale) - at).abs() <= 0.5 / scale + 1e-4);
            }
        }
    }

    #[test]
    fn a_missing_or_broken_scale_draws_at_one() {
        assert_eq!(sane(0.0), 1.0);
        assert_eq!(sane(f32::NAN), 1.0);
        assert_eq!(sane(-2.0), 1.0);
        assert_eq!(sane(1.5), 1.5);
    }
}
