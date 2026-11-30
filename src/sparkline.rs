//! A run of values drawn as a strip of columns: a trend in the height of a
//! line of text.
//!
//! Drawn as quads rather than a path, because the bar's renderers draw quads
//! natively and libcosmic is built here without iced's `canvas`. A column per
//! value, each a faint body under a solid cap, reads as the filled line a
//! sparkline usually is once the columns are a few pixels wide, and stays
//! honest when they are wider: every value is its own column, nothing is
//! interpolated between samples that were never taken.
//!
//! Column edges are put on the physical pixel grid here, for the reason given
//! in [`crate::hairline`]: tiny-skia ignores the quad `snap` flag, and at a
//! fractional scale unsnapped neighbours overlap and leave a seam of double
//! alpha between them.

use cosmic::iced::advanced::widget::{Tree, tree};
use cosmic::iced::advanced::{Layout, Widget, layout, mouse, renderer};
use cosmic::iced::{Background, Border, Color, Length, Rectangle, Shadow, Size};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;

/// Share of the colour a column's body is drawn in; the cap is solid.
const BODY_ALPHA: f32 = 0.3;
/// The cap's thickness in logical pixels, floored at one physical pixel.
const CAP: f32 = 1.5;

pub struct Sparkline<'a> {
    values: &'a [f32],
    min: Option<f32>,
    max: Option<f32>,
    color: Color,
    width: Length,
    height: f32,
    scale: f32,
}

/// `values` as columns `height` logical pixels tall, on an output at `scale`
/// physical pixels per logical one.
pub fn sparkline(values: &[f32], color: Color, height: f32, scale: f32) -> Sparkline<'_> {
    Sparkline {
        values,
        min: None,
        max: None,
        color,
        width: Length::Fill,
        height,
        scale: if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        },
    }
}

impl Sparkline<'_> {
    /// The value at the bottom edge, instead of the smaller of 0 and the lowest
    /// value.
    pub fn min(mut self, min: Option<f32>) -> Self {
        self.min = min;
        self
    }

    /// The value at the top edge, instead of the highest value.
    pub fn max(mut self, max: Option<f32>) -> Self {
        self.max = max;
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }
}

/// The values at the bottom and top edges. The default floor is zero, so a
/// load of 40–45% does not fill the strip as if it swung from empty to full;
/// a flat run gets a span of one so it draws as a level line, not a division
/// by zero.
fn bounds(values: &[f32], min: Option<f32>, max: Option<f32>) -> (f32, f32) {
    let low = min.unwrap_or_else(|| values.iter().copied().fold(0.0, f32::min));
    let high = max.unwrap_or_else(|| values.iter().copied().fold(low, f32::max));
    match high > low {
        true => (low, high),
        false => (low, low + 1.0),
    }
}

/// `at` moved to the nearest physical pixel boundary, in logical pixels.
fn snap(at: f32, scale: f32) -> f32 {
    (at * scale).round() / scale
}

/// Column `index` of `count` across `[x, x + width)`, with both edges snapped,
/// so neighbours share an edge exactly.
fn column(x: f32, width: f32, index: usize, count: usize, scale: f32) -> (f32, f32) {
    let edge = |at: usize| snap(x + width * at as f32 / count as f32, scale);
    (edge(index), edge(index + 1))
}

impl Widget<Message, Theme, Renderer> for Sparkline<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Fixed(self.height))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, self.width, self.height)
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

        if self.values.is_empty() {
            return;
        }
        let bounds_rect = layout.bounds();
        let (low, high) = bounds(self.values, self.min, self.max);
        let bottom = snap(bounds_rect.y + bounds_rect.height, self.scale);
        let pixel = 1.0 / self.scale;
        let cap = snap(CAP, self.scale).max(pixel);
        let body = Color {
            a: self.color.a * BODY_ALPHA,
            ..self.color
        };
        let quad = |renderer: &mut Renderer, bounds: Rectangle, color: Color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border::default(),
                    shadow: Shadow::default(),
                    snap: true,
                },
                Background::Color(color),
            );
        };
        for (index, value) in self.values.iter().enumerate() {
            let (left, right) = column(
                bounds_rect.x,
                bounds_rect.width,
                index,
                self.values.len(),
                self.scale,
            );
            if right <= left {
                continue;
            }
            let share = ((value - low) / (high - low)).clamp(0.0, 1.0);
            // Even the floor gets its cap, so a run of zeroes is a visible
            // baseline rather than a gap in the strip.
            let top = snap(bottom - share * bounds_rect.height, self.scale).min(bottom - cap);
            let width = right - left;
            quad(
                renderer,
                Rectangle {
                    x: left,
                    y: top,
                    width,
                    height: cap,
                },
                self.color,
            );
            if bottom - top > cap {
                quad(
                    renderer,
                    Rectangle {
                        x: left,
                        y: top + cap,
                        width,
                        height: bottom - top - cap,
                    },
                    body,
                );
            }
        }
    }
}

impl<'a> From<Sparkline<'a>> for Element<'a, Message> {
    fn from(sparkline: Sparkline<'a>) -> Self {
        Element::new(sparkline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_is_zero_unless_a_value_goes_under_it() {
        assert_eq!(bounds(&[40.0, 45.0], None, None), (0.0, 45.0));
        assert_eq!(bounds(&[-3.0, 5.0], None, None), (-3.0, 5.0));
        assert_eq!(bounds(&[40.0, 45.0], Some(0.0), Some(100.0)), (0.0, 100.0));
    }

    #[test]
    fn a_flat_run_still_has_a_span() {
        assert_eq!(bounds(&[0.0, 0.0], None, None), (0.0, 1.0));
        assert_eq!(bounds(&[7.0], Some(7.0), None), (7.0, 8.0));
    }

    #[test]
    fn columns_tile_the_strip_on_whole_pixels() {
        for scale in [1.0, 1.25, 5.0 / 3.0, 2.0] {
            for count in [1, 7, 60, 256] {
                let (x, width) = (10.3, 60.0);
                let mut previous = snap(x, scale);
                for index in 0..count {
                    let (left, right) = column(x, width, index, count, scale);
                    assert_eq!(left, previous, "columns share edges");
                    let physical = left * scale;
                    assert!((physical - physical.round()).abs() < 1e-3);
                    previous = right;
                }
                assert_eq!(previous, snap(x + width, scale), "{count} @ {scale}");
            }
        }
    }
}
