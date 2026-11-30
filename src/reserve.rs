//! A bar cell that keeps the width of the widest reading it can show.
//!
//! The bar's text is the system interface font, which is proportional, so the
//! width of `100%` cannot be known without asking the text engine: the old
//! estimate (0.6em per character) was a guess that came out too narrow for a
//! `%` or a `°` and too wide for a `1`. This widget measures its template with
//! the renderer that will draw it, in the font and size it will be drawn in,
//! and lays its content out centred inside that width.
//!
//! Digits are the part of a reading that changes, and a font is free to give
//! them different advances (tabular figures are common in interface fonts,
//! but iced has no way to ask for them). So the template is measured once per
//! digit, with every digit in it replaced by that one - `100%` as `000%`,
//! `111%`, … `999%` - and the widest of the ten is reserved. Any value of the
//! template's shape fits, whatever the font does with its figures.
//!
//! The answer is cached for the life of the process, keyed on what it was
//! measured from. Not in the widget tree: a tree's state is dropped whenever
//! the cell moves in the layout (a module appearing ahead of it, the mic
//! joining volume's row, a bar on a new output) and every such move would shape
//! ten paragraphs again for an answer that cannot have changed.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;

use cosmic::iced::advanced::text::{self, Paragraph as _};
use cosmic::iced::advanced::widget::{Operation, Tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::alignment::Vertical;
use cosmic::iced::{Event, Font, Length, Pixels, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;

/// Lay `content` out in at least the width of `template` set in `font` at
/// `size`, plus `extra` logical pixels for whatever sits beside the text (a
/// glyph and its gap). Content wider than that still gets its own width: the
/// reservation is a floor, never a clip.
pub fn reserve<'a>(
    content: impl Into<Element<'a, Message>>,
    template: impl Into<Cow<'a, str>>,
    font: Font,
    size: f32,
    extra: f32,
) -> Element<'a, Message> {
    Element::new(Reserve {
        content: content.into(),
        template: template.into(),
        font,
        size,
        extra,
    })
}

struct Reserve<'a> {
    content: Element<'a, Message>,
    template: Cow<'a, str>,
    font: Font,
    size: f32,
    extra: f32,
}

/// Measured widths: template, then the font and size (as bits) it was set in.
/// Keyed on the template first so a lookup borrows it rather than building an
/// owned key. Layout runs on the UI thread only, hence thread-local and no lock.
type Measured = HashMap<String, Vec<(Font, u32, f32)>>;

thread_local! {
    static MEASURED: RefCell<Measured> = RefCell::default();
}

/// Templates are a fixed handful (one or two per cell kind, and memory's from
/// its own total), so the cache stays tiny; this bound only stops a template
/// built from changing data from growing it without end.
const MEASURED_LIMIT: usize = 64;

impl Reserve<'_> {
    /// Width of the template's widest digit variant, measured once per process
    /// for each template, font and size.
    fn text_width(&self) -> f32 {
        let size = self.size.to_bits();
        let cached = MEASURED.with_borrow(|measured| {
            measured.get(&*self.template).and_then(|entries| {
                entries
                    .iter()
                    .find(|(font, at, _)| *font == self.font && *at == size)
                    .map(|&(_, _, width)| width)
            })
        });
        if let Some(width) = cached {
            return width;
        }
        let width = variants(&self.template)
            .map(|variant| measure(&variant, self.font, self.size))
            .fold(0.0, f32::max);
        MEASURED.with_borrow_mut(|measured| {
            if measured.len() >= MEASURED_LIMIT {
                measured.clear();
            }
            measured
                .entry(self.template.to_string())
                .or_default()
                .push((self.font, size, width));
        });
        width
    }
}

/// The template once per digit, every digit in it replaced by that digit; the
/// template alone when it has no digits.
fn variants(template: &str) -> impl Iterator<Item = Cow<'_, str>> {
    let digits = template.contains(|c: char| c.is_ascii_digit());
    let count = if digits { 10 } else { 1 };
    (0..count).map(move |digit| match digits {
        false => Cow::Borrowed(template),
        true => Cow::Owned(
            template
                .chars()
                .map(|c| match c.is_ascii_digit() {
                    true => char::from(b'0' + digit),
                    false => c,
                })
                .collect(),
        ),
    })
}

fn measure(content: &str, font: Font, size: f32) -> f32 {
    <Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content,
        bounds: Size::INFINITE,
        size: Pixels(size),
        line_height: text::LineHeight::default(),
        font,
        align_x: text::Alignment::Default,
        align_y: Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    })
    .min_bounds()
    .width
}

impl Widget<Message, Theme, Renderer> for Reserve<'_> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, self.content.as_widget().size().height)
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
        let reserved = (self.text_width() + self.extra).ceil();
        let content = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let inner = content.size();
        let size = limits.resolve(
            Length::Shrink,
            Length::Shrink,
            Size::new(reserved.max(inner.width), inner.height),
        );
        // Centred, so the slack a short value leaves is split between the two
        // edges of the cell rather than piled against one of them. Rounded so
        // the text keeps landing on the same pixel column as its digits change.
        let x = ((size.width - inner.width) / 2.0).max(0.0).round();
        layout::Node::with_children(
            Size::new(size.width, inner.height),
            vec![content.move_to((x, 0.0))],
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            child(layout),
            renderer,
            operation,
        );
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
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child(layout),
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
            child(layout),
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            child(layout),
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
            child(layout),
            renderer,
            viewport,
            translation,
        )
    }
}

fn child(layout: Layout<'_>) -> Layout<'_> {
    layout
        .children()
        .next()
        .expect("a reservation lays out exactly one child")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_digit_of_the_template_is_tried_in_every_position() {
        let variants: Vec<_> = variants("100°C").collect();
        assert_eq!(variants.len(), 10);
        assert_eq!(variants[0], "000°C");
        assert_eq!(variants[1], "111°C");
        assert_eq!(variants[9], "999°C");
    }

    #[test]
    fn a_template_without_digits_is_measured_once_as_written() {
        let variants: Vec<_> = variants("off").collect();
        assert_eq!(variants, ["off"]);
    }
}
