//! A hairline under a bar cell: how far through the track it is, or how far
//! along an extension's subject is (a timed run toward its limit).
//!
//! The line moves without the bar doing anything. A message would rebuild every
//! surface's view to move a few pixels on one of them, so instead the widget
//! works out, on each frame it draws, when the fill will next cross a device
//! pixel and asks for a redraw of its own surface at that instant. A long track
//! on a narrow cell redraws every few seconds, a short one at most once a
//! second ([`MIN_STEP`]), and nothing else on the bar is touched. A line that
//! does not move (a paused track is not drawn at all; an extension's fixed
//! value has no rate) schedules nothing.

use std::time::Duration;

use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{
    Background, Border, Color, Event as IcedEvent, Length, Rectangle, Shadow, Size, Vector, window,
};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;

/// The fastest the line is redrawn, however short the track.
const MIN_STEP: Duration = Duration::from_secs(1);
/// Line thickness and its gap from the bottom of the bar, in logical pixels.
const THICKNESS: f32 = 2.0;
const INSET: f32 = 3.0;

/// Where a stream is, as of a sample: enough to say where it is at any later
/// moment without asking the player again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Playhead {
    /// Position at `sampled_ms`, in microseconds.
    pub position_us: i64,
    /// Wall clock of the sample, in milliseconds.
    pub sampled_ms: i64,
    /// Playback rate; 1.0 is real time.
    pub rate: f64,
    /// Track length in microseconds. Must be positive.
    pub length_us: i64,
}

impl Playhead {
    /// How far through the track it is at `now_ms`, from 0 to 1.
    pub fn fraction(&self, now_ms: i64) -> f64 {
        if self.length_us <= 0 {
            return 0.0;
        }
        let since_ms = now_ms.saturating_sub(self.sampled_ms).max(0) as f64;
        let position = self.position_us.max(0) as f64 + since_ms * 1000.0 * self.rate.max(0.0);
        (position / self.length_us as f64).clamp(0.0, 1.0)
    }

    /// How long until the fill of a line `pixels` device pixels long next
    /// grows by a pixel, from `now_ms`. `None` once it is full or not moving.
    fn next_pixel(&self, now_ms: i64, pixels: f64) -> Option<Duration> {
        if pixels < 1.0 || self.rate <= 0.0 || self.length_us <= 0 {
            return None;
        }
        // Full is decided on the fraction, not the floored pixels: at a
        // fractional scale a line measures a hair under a whole number of
        // pixels, a full fill floors below it, and the line would ask for a
        // frame every second forever after its end.
        let fraction = self.fraction(now_ms);
        if fraction >= 1.0 {
            return None;
        }
        let filled = (fraction * pixels).floor();
        // Wall-clock microseconds of track per device pixel.
        let per_pixel_us = self.length_us as f64 / pixels / self.rate;
        let into_pixel_us =
            self.fraction(now_ms) * self.length_us as f64 / self.rate - filled * per_pixel_us;
        // A line that has not started yet first waits for its start.
        let until_start_us = self.sampled_ms.saturating_sub(now_ms).max(0) as f64 * 1000.0;
        let wait_us = (per_pixel_us - into_pixel_us).max(0.0) + until_start_us;
        Some(Duration::from_micros(wait_us.ceil() as u64).max(MIN_STEP))
    }
}

/// Draw `content` with a progress line under it, at the bottom of a bar
/// `bar_height` logical pixels tall in which `content` is vertically centred.
/// `scale` is the output's device pixels per logical pixel.
pub fn underline<'a>(
    content: impl Into<Element<'a, Message>>,
    playhead: Playhead,
    track: Color,
    fill: Color,
    bar_height: f32,
    scale: f32,
) -> Element<'a, Message> {
    Element::new(Underline {
        content: content.into(),
        playhead,
        track,
        fill,
        bar_height,
        scale: if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        },
    })
}

struct Underline<'a> {
    content: Element<'a, Message>,
    playhead: Playhead,
    track: Color,
    fill: Color,
    bar_height: f32,
    scale: f32,
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

