//! Measured bar regions: centered when possible, constrained to the free gap.
//!
//! The center region is laid out in two halves, split at a configured island
//! boundary (see [`split`]): the gap between them sits on the bar's midline,
//! the start half grows leftward from it and the end half rightward, so a
//! width change in one half does not move the other, nor does one half's
//! module appearing or folding. A center configured with one island has no
//! gap to center and is centered whole. Only when a half is wider than the
//! space between its edge region and the midline does the pair move into the
//! free space, together.
//!
//! Each region, and each center half, has its own horizontal scroll viewport.
//! If content cannot fit, large regions share a width cap while small regions
//! keep their natural size, and a capped center shares it between its halves
//! the same way; scrolling reveals the rest without painting or clicking into
//! a neighbour.
//!
//! Scrolling is the last resort: given a [`Fold`], the widget first decides
//! which cells a narrow bar should fold away (see [`crate::overflow`]).

use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::widget::scrollable::{Direction, Scrollbar};
use cosmic::iced::{Event, Length, Point, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme, widget};
use std::cell::Cell;
use std::rc::Rc;

use crate::bar::Message;
use crate::overflow::{Fold, Sent};

/// Between two regions.
pub const GAP: f32 = 6.0;
/// Between two islands of one region.
pub const ISLAND_GAP: f32 = 6.0;

/// Laid out side by side: the left region, the center region's start and end
/// halves, and the right region.
const PARTS: usize = 4;

/// Where to split a center configured with `islands` islands: the start half
/// takes the first `split(islands)` of them, the end half the rest.
///
/// The boundary closest to the middle by count, so two islands split one
/// each. With an odd count the middle island goes to the end half, the way a
/// line of centered text puts its odd character after the midline; one island
/// (or none) is not split, and the center is centered whole. By configured
/// count rather than width or what shows: a split chosen either way would jump
/// from one boundary to another as a reading changes or a module comes and
/// goes, which is the shift being avoided.
pub fn split(islands: usize) -> usize {
    islands / 2
}

/// Whether part `index` keeps its end edge in place, so it grows, overflows
/// and scrolls leftward: the start half of the center, whose end edge is the
/// gap on the midline, and the right region, whose rightmost controls stay
/// reachable when it overflows. The other parts start at their leftmost item.
fn anchored_end(index: usize) -> bool {
    matches!(index, 1 | 3)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn regions<'a>(
    content: [Element<'a, Message>; PARTS],
    height: f32,
    scale: f32,
    split: bool,
) -> Element<'a, Message> {
    build(content, height, scale, split, None)
}

/// [`regions`], folding cells away before it scrolls. `fold` carries the
/// cells to measure and where to send a new plan.
///
/// `content` is the left region, the center's two halves, and the right
/// region. `split` says the center is split at a configured island boundary
/// (see [`crate::config::Config::center_split`]), so its gap goes on the
/// midline even while one half shows nothing; otherwise the center is all in
/// one half and centered whole. `scale` is the output's physical pixels per
/// logical one, to put the gap on the pixel grid.
pub fn folding<'a>(
    content: [Element<'a, Message>; PARTS],
    height: f32,
    scale: f32,
    split: bool,
    fold: Fold<'a>,
) -> Element<'a, Message> {
    build(content, height, scale, split, Some(fold))
}

fn build<'a>(
    content: [Element<'a, Message>; PARTS],
    height: f32,
    scale: f32,
    split: bool,
    mut fold: Option<Fold<'a>>,
) -> Element<'a, Message> {
    let hidden = fold
        .as_mut()
        .map(|fold| std::mem::take(&mut fold.hidden))
        .unwrap_or_default();
    let captures: [Rc<Cell<bool>>; PARTS] = std::array::from_fn(|_| Rc::new(Cell::new(false)));
    Element::new(Regions {
        children: content
            .into_iter()
            .enumerate()
            .map(|(index, content)| {
                let region = widget::scrollable(Element::new(WheelProbe {
                    content,
                    captured: captures[index].clone(),
                }))
                .direction(Direction::Horizontal(
                    Scrollbar::new().width(3.0).scroller_width(3.0).margin(0.0),
                ))
                .class(cosmic::theme::iced::Scrollable::Minimal)
                .width(Length::Shrink)
                .height(Length::Fixed(height));
                if anchored_end(index) {
                    region.anchor_right()
                } else {
                    region
                }
                .into()
            })
            .chain(hidden)
            .collect(),
        height,
        scale: crate::hairline::sane(scale),
        split,
        captures,
        fold,
    })
}

