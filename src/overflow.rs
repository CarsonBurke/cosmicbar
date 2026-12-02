//! Narrow outputs: fold the least important cells into one `⋯` cell.
//!
//! Every placed cell has an overflow priority. When the three regions do not
//! fit the bar, cells fold away lowest priority first, one at a time, until
//! the rest fit; the `⋯` cell counts them and its popup lists them, each row
//! opening that cell's own popup. Region scrolling (see [`crate::regions`])
//! is left for a bar too narrow even with everything folded.
//!
//! The decision is made where the widths are known: in the regions widget's
//! layout, from each cell's real laid-out width, including the cells already
//! folded, which are laid out but never drawn. Layout cannot change what the
//! view built, so a new plan travels back to the bar as a message, like the
//! tracker's rectangles, and the next frame draws it. A plan is only sent
//! when it differs from the one on screen, so a bar whose fold is settled
//! costs no messages at all.
//!
//! Folding is a step function of widths that move: a clock's digits, a track
//! title, a window opening. Unfolding therefore waits for [`SLACK`] pixels to
//! spare beyond what the cell needs, so a width wobbling around the edge does
//! not fold and unfold the same cell on every change.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cosmic::iced::advanced::widget::{Operation, Tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::futures::{SinkExt, StreamExt, channel::mpsc};
use cosmic::iced::window::Id as SurfaceId;
use cosmic::iced::{Alignment, Event, Length, Rectangle, Size, Subscription, Vector};
use cosmic::{Element, Renderer, Theme, widget};

use crate::bar::Message;
use crate::config::Config;
use crate::modules::{Ctx, ModuleId};
use crate::theme::Island;

/// Spare width a folded cell must leave before it comes back, in logical
/// pixels. More than a reading's digits can move (those are reserved anyway,
/// see [`crate::reserve`]) and less than the narrowest cell, an icon and its
/// padding, so a bar that gains a cell's worth of room does unfold it.
pub const SLACK: f32 = 24.0;

/// Measured widths sum to the pixel only up to float rounding.
const EPSILON: f32 = 0.5;

/// nf-md-dots_horizontal.
const GLYPH: &str = "\u{f01d8}";

/// Where a cell sits in the fold order: lower folds first. The cells folded
/// first are the ones with a popup worth opening and little to read at a
/// glance (the tray, updates, what is playing); the ones folded last are
/// either read without a click (the clock, the battery) or a control you
/// reach for without looking (power, the launcher, volume). Within one
/// priority the cell placed further right folds first, so a region gives up
/// its outer end before its inner one.
pub fn default_priority(id: ModuleId) -> u8 {
    match id {
        ModuleId::Tray => 1,
        ModuleId::Mpris | ModuleId::Updates => 2,
        ModuleId::IdleInhibitor | ModuleId::Extension(_) => 3,
        ModuleId::Cpu | ModuleId::Memory | ModuleId::Gpu => 4,
        ModuleId::Bluetooth => 5,
        ModuleId::Taskbar | ModuleId::Network | ModuleId::Brightness => 6,
        ModuleId::Volume | ModuleId::Notifications | ModuleId::Battery => 7,
        ModuleId::Date | ModuleId::Workspaces => 8,
        ModuleId::Time | ModuleId::Launcher | ModuleId::Power => 9,
        // The fold itself never folds; it is not in the fold order at all.
        ModuleId::Overflow => u8::MAX,
        // A group folds as a unit; see [`priority`].
        ModuleId::Group(_) => 9,
    }
}

/// `id`'s priority, from the config's `[overflow_priority]` table when it
/// names it. A group folds as one cell: under its own `group:<name>` key, or
/// else as late as its most important member would.
pub fn priority(config: &Config, id: ModuleId) -> u8 {
    config
        .overflow_priority
        .get(&id)
        .copied()
        .unwrap_or_else(|| match config.members(id) {
            [] => default_priority(id),
            members => members
                .iter()
                .map(|&member| priority(config, member))
                .max()
                .unwrap_or_default(),
        })
}