impl Underline<'_> {
    /// `at` moved to the nearest device pixel boundary, in logical pixels.
    fn snap(&self, at: f32) -> f32 {
        (at * self.scale).round() / self.scale
    }

    /// The line's full extent under content laid out at `bounds`.
    fn line(&self, bounds: Rectangle) -> Rectangle {
        let centre = bounds.y + bounds.height / 2.0;
        let thickness = (THICKNESS * self.scale).round().max(1.0) / self.scale;
        let y = self.snap(centre + self.bar_height / 2.0 - INSET - thickness);
        let x = self.snap(bounds.x);
        Rectangle {
            x,
            y,
            width: self.snap(bounds.x + bounds.width) - x,
            height: thickness,
        }
    }
}

impl Widget<Message, Theme, Renderer> for Underline<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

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
        event: &IcedEvent,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let IcedEvent::Window(window::Event::RedrawRequested(now)) = event {
            let pixels = f64::from(self.line(layout.bounds()).width * self.scale);
            if let Some(wait) = self.playhead.next_pixel(now_ms(), pixels) {
                shell.request_redraw_at(*now + wait);
            }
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
        use cosmic::iced::advanced::Renderer as _;

        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        let line = self.line(layout.bounds());
        let quad = |bounds: Rectangle| renderer::Quad {
            bounds,
            border: Border {
                radius: (line.height / 2.0).into(),
                width: 0.0,
                color: Color::TRANSPARENT,
            },
            shadow: Shadow::default(),
            snap: true,
        };
        renderer.fill_quad(quad(line), Background::Color(self.track));
        // Whole device pixels only, so the fill steps exactly when `update`
        // scheduled the frame that moves it.
        let pixels = line.width * self.scale;
        let filled = (self.playhead.fraction(now_ms()) as f32 * pixels).floor() / self.scale;
        if filled > 0.0 {
            renderer.fill_quad(
                quad(Rectangle {
                    width: filled,
                    ..line
                }),
                Background::Color(self.fill),
            );
        }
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

    fn head(position_s: i64, length_s: i64) -> Playhead {
        Playhead {
            position_us: position_s * 1_000_000,
            sampled_ms: 0,
            rate: 1.0,
            length_us: length_s * 1_000_000,
        }
    }

    #[test]
    fn the_fraction_advances_with_the_clock_and_stops_at_the_end() {
        let head = head(30, 120);
        assert!((head.fraction(0) - 0.25).abs() < 1e-9);
        assert!((head.fraction(30_000) - 0.5).abs() < 1e-9);
        assert_eq!(head.fraction(1_000_000), 1.0);
        let double = Playhead { rate: 2.0, ..head };
        assert!((double.fraction(15_000) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn a_redraw_is_asked_for_when_the_next_pixel_fills() {
        // An hour on 100 pixels: 36 s a pixel, and 0 s into the first.
        let long = head(0, 3600);
        assert_eq!(long.next_pixel(0, 100.0), Some(Duration::from_secs(36)));
        // Halfway through a pixel, half of it is left.
        assert_eq!(
            long.next_pixel(18_000, 100.0),
            Some(Duration::from_secs(18))
        );
        // A short track on a wide line would want many frames a second; it
        // gets one.
        let short = head(0, 10);
        assert_eq!(short.next_pixel(0, 1000.0), Some(MIN_STEP));
    }

    #[test]
    fn a_line_that_has_not_started_sleeps_until_it_does() {
        // Starts an hour from now; 100 s over 100 pixels.
        let later = Playhead {
            sampled_ms: 3_600_000,
            ..head(0, 100)
        };
        assert_eq!(later.fraction(0), 0.0);
        assert_eq!(later.next_pixel(0, 100.0), Some(Duration::from_secs(3_601)));
        // Extreme samples saturate rather than overflow.
        let far = Playhead {
            sampled_ms: i64::MIN,
            ..head(0, 100)
        };
        assert_eq!(far.fraction(i64::MAX), 1.0);
    }

    #[test]
    fn a_finished_line_a_hair_off_a_whole_pixel_asks_for_nothing() {
        assert_eq!(head(0, 100).next_pixel(200_000, 99.999_99), None);
        assert_eq!(head(0, 100).next_pixel(200_000, 100.000_01), None);
    }

    #[test]
    fn a_full_or_stopped_line_asks_for_nothing() {
        assert_eq!(head(120, 120).next_pixel(0, 100.0), None);
        let stopped = Playhead {
            rate: 0.0,
            ..head(0, 120)
        };
        assert_eq!(stopped.next_pixel(0, 100.0), None);
        assert_eq!(head(0, 120).next_pixel(0, 0.0), None);
    }
}