struct Regions<'a> {
    /// The [`PARTS`], then the cells only measured: see [`Fold::hidden`].
    children: Vec<Element<'a, Message>>,
    height: f32,
    scale: f32,
    split: bool,
    captures: [Rc<Cell<bool>>; PARTS],
    fold: Option<Fold<'a>>,
}

// The pinned Scrollable captures a wheel when it initializes its transaction,
// even if that wheel moved no horizontal pixels. Observe capture *inside* the
// viewport so the fallback respects module bindings, rather than that wrapper.
struct WheelProbe<'a> {
    content: Element<'a, Message>,
    captured: Rc<Cell<bool>>,
}

impl Widget<Message, Theme, Renderer> for WheelProbe<'_> {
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
        self.captured.set(shell.is_event_captured());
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

#[derive(Debug)]
struct Placement {
    x: [f32; PARTS],
    widths: [f32; PARTS],
}

/// The left, center and right regions' widths for parts of `natural` width:
/// the center is its halves and, when both show, the island gap between them.
fn regions_of(natural: [f32; PARTS]) -> [f32; 3] {
    let [left, start, end, right] = natural;
    let gap = if start > 0.0 && end > 0.0 {
        ISLAND_GAP
    } else {
        0.0
    };
    [left, start + gap + end, right]
}

/// `gap` between each two of `count` non-empty parts, shrunk so the gaps alone
/// never take more than `width`.
fn spacing(gap: f32, width: f32, count: usize) -> f32 {
    match count {
        0 | 1 => 0.0,
        count => gap.min(width / (count - 1) as f32),
    }
}

/// `available` shared among parts of `natural` width: every part that fits
/// under an equal share keeps its natural width, and the rest split what
/// those leave equally.
fn share<const N: usize>(available: f32, natural: [f32; N]) -> [f32; N] {
    let mut sorted = natural;
    sorted.sort_by(f32::total_cmp);
    let mut remaining = available;
    let mut cap = 0.0;
    for (index, natural) in sorted.into_iter().enumerate() {
        cap = remaining / (N - index) as f32;
        if natural > cap {
            break;
        }
        remaining -= natural;
    }
    natural.map(|natural| natural.min(cap))
}

/// `at` on the physical pixel grid, as near as it can be within `lo..=hi`:
/// rounded, or else rounded towards the range, or else clamped into a range
/// narrower than a pixel.
fn snap_within(at: f32, lo: f32, hi: f32, scale: f32) -> f32 {
    let hi = hi.max(lo);
    let snapped = crate::hairline::snap(at, scale);
    let snapped = if snapped < lo {
        (lo * scale).ceil() / scale
    } else if snapped > hi {
        (hi * scale).floor() / scale
    } else {
        snapped
    };
    snapped.clamp(lo, hi)
}