/// One cell the bar would draw, in bar order: left to right, part by part.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    /// Which of [`crate::regions`]' parts it is drawn in: 0 the left region,
    /// 1 and 2 the center's start and end halves, 3 the right region.
    pub part: u8,
    pub id: ModuleId,
    pub island: Island,
    pub priority: u8,
    /// Welds onto the island before it exactly when the cell drawn right
    /// before it is this one: how a group holding the `⋯` cell shares its
    /// pill with it while it shows, and opens its own when it does not.
    pub after: Option<ModuleId>,
}

/// What separates two cells, as [`crate::bar`] lays a region out.
#[derive(Debug, Clone, Copy)]
pub struct Spacing {
    /// Between two islands of one region.
    pub island: f32,
    /// Between two cells welded into one island: the hairline.
    pub hairline: f32,
    /// Between two regions.
    pub region: f32,
}

/// The cells to fold, in the order they fold: lowest priority first, and the
/// one placed further right first among equals. A module placed twice is one
/// entry: folding is by module, as the view applies it.
fn fold_order(slots: &[Slot]) -> Vec<ModuleId> {
    let mut indices: Vec<usize> = (0..slots.len())
        .filter(|&index| slots[index].id != ModuleId::Overflow)
        .collect();
    indices.sort_by_key(|&index| (slots[index].priority, std::cmp::Reverse(index)));
    let mut order: Vec<ModuleId> = Vec::with_capacity(indices.len());
    for index in indices {
        if !order.contains(&slots[index].id) {
            order.push(slots[index].id);
        }
    }
    order
}

/// Width the regions need with the first `folded` entries of the fold order
/// gone; the `⋯` cell is present exactly when something is folded.
fn required(
    slots: &[Slot],
    widths: &[f32],
    rank: &[usize],
    folded: usize,
    spacing: Spacing,
) -> f32 {
    width(slots, widths, spacing, |index| match slots[index].id {
        ModuleId::Overflow => folded > 0,
        _ => rank[index] >= folded,
    })
}

/// Width of the cells `shown` keeps, laid out the way the bar lays them out:
/// islands spaced apart, the cells of one island split by a hairline, the
/// center's two halves an island gap apart, and the non-empty regions by their
/// own gap. No island spans the center's halves: each half opens its own.
fn width(slots: &[Slot], widths: &[f32], spacing: Spacing, shown: impl Fn(usize) -> bool) -> f32 {
    let parts: [Option<f32>; 4] = std::array::from_fn(|part| {
        let mut width = None;
        let mut open = None;
        let mut last = None;
        for (index, slot) in slots.iter().enumerate() {
            if usize::from(slot.part) != part || !shown(index) {
                continue;
            }
            let joins =
                slot.after.is_some_and(|after| last == Some(after)) || slot.island.joins(open);
            last = Some(slot.id);
            let gap = match joins {
                true => spacing.hairline,
                false => spacing.island,
            };
            if !joins {
                open = Some(slot.island.opened());
            }
            width = Some(width.map_or(0.0, |width| width + gap) + widths[index]);
        }
        width
    });
    let [left, start, end, right] = parts;
    let center = match (start, end) {
        (Some(start), Some(end)) => Some(start + spacing.island + end),
        (start, end) => start.or(end),
    };
    let regions = [left, center, right].into_iter().flatten();
    let (count, total) = regions.fold((0usize, 0.0), |(count, total), width| {
        (count + 1, total + width)
    });
    total + spacing.region * count.saturating_sub(1) as f32
}