/// Widths come from the widgets' real layout, including font shaping and
/// padding; `scale` is physical pixels per logical one. `split` says the
/// center's halves are split around the midline, even when one is empty;
/// otherwise the center is centered whole.
fn placement(width: f32, natural: [f32; PARTS], scale: f32, split: bool) -> Placement {
    let wanted = regions_of(natural);
    let count = wanted.iter().filter(|&&width| width > 0.0).count();
    let gap = spacing(GAP, width, count);
    let available = (width - gap * count.saturating_sub(1) as f32).max(0.0);
    let [left, center, right] = share(available, wanted);
    let halves = [natural[1], natural[2]];
    let both = halves.iter().all(|&half| half > 0.0);
    let inner = spacing(ISLAND_GAP, center, if both { 2 } else { 1 });
    // Only a capped center shares: sharing a fitting one could round a half
    // a hair under its natural width, which costs it a second layout pass.
    let [start, end] = if center < wanted[1] {
        share((center - inner).max(0.0), halves)
    } else {
        halves
    };
    let lo = if left > 0.0 { left + gap } else { 0.0 };
    let hi = width - right - if right > 0.0 { gap } else { 0.0 };
    // Where the center's left edge goes when nothing is in its way: a split
    // center's gap on the midline, with the start half before it and the end
    // half after, either of them perhaps empty; a whole one around it.
    let mid = width / 2.0;
    let half_gap = if both { inner } else { ISLAND_GAP } / 2.0;
    let ideal = match (split, start > 0.0) {
        (true, true) => mid - half_gap - start,
        (true, false) => mid + half_gap,
        (false, _) => mid - (start + inner + end) / 2.0,
    };
    // Then the pair moves into the free space, together, when that would
    // overlap an edge region. Floating point summation can leave the two
    // edges a fraction apart when all three regions exactly fill the bar;
    // never give clamp reversed bounds.
    let x = ideal.clamp(lo, (hi - start - inner - end).max(lo));
    // Both of the gap's edges land on physical pixels, wherever the pair is:
    // on an odd-width output the midline is half a pixel, at a fractional
    // scale the gap is not a whole number of pixels, and against an edge
    // region the pair sits wherever its fractional width ends. Each edge
    // moves under a pixel and never into a neighbour, so the gap stays within
    // a pixel of its width. The regions' origin is the bar's padding, a whole
    // pixel at common scales.
    let edge = snap_within(x + start, lo + start, hi - inner - end, scale);
    let end_x = match both {
        // From where the edge would be, not from the snapped start edge: the
        // same point the end half snaps from when the start half is empty, so
        // the end half does not move a pixel as the start half comes and goes.
        // Never more than half a pixel nearer the start edge than the gap,
        // which a free pair never is, so one pushed away from an edge region
        // keeps its gap too.
        true => snap_within(
            x + start + inner,
            // Less a hair, for the free pair whose gap rounds to exactly
            // that, so float error cannot push it a pixel over.
            edge + inner - 0.5 / scale - 1e-3,
            hi - end,
            scale,
        ),
        false => edge,
    };
    Placement {
        x: [0.0, edge - start, end_x, (width - right).max(0.0)],
        widths: [left, start, end, right],
    }
}