/// The cells to fold so the bar fits `available`, given the ones folded now.
///
/// Folding more happens as soon as the bar does not fit: overflowing is the
/// thing being avoided. Folding less waits for [`SLACK`] to spare, and the
/// cells come back in the reverse of the order they left. A bar that cannot
/// fit even with everything folded folds everything, and scrolls.
pub fn decide(
    slots: &[Slot],
    widths: &[f32],
    available: f32,
    current: &[ModuleId],
    spacing: Spacing,
) -> Vec<ModuleId> {
    let mut order = fold_order(slots);
    // Each slot's place in the fold order; the `⋯` cell is never folded.
    let rank: Vec<usize> = slots
        .iter()
        .map(|slot| {
            order
                .iter()
                .position(|id| *id == slot.id)
                .unwrap_or(usize::MAX)
        })
        .collect();
    // What is folded now, as a prefix of the order. A set that is not one (the
    // priorities were just edited) counts up to its deepest member, so a
    // config change never unfolds anything without room for it.
    let now = order
        .iter()
        .rposition(|id| current.contains(id))
        .map_or(0, |at| at + 1);
    let fits = |folded: usize, slack: f32| {
        required(slots, widths, &rank, folded, spacing) + slack <= available + EPSILON
    };
    let folded = if !fits(now, 0.0) {
        (now + 1..=order.len())
            .find(|&folded| fits(folded, 0.0))
            .unwrap_or(order.len())
    } else {
        (0..now).find(|&folded| fits(folded, SLACK)).unwrap_or(now)
    };
    order.truncate(folded);
    order
}

/// What one bar frame folds, and what it needs to decide the next fold.
///
/// Built by the bar while it lays out its regions: each cell is registered as
/// a [`Slot`], wrapped in a probe that records its laid-out width, and either
/// placed in its region or, when folded, kept here to be measured but never
/// drawn.
pub struct Fold<'a> {
    /// Folded now, as the bar last applied it.
    pub current: &'a [ModuleId],
    pub slots: Vec<Slot>,
    pub widths: Rc<[Cell<f32>]>,
    /// Folded cells, and the `⋯` cell while nothing is folded: laid out so
    /// their widths are known, never drawn and never given events.
    pub hidden: Vec<Element<'a, Message>>,
    pub spacing: Spacing,
    /// Where a new plan goes, once the subscription has started.
    pub report: Option<(Reporter, SurfaceId)>,
}

impl<'a> Fold<'a> {
    /// `capacity` is the most cells this frame can place.
    pub fn new(current: &'a [ModuleId], capacity: usize, spacing: Spacing) -> Self {
        Self {
            current,
            slots: Vec::with_capacity(capacity),
            widths: (0..capacity).map(|_| Cell::new(0.0)).collect(),
            hidden: Vec::new(),
            spacing,
            report: None,
        }
    }

    pub fn folded(&self, id: ModuleId) -> bool {
        self.current.contains(&id)
    }

    /// Register a cell; its width is recorded under the returned slot by
    /// [`Fold::probe`]. `None` once the frame has placed `capacity` cells.
    pub fn slot(&mut self, slot: Slot) -> Option<usize> {
        (self.slots.len() < self.widths.len()).then(|| {
            self.slots.push(slot);
            self.slots.len() - 1
        })
    }

    /// `cell`, recording its laid-out width under `slot`.
    pub fn probe(&self, slot: usize, cell: Element<'a, Message>) -> Element<'a, Message> {
        Element::new(Probe {
            content: cell,
            widths: self.widths.clone(),
            slot,
        })
    }

    /// Measure `cell` without drawing it.
    pub fn hide(&mut self, cell: Element<'a, Message>) {
        self.hidden.push(cell);
    }

    fn measured(&self) -> Vec<f32> {
        self.widths[..self.slots.len()]
            .iter()
            .map(Cell::get)
            .collect()
    }

    /// The plan for a bar `available` pixels wide, from the widths the probes
    /// just recorded.
    pub fn decide(&self, available: f32) -> Vec<ModuleId> {
        decide(
            &self.slots,
            &self.measured(),
            available,
            self.current,
            self.spacing,
        )
    }

    /// What the width model says the regions drawn this frame take, for a
    /// check against what they actually laid out to.
    pub fn required_now(&self) -> f32 {
        width(
            &self.slots,
            &self.measured(),
            self.spacing,
            |index| match self.slots[index].id {
                ModuleId::Overflow => !self.current.is_empty(),
                id => !self.current.contains(&id),
            },
        )
    }
}

/// Records the width its content lays out to. Otherwise invisible.
struct Probe<'a> {
    content: Element<'a, Message>,
    widths: Rc<[Cell<f32>]>,
    slot: usize,
}

impl Widget<Message, Theme, Renderer> for Probe<'_> {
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
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        self.widths[self.slot].set(node.size().width);
        node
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

/// The last plan a regions widget sent, so a layout repeated before the bar
/// has applied it does not send it again. Kept in the widget tree: it belongs
/// to one bar surface.
#[derive(Default)]
pub struct Sent(RefCell<Option<Vec<ModuleId>>>);

impl Sent {
    /// Send `plan` unless it is what the bar already draws or already sent.
    pub fn offer(&self, fold: &Fold<'_>, plan: Vec<ModuleId>) {
        let mut sent = self.0.borrow_mut();
        if plan == fold.current {
            *sent = None;
            return;
        }
        if sent.as_ref() == Some(&plan) {
            return;
        }
        if let Some((reporter, surface)) = &fold.report {
            let _ = reporter.sender.unbounded_send((*surface, plan.clone()));
            *sent = Some(plan);
        }
    }
}

#[derive(Debug, Clone)]
pub enum Update {
    Init(Reporter),
    Plan(SurfaceId, Vec<ModuleId>),
}

/// Carries a plan from layout, which cannot publish messages, to the bar.
#[derive(Debug, Clone)]
pub struct Reporter {
    sender: mpsc::UnboundedSender<(SurfaceId, Vec<ModuleId>)>,
}

#[cfg(test)]
impl Reporter {
    /// A reporter whose plans land in the returned receiver.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<(SurfaceId, Vec<ModuleId>)>) {
        let (sender, receiver) = mpsc::unbounded();
        (Self { sender }, receiver)
    }
}