impl Widget<Message, Theme, Renderer> for Regions<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Sent>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Sent::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = limits.resolve(Length::Fill, Length::Fixed(self.height), Size::ZERO);
        // Horizontal scrollables measure their contents without compressing
        // them, so a long region cannot disguise itself as one that fits.
        let measure = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, size.height));
        let mut nodes: Vec<_> = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .map(|(child, state)| child.as_widget_mut().layout(state, renderer, &measure))
            .collect();
        // Every cell has just been laid out at its natural width, folded ones
        // included, so this is the one moment the fold can be decided from
        // real widths. The constrained pass below may shrink some of them.
        if let Some(fold) = &self.fold {
            debug_assert!(
                {
                    let shown = regions_of(std::array::from_fn(|index| nodes[index].size().width));
                    let count = shown.iter().filter(|width| **width > 0.0).count();
                    let measured = shown.iter().sum::<f32>() + GAP * count.saturating_sub(1) as f32;
                    (fold.required_now() - measured).abs() < 0.5
                },
                "the overflow width model disagrees with the laid-out regions"
            );
            tree.state
                .downcast_ref::<Sent>()
                .offer(fold, fold.decide(size.width));
        }
        nodes.truncate(PARTS);
        let natural = std::array::from_fn(|index| nodes[index].size().width);
        let placement = placement(size.width, natural, self.scale, self.split);
        for (index, ((child, state), node)) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(&mut nodes)
            .enumerate()
        {
            if placement.widths[index] < natural[index] {
                *node = child.as_widget_mut().layout(
                    state,
                    renderer,
                    &layout::Limits::new(
                        Size::ZERO,
                        Size::new(placement.widths[index], size.height),
                    ),
                );
            }
            node.move_to_mut(Point::new(
                placement.x[index],
                (size.height - node.size().height) / 2.0,
            ));
        }
        layout::Node::with_children(size, nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((child, state), bounds) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                child.as_widget_mut().operate(
                    state,
                    bounds.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    operation,
                );
            }
        });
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
        for (index, ((child, state), bounds)) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .enumerate()
        {
            self.captures[index].set(false);
            child.as_widget_mut().update(
                state,
                event,
                bounds.with_virtual_offset(layout.virtual_offset()),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            // Ordinary wheels reveal overflowing passive content too. Module
            // wheel bindings get first refusal, so volume/brightness gestures
            // keep their normal meaning. Horizontal gestures remain native.
            if !self.captures[index].get()
                && cursor.is_over(bounds.bounds())
                && bounds
                    .children()
                    .next()
                    .is_some_and(|content| content.bounds().width > bounds.bounds().width)
            {
                let delta = match event {
                    Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Lines { x: 0.0, y },
                    }) => Some(mouse::ScrollDelta::Lines {
                        x: if anchored_end(index) { -*y } else { *y },
                        y: 0.0,
                    }),
                    Event::Mouse(mouse::Event::WheelScrolled {
                        delta: mouse::ScrollDelta::Pixels { x: 0.0, y },
                    }) => Some(mouse::ScrollDelta::Pixels {
                        x: if anchored_end(index) { -*y } else { *y },
                        y: 0.0,
                    }),
                    _ => None,
                };
                if let Some(delta) = delta {
                    // The native wrapper may have captured the unmoved original
                    // wheel. Give the remapped event a fresh capture status.
                    let mut messages = Vec::new();
                    let mut remapped = Shell::new(&mut messages);
                    child.as_widget_mut().update(
                        state,
                        &Event::Mouse(mouse::Event::WheelScrolled { delta }),
                        bounds.with_virtual_offset(layout.virtual_offset()),
                        cursor,
                        renderer,
                        clipboard,
                        &mut remapped,
                        viewport,
                    );
                    shell.merge(remapped, |message| message);
                }
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((child, state), bounds)| {
                child.as_widget().mouse_interaction(
                    state,
                    bounds.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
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
        for ((child, state), bounds) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
        {
            child.as_widget().draw(
                state,
                renderer,
                theme,
                style,
                bounds.with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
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
        overlay::from_children(
            &mut self.children[..PARTS],
            tree,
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

    fn button(width: f32, message: Message) -> Element<'static, Message> {
        widget::button::custom(
            widget::space::horizontal()
                .width(Length::Fixed(width))
                .height(Length::Fixed(24.0)),
        )
        .padding(0)
        .on_press(message)
        .into()
    }

    /// A center half with nothing in it: the whole center is the other one.
    fn none() -> Element<'static, Message> {
        widget::Row::new().into()
    }

    fn dispatch(
        content: &mut Element<'_, Message>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
        event: &Event,
        position: Point,
        messages: &mut Vec<Message>,
    ) {
        content.as_widget_mut().update(
            tree,
            event,
            Layout::new(node),
            mouse::Cursor::Available(position),
            renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut Shell::new(messages),
            &Rectangle::new(Point::ORIGIN, node.size()),
        );
    }

    /// The bar's own shape in miniature: each cell probed, the folded ones
    /// measured off-screen, and the plan sent once, when it changes.
    #[test]
    fn layout_measures_every_cell_and_reports_a_changed_fold_once() {
        use crate::modules::ModuleId;
        use crate::overflow::{Fold, Reporter, Slot, Spacing};
        use crate::theme::Island;

        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let (reporter, mut plans) = Reporter::channel();
        let surface = cosmic::iced::window::Id::unique();
        let spacing = Spacing {
            island: ISLAND_GAP,
            hairline: 1.0,
            region: GAP,
        };
        // Left: launcher 40. Right: tray 30 and volume 50 as two islands, and
        // the `⋯` cell (20) measured off-screen: 40 + 6 + 30 + 6 + 50 = 132.
        let cells = [
            (0, ModuleId::Launcher, 9, 40.0),
            (3, ModuleId::Tray, 1, 30.0),
            (3, ModuleId::Volume, 7, 50.0),
        ];
        let build = |current: &'static [ModuleId], width: f32| {
            let mut fold = Fold::new(current, 4, spacing);
            fold.report = Some((reporter.clone(), surface));
            let mut rows: [Vec<Element<'static, Message>>; PARTS] = Default::default();
            for (part, id, priority, cell) in cells {
                let slot = fold
                    .slot(Slot {
                        part,
                        id,
                        island: Island::Start,
                        priority,
                        after: None,
                    })
                    .unwrap();
                let probe = fold.probe(slot, button(cell, Message::ClosePopup));
                match current.contains(&id) {
                    true => fold.hide(probe),
                    false => rows[part as usize].push(probe),
                }
            }
            let slot = fold
                .slot(Slot {
                    part: 3,
                    id: ModuleId::Overflow,
                    island: Island::Start,
                    priority: u8::MAX,
                    after: None,
                })
                .unwrap();
            let overflow = fold.probe(slot, button(20.0, Message::ClosePopup));
            match current.is_empty() {
                true => fold.hide(overflow),
                false => rows[3].insert(0, overflow),
            }
            let rows =
                rows.map(|cells| widget::Row::with_children(cells).spacing(ISLAND_GAP).into());
            let mut content = folding(rows, 24.0, 1.0, false, fold);
            let mut tree = Tree::new(&content);
            let node = content.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 24.0)),
            );
            // The layout repeats before the bar applies anything, as it does
            // when another message lands first.
            let _ = content.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 24.0)),
            );
            node
        };

        let _ = build(&[], 200.0);
        assert!(plans.try_recv().is_err(), "a fitting bar sends nothing");
        let _ = build(&[], 125.0);
        assert_eq!(plans.try_recv().unwrap(), (surface, vec![ModuleId::Tray]));
        assert!(plans.try_recv().is_err(), "the same plan goes once");
        // Folded: 40 + 6 + 20 + 6 + 50 = 122 fits in 125, and the tray is
        // measured off-screen: not drawn, not in the layout.
        let node = build(&[ModuleId::Tray], 125.0);
        assert!(plans.try_recv().is_err());
        assert_eq!(node.children().len(), PARTS);
        assert_eq!(node.children()[3].size().width, 76.0);
        // Room for the tray but not the slack keeps it folded; with the
        // slack it comes back.
        let _ = build(&[ModuleId::Tray], 140.0);
        assert!(plans.try_recv().is_err());
        let _ = build(&[ModuleId::Tray], 132.0 + crate::overflow::SLACK);
        assert_eq!(plans.try_recv().unwrap(), (surface, vec![]));
    }

    #[test]
    fn split_takes_the_boundary_nearest_the_middle_by_count() {
        assert_eq!([0, 1, 2, 3, 4, 5].map(split), [0, 0, 1, 1, 2, 2]);
    }

    #[test]
    fn center_stays_at_output_midpoint_when_it_fits() {
        let plan = placement(1000.0, [100.0, 200.0, 0.0, 250.0], 1.0, false);
        assert_eq!(plan.x, [0.0, 400.0, 600.0, 750.0]);
        assert_eq!(plan.widths, [100.0, 200.0, 0.0, 250.0]);
        // A center that is all end half centers the same way.
        let plan = placement(1000.0, [100.0, 0.0, 200.0, 250.0], 1.0, false);
        assert_eq!(plan.x, [0.0, 400.0, 400.0, 750.0]);
    }

    #[test]
    fn gap_between_center_halves_sits_on_the_midline() {
        let plan = placement(1000.0, [100.0, 150.0, 80.0, 250.0], 1.0, true);
        assert_eq!(plan.x, [0.0, 347.0, 503.0, 750.0]);
        assert_eq!(plan.widths, [100.0, 150.0, 80.0, 250.0]);
    }

    #[test]
    fn gap_edge_lands_on_the_pixel_grid_beside_a_half_pixel_midline() {
        // 1001 / 2 - 3 = 497.5: the gap's edges move half a pixel right.
        let plan = placement(1001.0, [100.0, 150.0, 80.0, 250.0], 1.0, true);
        assert_eq!(plan.x, [0.0, 348.0, 504.0, 751.0]);
        let on_grid = |at: f32, scale: f32| ((at * scale) - (at * scale).round()).abs() < 1e-3;
        for scale in [1.25, 1.5, 1.75, 5.0 / 3.0, 2.0] {
            // Free, and pushed against either edge region by a fractional
            // width.
            for natural in [
                [100.0, 150.3, 80.0, 250.0],
                [400.3, 150.3, 80.0, 250.0],
                [100.0, 150.3, 80.0, 450.3],
            ] {
                let plan = placement(1001.0, natural, scale, true);
                let start_edge = plan.x[1] + plan.widths[1];
                assert!(on_grid(start_edge, scale), "{scale} {natural:?}");
                assert!(on_grid(plan.x[2], scale), "{scale} {natural:?}");
                let gap = plan.x[2] - start_edge;
                assert!((gap - ISLAND_GAP).abs() < 1.0 / scale, "{scale} {gap}");
            }
        }
    }

    #[test]
    fn a_center_half_changing_width_never_moves_the_other() {
        // Up to the edge regions, each half grows away from the midline.
        for start in [1.0, 150.0, 391.0] {
            let plan = placement(1000.0, [100.0, start, 80.0, 250.0], 1.0, true);
            assert_eq!(plan.x[1] + plan.widths[1], 497.0);
            assert_eq!(plan.x[2], 503.0);
        }
        for end in [1.0, 80.0, 241.0] {
            let plan = placement(1000.0, [100.0, 150.0, end, 250.0], 1.0, true);
            assert_eq!(plan.x[1], 347.0);
            assert_eq!(plan.x[2], 503.0);
        }
    }

    #[test]
    fn an_empty_half_keeps_the_other_beside_the_midline() {
        // The start half's module hides or folds: the end half stays put.
        let plan = placement(1000.0, [100.0, 0.0, 80.0, 250.0], 1.0, true);
        assert_eq!(plan.x[2], 503.0);
        // And the other way round.
        let plan = placement(1000.0, [100.0, 150.0, 0.0, 250.0], 1.0, true);
        assert_eq!(plan.x[1], 347.0);
        // To the pixel, at scales where the gap is not a whole number of
        // them.
        for scale in [1.25, 1.5, 1.75, 2.0] {
            for width in [1000.0, 1001.0, 1920.0 / scale, 2561.0 / scale] {
                let at = |natural| placement(width, natural, scale, true);
                let both = at([100.0, 150.0, 80.0, 250.0]);
                assert_eq!(at([100.0, 0.0, 80.0, 250.0]).x[2], both.x[2]);
                let start_edge = |plan: Placement| plan.x[1] + plan.widths[1];
                assert_eq!(start_edge(at([100.0, 150.0, 0.0, 250.0])), start_edge(both));
            }
        }
    }

    #[test]
    fn a_half_too_wide_for_its_side_moves_the_pair_into_the_free_space() {
        let plan = placement(1000.0, [300.0, 300.0, 80.0, 100.0], 1.0, true);
        assert_eq!(plan.x, [0.0, 306.0, 612.0, 900.0]);
        assert_eq!(plan.widths, [300.0, 300.0, 80.0, 100.0]);
        let mirror = placement(1000.0, [100.0, 80.0, 300.0, 300.0], 1.0, true);
        assert_eq!(mirror.x, [0.0, 308.0, 394.0, 700.0]);
    }

    #[test]
    fn asymmetric_edges_shift_center_without_shrinking_content_that_fits() {
        let plan = placement(952.0, [60.0, 200.0, 0.0, 600.0], 1.0, false);
        assert_eq!(plan.x, [0.0, 146.0, 346.0, 352.0]);
        assert_eq!(plan.widths, [60.0, 200.0, 0.0, 600.0]);
        let mirror = placement(952.0, [600.0, 200.0, 0.0, 60.0], 1.0, false);
        assert_eq!(mirror.x, [0.0, 606.0, 806.0, 892.0]);
    }

    #[test]
    fn capped_center_shares_its_width_between_halves() {
        // 600 - 2 * 6 = 588 shared: the left keeps 50, the center and right
        // split 538, and the center's halves split its 269 less the gap.
        let plan = placement(600.0, [50.0, 300.0, 300.0, 800.0], 1.0, true);
        assert_eq!(plan.widths, [50.0, 131.5, 131.5, 269.0]);
        // The halves fill the space exactly, so snapping the end half's
        // edge onto a pixel narrows the gap by half a pixel.
        assert_eq!(plan.x, [0.0, 56.0, 193.0, 331.0]);
        let plan = placement(600.0, [50.0, 20.0, 600.0, 800.0], 1.0, true);
        assert_eq!(plan.widths, [50.0, 20.0, 243.0, 269.0]);
        assert_eq!(plan.x, [0.0, 56.0, 82.0, 331.0]);
    }

    #[test]
    fn overflow_preserves_small_regions_and_caps_larger_regions_without_overlap() {
        let plan = placement(600.0, [50.0, 400.0, 0.0, 800.0], 1.0, false);
        assert_eq!(plan.widths, [50.0, 269.0, 0.0, 269.0]);
        assert_eq!(plan.x, [0.0, 56.0, 325.0, 331.0]);
        for (width, scale) in [0.0, 1.0, 4.0, 12.0, 50.0, 200.0, 1201.0]
            .into_iter()
            .flat_map(|width| [1.0, 1.25, 1.5, 2.0].map(|scale| (width, scale)))
        {
            for (natural, split) in [
                ([0.0, 0.0, 0.0, 0.0], false),
                ([0.0, 0.0, 0.0, 0.0], true),
                ([200.0, 0.0, 0.0, 400.0], false),
                ([200.0, 0.0, 0.0, 400.0], true),
                ([0.0, 200.0, 0.0, 400.0], false),
                ([0.0, 200.0, 0.0, 400.0], true),
                ([200.0, 400.0, 0.0, 0.0], false),
                ([200.0, 400.0, 0.0, 0.0], true),
                ([200.0, 400.0, 0.0, 800.0], false),
                ([200.0, 400.0, 0.0, 800.0], true),
                ([0.0, 100.0, 300.0, 0.0], false),
                ([0.0, 100.0, 300.0, 0.0], true),
                ([200.0, 30.0, 400.0, 800.0], false),
                ([200.0, 30.0, 400.0, 800.0], true),
                ([800.0, 400.0, 30.0, 200.0], false),
                ([800.0, 400.0, 30.0, 200.0], true),
            ] {
                let plan = placement(width, natural, scale, split);
                for i in 0..PARTS {
                    assert!(plan.x[i] >= 0.0);
                    assert!(plan.widths[i] <= natural[i]);
                    assert!(plan.x[i] + plan.widths[i] <= width + 0.001);
                    for j in i + 1..PARTS {
                        if plan.widths[i] > 0.0 && plan.widths[j] > 0.0 {
                            assert!(plan.x[i] + plan.widths[i] <= plan.x[j] + 0.001);
                        }
                    }
                }
                // The halves stay one island gap apart, give or take the
                // pixel snapping, or less on a bar too narrow for even that.
                if plan.widths[1] > 0.0 && plan.widths[2] > 0.0 {
                    let gap = plan.x[2] - plan.x[1] - plan.widths[1];
                    assert!((0.0..ISLAND_GAP + 1.0 / scale).contains(&gap), "{gap}");
                }
            }
        }
    }

    #[test]
    fn measured_widget_preserves_right_click_target_when_center_shifts_left() {
        let mut content = regions(
            [
                button(60.0, Message::ClosePopup),
                button(200.0, Message::Control(crate::control::Command::Reload)),
                none(),
                button(600.0, Message::Control(crate::control::Command::Close)),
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
            &layout::Limits::new(Size::ZERO, Size::new(952.0, 24.0)),
        );
        let children: Vec<_> = Layout::new(&node)
            .children()
            .map(|layout| layout.bounds())
            .collect();
        assert_eq!(children[1].x, 146.0);
        assert_eq!(children[1].width, 200.0);
        assert_eq!(children[3].x, 352.0);
        let mut messages = Vec::new();
        // The old Stack painted the center over this part of the right region.
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(400.0, 10.0),
                &mut messages,
            );
        }
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages[0],
            Message::Control(crate::control::Command::Close)
        ));
    }

    #[test]
    fn measured_widget_puts_the_center_gap_on_the_midline() {
        let mut content = regions(
            [
                button(100.0, Message::ClosePopup),
                button(150.0, Message::ClosePopup),
                button(80.0, Message::ClosePopup),
                button(250.0, Message::ClosePopup),
            ],
            24.0,
            1.0,
            true,
        );
        let mut tree = Tree::new(&content);
        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1000.0, 24.0)),
        );
        let x: Vec<_> = node.children().iter().map(|node| node.bounds().x).collect();
        assert_eq!(x, [0.0, 347.0, 503.0, 750.0]);
    }

    #[test]
    fn capped_start_half_keeps_the_end_beside_the_gap_in_view() {
        let start = widget::Row::new()
            .push(button(100.0, Message::ClosePopup))
            .push(button(
                100.0,
                Message::Control(crate::control::Command::Reload),
            ))
            .into();
        let mut content = regions(
            [
                none(),
                start,
                button(50.0, Message::Control(crate::control::Command::Close)),
                none(),
            ],
            24.0,
            1.0,
            true,
        );
        let mut tree = Tree::new(&content);
        let renderer = Renderer::new(cosmic::iced::Font::DEFAULT, cosmic::iced::Pixels(16.0));
        let node = content.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(150.0, 24.0)),
        );
        // 150 less the gap, shared: the end half keeps its 50.
        let bounds: Vec<_> = node
            .children()
            .iter()
            .map(|node| (node.bounds().x, node.bounds().width))
            .collect();
        assert_eq!(bounds[1..3], [(0.0, 94.0), (100.0, 50.0)]);
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(90.0, 10.0),
                &mut messages,
            );
        }
        assert!(matches!(
            messages.as_slice(),
            [Message::Control(crate::control::Command::Reload)]
        ));
    }

    #[test]
    fn overflowing_region_clips_clicks_and_scrolls_to_hidden_controls() {
        let left = widget::Row::new()
            .push(button(200.0, Message::ClosePopup))
            .push(button(
                200.0,
                Message::Control(crate::control::Command::Reload),
            ))
            .into();
        let mut content = regions(
            [
                left,
                button(50.0, Message::Control(crate::control::Command::Close)),
                none(),
                button(
                    50.0,
                    Message::Control(crate::control::Command::BrightnessMode(None)),
                ),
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
        assert_eq!(node.children()[0].size().width, 88.0);
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(110.0, 10.0),
                &mut messages,
            );
        }
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages[0],
            Message::Control(crate::control::Command::Close)
        ));
        messages.clear();
        dispatch(
            &mut content,
            &mut tree,
            &node,
            &renderer,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: -400.0, y: 0.0 },
            }),
            Point::new(20.0, 10.0),
            &mut messages,
        );
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(20.0, 10.0),
                &mut messages,
            );
        }
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages[0],
            Message::Control(crate::control::Command::Reload)
        ));
    }

    #[test]
    fn ordinary_vertical_wheel_reveals_overflowing_passive_controls() {
        let left = widget::Row::new()
            .push(button(200.0, Message::ClosePopup))
            .push(button(
                200.0,
                Message::Control(crate::control::Command::Reload),
            ))
            .into();
        let mut content = regions(
            [
                left,
                button(50.0, Message::ClosePopup),
                none(),
                button(50.0, Message::ClosePopup),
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
        let mut messages = Vec::new();
        dispatch(
            &mut content,
            &mut tree,
            &node,
            &renderer,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -400.0 },
            }),
            Point::new(20.0, 10.0),
            &mut messages,
        );
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(20.0, 10.0),
                &mut messages,
            );
        }
        assert!(matches!(
            messages.as_slice(),
            [Message::Control(crate::control::Command::Reload)]
        ));
    }

    #[test]
    fn module_wheel_binding_keeps_its_own_action_without_scrolling() {
        let left = crate::modules::pointer::Pointer::new(
            widget::Row::new()
                .push(button(200.0, Message::ClosePopup))
                .push(button(
                    200.0,
                    Message::Control(crate::control::Command::Reload),
                ))
                .into(),
        )
        .on_wheel(|_| Message::Control(crate::control::Command::Close))
        .wrap();
        let mut content = regions(
            [
                left,
                button(50.0, Message::ClosePopup),
                none(),
                button(50.0, Message::ClosePopup),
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
        let mut messages = Vec::new();
        dispatch(
            &mut content,
            &mut tree,
            &node,
            &renderer,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -10.0 },
            }),
            Point::new(20.0, 10.0),
            &mut messages,
        );
        assert!(matches!(
            messages.as_slice(),
            [Message::Control(crate::control::Command::Close)]
        ));
        messages.clear();
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            dispatch(
                &mut content,
                &mut tree,
                &node,
                &renderer,
                &event,
                Point::new(20.0, 10.0),
                &mut messages,
            );
        }
        assert!(matches!(messages.as_slice(), [Message::ClosePopup]));
    }
}