/// Plans from every bar's layout, as messages. Idle until one is sent.
pub fn subscription() -> Subscription<Message> {
    Subscription::run(|| {
        cosmic::iced::stream::channel(4, async |mut output| {
            let (sender, mut plans) = mpsc::unbounded();
            if output
                .send(Message::Fold(Update::Init(Reporter { sender })))
                .await
                .is_err()
            {
                return;
            }
            while let Some((surface, plan)) = plans.next().await {
                if output
                    .send(Message::Fold(Update::Plan(surface, plan)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        })
    })
}

/// The `⋯` cell's content: the glyph and how many cells it holds. The count
/// keeps a two-digit width, so the cell does not move the bar as it changes.
pub fn cell<'a>(count: usize, ctx: &Ctx) -> Element<'a, Message> {
    let faint = cosmic::theme::Text::Color(ctx.palette.faint());
    widget::Row::new()
        .push(crate::theme::glyph_text(GLYPH, ctx.font_size).class(faint))
        .push(crate::theme::text_fixed(
            count.to_string(),
            "00",
            ctx.small(),
            faint,
        ))
        .spacing(2.0)
        .align_y(Alignment::Center)
        .into()
}

/// A folded cell's name in the `⋯` popup: its config name, read as words.
pub fn name(id: ModuleId) -> Cow<'static, str> {
    match id.name() {
        Cow::Borrowed(name) => match name.contains('_') {
            true => Cow::Owned(name.replace('_', " ")),
            false => Cow::Borrowed(name),
        },
        Cow::Owned(name) => Cow::Owned(
            name.strip_prefix("extension:")
                .map_or_else(|| name.clone(), str::to_owned),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACING: Spacing = Spacing {
        island: 6.0,
        hairline: 1.0,
        region: 6.0,
    };

    fn slot(part: u8, id: ModuleId, island: Island, priority: u8) -> Slot {
        Slot {
            part,
            id,
            island,
            priority,
            after: None,
        }
    }

    /// A launcher on the left, a clock in the middle, and on the right the `⋯`
    /// cell, a tray welded to a volume island, and power: 30 + 6 + 60 + 6 +
    /// (40 + 6 + 50 + 1 + 40 + 6 + 30) = 275 with nothing folded.
    fn bar() -> (Vec<Slot>, Vec<f32>) {
        let slots = vec![
            slot(0, ModuleId::Launcher, Island::Flat, 9),
            slot(1, ModuleId::Time, Island::Start, 9),
            slot(3, ModuleId::Overflow, Island::Start, u8::MAX),
            slot(3, ModuleId::Mpris, Island::Flat, 2),
            slot(3, ModuleId::Volume, Island::Start, 7),
            slot(3, ModuleId::Tray, Island::Join, 1),
            slot(3, ModuleId::Power, Island::Flat, 9),
        ];
        let widths = vec![30.0, 60.0, 24.0, 40.0, 50.0, 40.0, 30.0];
        (slots, widths)
    }

    fn rank(slots: &[Slot]) -> Vec<usize> {
        let order = fold_order(slots);
        slots
            .iter()
            .map(|slot| {
                order
                    .iter()
                    .position(|id| *id == slot.id)
                    .unwrap_or(usize::MAX)
            })
            .collect()
    }

    #[test]
    fn folds_lowest_priority_first_and_rightmost_among_equals() {
        let (slots, _) = bar();
        assert_eq!(
            fold_order(&slots),
            [
                ModuleId::Tray,
                ModuleId::Mpris,
                ModuleId::Volume,
                ModuleId::Power,
                ModuleId::Time,
                ModuleId::Launcher,
            ]
        );
    }

    #[test]
    fn required_width_follows_islands_hairlines_and_the_overflow_cell() {
        let (slots, widths) = bar();
        let rank = rank(&slots);
        assert_eq!(required(&slots, &widths, &rank, 0, SPACING), 275.0);
        // The tray goes with its hairline, and the `⋯` cell arrives with an
        // island gap: 275 - 40 - 1 + 24 + 6.
        assert_eq!(required(&slots, &widths, &rank, 1, SPACING), 264.0);
        // Then mpris and its gap.
        assert_eq!(required(&slots, &widths, &rank, 2, SPACING), 218.0);
        // An empty region takes no gap: with everything folded the bar is the
        // `⋯` cell alone.
        assert_eq!(required(&slots, &widths, &rank, 6, SPACING), 24.0);
    }

    #[test]
    fn no_island_spans_the_center_halves() {
        // The clock's island is configured to start the end half; with the
        // date folded the time cell opens its own there rather than weld onto
        // the start half's island: 30 + 6 + 30, then 6 to the right region.
        let slots = vec![
            slot(1, ModuleId::Cpu, Island::Start, 4),
            slot(2, ModuleId::Date, Island::Start, 1),
            slot(2, ModuleId::Time, Island::Join, 9),
            slot(3, ModuleId::Power, Island::Flat, 9),
        ];
        let widths = [30.0, 40.0, 30.0, 20.0];
        let rank = rank(&slots);
        assert_eq!(required(&slots, &widths, &rank, 0, SPACING), 133.0);
        assert_eq!(required(&slots, &widths, &rank, 1, SPACING), 92.0);
    }

    #[test]
    fn a_joined_cell_whose_island_folds_opens_its_own() {
        let slots = vec![
            slot(1, ModuleId::Network, Island::Start, 1),
            slot(1, ModuleId::Bluetooth, Island::Join, 5),
            slot(1, ModuleId::Updates, Island::Join, 5),
        ];
        let widths = [30.0, 30.0, 30.0];
        let rank = rank(&slots);
        assert_eq!(required(&slots, &widths, &rank, 0, SPACING), 92.0);
        // Bluetooth now opens the island and updates still joins it; the `⋯`
        // cell has no region of its own here, so only the network cell goes.
        assert_eq!(required(&slots, &widths, &rank, 1, SPACING), 61.0);
    }

    #[test]
    fn a_group_folds_as_one_and_shares_its_pill_with_the_overflow_cell() {
        let status = ModuleId::group("status");
        let slots = vec![
            slot(3, ModuleId::Mpris, Island::Start, 2),
            slot(3, ModuleId::Overflow, Island::Start, u8::MAX),
            // The members, each under the group's id: one in the fold order.
            Slot {
                after: Some(ModuleId::Overflow),
                ..slot(3, status, Island::Start, 7)
            },
            slot(3, status, Island::Join, 7),
            slot(3, ModuleId::Power, Island::Start, 9),
        ];
        let widths = [50.0, 20.0, 30.0, 40.0, 30.0];
        let rank = rank(&slots);
        assert_eq!(
            fold_order(&slots),
            [ModuleId::Mpris, status, ModuleId::Power]
        );
        // Nothing folded: no `⋯`, so the group opens its own pill:
        // 50 + 6 + 30 + 1 + 40 + 6 + 30.
        assert_eq!(required(&slots, &widths, &rank, 0, SPACING), 163.0);
        // The `⋯` cell welds onto the group's pill: 20 + 1 + 30 + 1 + 40 + 6 + 30.
        assert_eq!(required(&slots, &widths, &rank, 1, SPACING), 128.0);
        // The group gone, the `⋯` cell stands alone: 20 + 6 + 30.
        assert_eq!(required(&slots, &widths, &rank, 2, SPACING), 56.0);
    }

    #[test]
    fn nothing_folds_while_the_bar_fits() {
        let (slots, widths) = bar();
        assert!(decide(&slots, &widths, 275.0, &[], SPACING).is_empty());
        assert!(decide(&slots, &widths, 1000.0, &[], SPACING).is_empty());
    }

    #[test]
    fn folds_only_as_many_cells_as_it_takes() {
        let (slots, widths) = bar();
        assert_eq!(
            decide(&slots, &widths, 270.0, &[], SPACING),
            [ModuleId::Tray]
        );
        assert_eq!(
            decide(&slots, &widths, 250.0, &[], SPACING),
            [ModuleId::Tray, ModuleId::Mpris]
        );
        // Narrower than everything folded: fold everything, and scroll.
        assert_eq!(decide(&slots, &widths, 10.0, &[], SPACING).len(), 6);
    }

    #[test]
    fn unfolding_waits_for_slack_so_a_wobbling_width_does_not_thrash() {
        let (slots, mut widths) = bar();
        let folded = decide(&slots, &widths, 270.0, &[], SPACING);
        assert_eq!(folded, [ModuleId::Tray]);
        // The tray would fit again by a pixel: that is not enough to bring it
        // back, nor is anything short of the slack.
        widths[1] -= 6.0;
        assert_eq!(decide(&slots, &widths, 270.0, &folded, SPACING), folded);
        widths[1] -= SLACK - 6.0 - 1.0;
        assert_eq!(decide(&slots, &widths, 270.0, &folded, SPACING), folded);
        // Width growing back the same few pixels changes nothing either.
        widths[1] += SLACK - 1.0;
        assert_eq!(decide(&slots, &widths, 270.0, &folded, SPACING), folded);
        // A real loss of room folds further, at once.
        widths[1] += 20.0;
        assert_eq!(
            decide(&slots, &widths, 270.0, &folded, SPACING),
            [ModuleId::Tray, ModuleId::Mpris]
        );
    }

    #[test]
    fn room_to_spare_unfolds_in_reverse_order() {
        let (slots, widths) = bar();
        let folded = [ModuleId::Tray, ModuleId::Mpris, ModuleId::Volume];
        // 275 with nothing folded; plus the slack is when all of it comes back.
        assert!(decide(&slots, &widths, 275.0 + SLACK, &folded, SPACING).is_empty());
        // 264 with the tray folded: mpris and volume come back first.
        assert_eq!(
            decide(&slots, &widths, 264.0 + SLACK, &folded, SPACING),
            [ModuleId::Tray]
        );
    }

    #[test]
    fn a_fold_that_is_not_a_prefix_is_kept_up_to_its_deepest_cell() {
        let (slots, widths) = bar();
        // Volume folded alone, say before its priority was lowered: the plan
        // becomes the prefix that covers it, without needing room to grow.
        assert_eq!(
            decide(&slots, &widths, 230.0, &[ModuleId::Volume], SPACING),
            [ModuleId::Tray, ModuleId::Mpris, ModuleId::Volume]
        );
        // A folded module that is no longer drawn drops out of the plan.
        assert_eq!(
            decide(
                &slots,
                &widths,
                264.0,
                &[ModuleId::Tray, ModuleId::Battery],
                SPACING
            ),
            [ModuleId::Tray]
        );
    }

    #[test]
    fn names_read_as_words() {
        assert_eq!(name(ModuleId::IdleInhibitor), "idle inhibitor");
        assert_eq!(name(ModuleId::Tray), "tray");
        assert_eq!(name(ModuleId::extension("mlq")), "mlq");
    }
}
