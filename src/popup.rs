//! The shape every popup takes.
//!
//! A popup is a card, and a card is a stack of blocks: a header, then whatever
//! the module has to say, then a footer. One block is separated from the next by
//! a hairline that runs the full width of the card, and every block carries the
//! same inset — so the title of one popup sits exactly where the title of the
//! next one does, and a divider reads as a section boundary rather than as a
//! line floating inside a padded box.
//!
//! ```text
//! ┌──────────────────────────────┐
//! │ title                 chip   │  header block: what this popup is
//! ├──────────────────────────────┤
//! │ section                      │  a block: rows under a small label
//! │ row                    chip  │
//! ├──────────────────────────────┤
//! │ row                    chip ▌│  the list block: scrolls, scrollbar in
//! │ row                    chip ▌│  the card's own right padding
//! ├──────────────────────────────┤
//! │ status               chip    │  footer block: state and its verbs
//! └──────────────────────────────┘
//! ```
//!
//! Two properties are worth stating because they are the reason this module
//! exists rather than each popup padding a `Column` of its own:
//!
//! * **The header and footer do not scroll.** Only [`Card::list`] scrolls, so
//!   the thing that says *what you are looking at* and the thing that offers
//!   *what you can do about it* stay on screen however long the list is.
//! * **The scrollbar sits in the card's padding.** The list block is full
//!   bleed, and the scrollbar's own gutter is exactly [`PAD_X`] wide, so the
//!   thumb hugs the card edge and the text inside the list still lines up with
//!   the text in every other block. A scrollbar drawn inside the padding — the
//!   default, floating over the content — instead reads as a bar sitting on top
//!   of the rows, and covers whatever is on their right.

use std::borrow::Cow;

use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::time::Instant;
use cosmic::iced::widget::scrollable::{Direction, Scrollbar};
use cosmic::iced::{
    Alignment, Color, Event as IcedEvent, Length, Padding, Rectangle, Size, Vector, window,
};
use cosmic::widget;
use cosmic::{Apply, Element, Renderer, Theme};

use crate::bar::Message;
use crate::modules::{Ctx, ModuleId};
use crate::theme::{Emphasis, Palette};

/// Text, rows and columns in the popup's own message type: `cosmic::widget`'s
/// aliases default their theme parameter to iced's, not COSMIC's.
type Text<'a> = cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer>;
type Row<'a> = cosmic::widget::Row<'a, Message, cosmic::Theme>;
type Column<'a> = cosmic::widget::Column<'a, Message, cosmic::Theme>;

/// Inset from the card's edge to its text, horizontally and vertically. The
/// vertical one is smaller: a block of rows already carries [`GAP`] between its
/// own lines, and matching the horizontal inset on top of that leaves a header
/// looking like it is floating.
pub const PAD_X: f32 = 12.0;
pub const PAD_Y: f32 = 9.0;

/// Between two items inside one block: two rows of a list, a label and the rows
/// under it.
pub const GAP: f32 = 6.0;
/// Between the two lines of one item — a name and the detail under it. Tight
/// enough that the pair reads as one thing.
pub const LINE_GAP: f32 = 1.0;
/// Between an item's text and the action on its right, and between two actions.
pub const ROW_GAP: f32 = 8.0;

/// Where a list stops growing and starts scrolling. The compositor will not map
/// a popup taller than [`crate::bar::POPUP_MAX_HEIGHT`] at all, and a card that
/// tall is a wall of text regardless; this leaves room for a header, a footer
/// and the bar itself.
const LIST_HEIGHT: f32 = 420.0;

/// Scrollbar geometry. The thumb is slim and floats in the card's own right
/// inset: [`PAD_X`] wide, so a thumb [`THUMB`] wide sits [`THUMB_MARGIN`] clear
/// of the card's edge and never over a row's text.
const THUMB: f32 = 6.0;
const THUMB_MARGIN: f32 = (PAD_X - THUMB) / 2.0;

/// A popup card under construction. Blocks are drawn in the order they are
/// pushed, with a hairline between each pair.
#[derive(Default)]
pub struct Card<'a> {
    blocks: Vec<Block<'a>>,
}

enum Block<'a> {
    /// Padded on all four sides: the card's own inset.
    Padded(Element<'a, Message>),
    /// Full bleed and scrolling, with its content padded instead.
    List(Element<'a, Message>),
    /// Full bleed: another card, which pads its own blocks.
    Card(Element<'a, Message>),
}

impl<'a> Card<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// One block of content, inset from the card's edges and separated from the
    /// block above it by a hairline.
    ///
    /// The first block is the header and the last is the footer: there is no
    /// separate method for either, because a card that reads top to bottom is
    /// the whole convention and a method that could be called out of order
    /// would be the first thing to break it.
    pub fn block(mut self, content: impl Into<Element<'a, Message>>) -> Self {
        self.blocks.push(Block::Padded(content.into()));
        self
    }

    /// Same, but only when there is something to show.
    pub fn maybe(self, content: Option<impl Into<Element<'a, Message>>>) -> Self {
        match content {
            Some(content) => self.block(content),
            None => self,
        }
    }

    /// The block that scrolls. At most one per card, because two scroll regions
    /// in one 420px-wide panel is a scrollbar hunt, not a layout.
    ///
    /// The list is as tall as its content up to [`LIST_HEIGHT`] and scrolls
    /// past it, so three notifications open a three-notification card and three
    /// hundred open the same card with a thumb in it. Nothing here estimates a
    /// height: the scroll region shrinks to what its content laid out to, which
    /// is the one measurement that cannot disagree with what is drawn.
    pub fn list(mut self, content: impl Into<Element<'a, Message>>) -> Self {
        self.blocks.push(Block::List(content.into()));
        self
    }

    /// A whole built card as one block: a group's popup holds the expanded
    /// member's own card. It pads its own blocks, so it is not inset again,
    /// and the hairline above it is this card's like any other.
    pub fn card(mut self, card: Option<Element<'a, Message>>) -> Self {
        if let Some(card) = card {
            self.blocks.push(Block::Card(card));
        }
        self
    }

    pub fn build(self) -> Element<'a, Message> {
        self.build_with_width(Length::Fill)
    }

    /// Measure each block at its intrinsic width; dividers span the widest one.
    /// Unlike a normal fill card, this does not turn an autosize cap into a width.
    pub fn build_fit(self) -> Element<'a, Message> {
        self.build_with_width(Length::Shrink)
    }

    fn build_with_width(self, width: Length) -> Element<'a, Message> {
        let mut card = widget::Column::new();
        for (index, block) in self.blocks.into_iter().enumerate() {
            if index > 0 {
                card = card.push(widget::divider::horizontal::default());
            }
            card = card.push(match block {
                Block::Padded(content) => {
                    // Fill rows use the width measured from intrinsic blocks.
                    let block_width = if width == Length::Shrink {
                        content.as_widget().size().width
                    } else {
                        width
                    };
                    content
                        .apply(widget::container)
                        .padding(Padding {
                            top: PAD_Y,
                            right: PAD_X,
                            bottom: PAD_Y,
                            left: PAD_X,
                        })
                        .width(block_width)
                        .into()
                }
                Block::List(content) => scroll(content, LIST_HEIGHT),
                Block::Card(content) => content,
            });
        }
        // Pushing a Fill divider promotes the column's inferred width to Fill.
        // Apply the requested width last so fit cards measure their blocks.
        card.width(width).into()
    }
}

/// The list block: full bleed, its content inset like every other block, and
/// its scrollbar floating in the right inset.
///
/// The gutter is reserved by padding rather than by the scrollbar, because
/// iced only gives an embedded scrollbar layout space while it is *visible*: a
/// list short enough not to scroll would hand that width back to the content,
/// and a row's action chip would land against the card's edge - or past it,
/// since the popup surface is exactly as wide as the card. Padding is there
/// either way, so a list that grows past [`LIST_HEIGHT`] gains a thumb without
/// reflowing a single row.
///
/// `Length::Shrink` on the scrollable is what makes the card fit its content:
/// iced lays a vertical scrollable's content out with no height limit at all
/// and then resolves the scrollable itself against the limit it was given, so
/// the region is `min(content, max_height)` tall and scrolls exactly when that
/// cap bites. The cap has to arrive as a limit from outside, which is what the
/// wrapping container is for.
pub fn scroll<'a>(content: Element<'a, Message>, max_height: f32) -> Element<'a, Message> {
    content
        .apply(widget::container)
        .padding(Padding {
            top: PAD_Y,
            right: PAD_X,
            bottom: PAD_Y,
            left: PAD_X,
        })
        .width(Length::Fill)
        .apply(|content| scroll_bare(content.into(), max_height, Length::Fill, THUMB_MARGIN))
}

/// A whole card that scrolls once it is taller than `max_height`, and is
/// exactly as tall as its content until then: see [`scroll`]. The card pads
/// its own blocks, so the thumb floats in their right inset as it does in a
/// list.
///
/// The region is as wide as the card asks to be. A [`Card::build_fit`] card
/// is `Shrink`, and a `Fill` region around it would stretch the popup surface
/// to the widest the bar allows and leave the card's background running on
/// past its last block.
///
/// The card's corners are rounded and its scroll region is not, so a rail
/// running the region's full height would carry the thumb out past where the
/// card's edge starts to curve, drawn over its border. `corner` is that
/// radius, and the rail stops short of it at both ends.
pub fn scroll_card<'a>(
    card: Element<'a, Message>,
    max_height: f32,
    corner: f32,
) -> Element<'a, Message> {
    let width = card.as_widget().size().width;
    scroll_bare(card, max_height, width, corner.max(THUMB_MARGIN))
}

/// `inset` keeps the rail that far from the region's top and bottom edges,
/// as the margin keeps it from the right one.
fn scroll_bare<'a>(
    content: Element<'a, Message>,
    max_height: f32,
    width: Length,
    inset: f32,
) -> Element<'a, Message> {
    content
        .apply(widget::scrollable)
        .direction(scrollbar(inset))
        // `Minimal` paints the thumb and nothing else. The default,
        // `Permanent`, also paints a rail - from the COSMIC desktop theme
        // rather than from this bar's palette, which is a grey slab down the
        // side of a Catppuccin card.
        .class(cosmic::theme::iced::Scrollable::Minimal)
        .height(Length::Shrink)
        .width(width)
        .apply(widget::container)
        .max_height(max_height)
        .width(width)
        .into()
}

fn scrollbar(inset: f32) -> Direction {
    Direction::Vertical(
        Scrollbar::new()
            .width(THUMB)
            .scroller_width(THUMB)
            // Floats over the content's right inset instead of taking layout
            // space: `spacing` is what would embed it, and an embedded bar only
            // reserves its width while the list actually overflows.
            .margin(THUMB_MARGIN)
            .padding(inset),
    )
}

/// A block whose content sits on the left with its actions on the right: the
/// shape of a header, of a footer, and of a list row.
pub fn split<'a>(
    left: impl Into<Element<'a, Message>>,
    actions: impl IntoIterator<Item = Element<'a, Message>>,
) -> Row<'a> {
    let mut row = widget::Row::new()
        .push(left.into().apply(widget::container).width(Length::Fill))
        .spacing(ROW_GAP)
        .align_y(Alignment::Center);
    for action in actions {
        row = row.push(action);
    }
    row
}

/// A group of actions with nothing to their left: a transport, a player picker,
/// a row of presets. Same gap as [`split`], so a group of chips reads the same
/// wherever it sits.
pub fn actions<'a>(chips: impl IntoIterator<Item = Element<'a, Message>>) -> Row<'a> {
    let mut row = widget::Row::new()
        .spacing(ROW_GAP)
        .align_y(Alignment::Center);
    for chip in chips {
        row = row.push(chip);
    }
    row
}

/// A column of items inside a block: rows of a list, lines of a section.
pub fn column<'a>() -> Column<'a> {
    widget::Column::new().spacing(GAP).width(Length::Fill)
}

/// A column of lines belonging to one item — a name and the detail under it.
pub fn lines<'a>() -> Column<'a> {
    widget::Column::new().spacing(LINE_GAP).width(Length::Fill)
}

/// What this popup is about, at the top of the card: the adapter, the device,
/// the queue. The largest text in the card, and the only text at this size.
pub fn title<'a>(text: impl Into<Cow<'a, str>> + 'a, ctx: &Ctx) -> Text<'a> {
    crate::theme::text_as(text, Emphasis::Title)
        .size(ctx.font_size)
        .class(cosmic::theme::Text::Color(ctx.palette.fg()))
}

/// The header of a popup about one radio or device class (Wi-Fi, Bluetooth,
/// sound): its glyph and name, what it is doing now under them, and on the
/// right any `actions` and then its master switch, when it has one.
///
/// The control center's tile for the same thing reads glyph, name, state, so
/// the popup a cell opens starts where the tile leaves off. Without a switch
/// the header reads as on; [`status_header`] is the switchless header whose
/// glyph still has an off, as a muted output does.
pub fn switch_header<'a>(
    glyph: &'a str,
    name: impl Into<Cow<'a, str>> + 'a,
    state: impl Into<Cow<'a, str>> + 'a,
    switch: Option<(bool, Option<Message>)>,
    actions: impl IntoIterator<Item = Element<'a, Message>>,
    ctx: &Ctx,
) -> Row<'a> {
    let on = switch.as_ref().is_none_or(|(on, _)| *on);
    let switch = switch
        .map(|(on, on_press)| Element::from(crate::toggle::toggle(on, on_press, ctx.palette)));
    status_header(
        glyph,
        name,
        state,
        on,
        actions.into_iter().chain(switch),
        ctx,
    )
}

/// A [`switch_header`] with no switch: the glyph's badge in the accent while
/// `on`, muted while off, and `actions` on the right.
pub fn status_header<'a>(
    glyph: &'a str,
    name: impl Into<Cow<'a, str>> + 'a,
    state: impl Into<Cow<'a, str>> + 'a,
    on: bool,
    actions: impl IntoIterator<Item = Element<'a, Message>>,
    ctx: &Ctx,
) -> Row<'a> {
    let tint = match on {
        true => ctx.palette.accent(),
        false => ctx.palette.muted(),
    };
    header(glyph, Some(tint), name, state, actions, ctx)
}

/// The header every card about one thing opens with: `glyph` on a badge
/// tinted `tint` (plain when `None`), the name over what it is doing now,
/// and `actions` on the right.
pub fn header<'a>(
    glyph: &'a str,
    tint: Option<Color>,
    name: impl Into<Cow<'a, str>> + 'a,
    state: impl Into<Cow<'a, str>> + 'a,
    actions: impl IntoIterator<Item = Element<'a, Message>>,
    ctx: &Ctx,
) -> Row<'a> {
    let identity = widget::Row::new()
        .push(badge(glyph, tint, badge_side(ctx), ctx))
        .push(
            lines()
                .push(one_line(title(name, ctx)))
                .push(one_line(detail(state, ctx))),
        )
        .spacing(ROW_GAP + 2.0)
        .align_y(Alignment::Center);
    split(identity, actions)
}

/// Side of a header's [`badge`]: the height of a title over its detail
/// line, so the badge and its two lines are one band.
pub fn badge_side(ctx: &Ctx) -> f32 {
    (ctx.font_size * 2.25).round()
}

/// A glyph in a rounded square, heading a card or a menu row: the glyph at a
/// size it reads at, on a fill that gives it a shape. `tint` colours both -
/// the accent while what a header is about is on, red on a row that ends
/// something; untinted, the glyph is the text colour on the chip's fill.
pub fn badge<'a>(
    glyph: &'a str,
    tint: Option<Color>,
    side: f32,
    ctx: &Ctx,
) -> Element<'a, Message> {
    crate::theme::icon_text(glyph)
        .size(side * 0.72)
        .class(cosmic::theme::Text::Color(tint.unwrap_or(ctx.palette.fg())))
        .apply(widget::container)
        .center(Length::Fixed(side))
        .class(crate::theme::badge(ctx.palette, tint))
        .into()
}

/// The label over a group of rows: `connected`, `nearby`, `history`. Small and
/// faint, because it is a signpost and not content, and a step heavier than
/// the detail it shares a size with, so it still heads its rows rather than
/// reading as one of them.
pub fn section<'a>(text: impl Into<Cow<'a, str>> + 'a, ctx: &Ctx) -> Text<'a> {
    crate::theme::text_as(text, Emphasis::Strong)
        .size(ctx.small())
        .class(cosmic::theme::Text::Color(ctx.palette.faint()))
}

/// A row's own text: the name of the thing the row is about.
pub fn item<'a>(text: impl Into<Cow<'a, str>> + 'a, ctx: &Ctx) -> Text<'a> {
    crate::theme::text_as(text, Emphasis::Strong).size(ctx.body())
}

/// The detail under a row's name, or the state a footer reports.
pub fn detail<'a>(text: impl Into<Cow<'a, str>> + 'a, ctx: &Ctx) -> Text<'a> {
    crate::theme::text_as(text, Emphasis::Quiet)
        .size(ctx.small())
        .class(cosmic::theme::Text::Color(ctx.palette.muted()))
}

/// Width of the label column in a block of [`detail_row`]s. Fixed rather than
/// shrink-to-fit: it is what puts the values of one block - load, clock and
/// temperature; address, gateway and dns - in one column instead of each at
/// the indent its own label happened to need.
/// In body-size characters, so the column grows with the configured font.
const LABEL_EMS: f32 = 6.6;

/// One labelled reading in a popup block: an optional glyph, its label in the
/// column every other row of the card shares, and its value.
///
/// A reading is content, so it is set at the body size under the small
/// section label that heads its block: label quiet and muted, value a step
/// heavier and in its own colour. The glyph is drawn at the size a bar glyph
/// is, in a fixed slot so the labels of the rows that have one start on one
/// edge - a nerd-font icon at the detail size is a smudge.
///
/// Built with [`detail_row`], then turned into an element wherever an element
/// is expected.
pub struct DetailRow<'a> {
    glyph: Option<&'a str>,
    label: Cow<'a, str>,
    value: Cow<'a, str>,
    color: Option<Color>,
    size: f32,
    /// The label's ink, and the value's when no `color` is given.
    label_ink: Color,
    value_ink: Color,
}

/// A row whose value is text: `ipv4  192.168.1.4/24`.
pub fn detail_row<'a>(
    label: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
    ctx: &Ctx,
) -> DetailRow<'a> {
    DetailRow::new(label.into(), value.into(), ctx)
}

impl<'a> DetailRow<'a> {
    fn new(label: Cow<'a, str>, value: Cow<'a, str>, ctx: &Ctx) -> Self {
        Self {
            glyph: None,
            label,
            value,
            color: None,
            size: ctx.body(),
            label_ink: ctx.palette.muted(),
            value_ink: ctx.palette.fg(),
        }
    }

    /// A nerd-font glyph before the label. It takes the value's colour,
    /// because what it stands for is the state of that reading.
    pub fn glyph(mut self, glyph: &'a str) -> Self {
        self.glyph = Some(glyph);
        self
    }

    /// The colour of the reading - a temperature's tier, a pool's share -
    /// instead of the text colour. Applies to the glyph and to the value.
    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
}

impl<'a> From<DetailRow<'a>> for Element<'a, Message> {
    fn from(row: DetailRow<'a>) -> Self {
        let color = row.color.unwrap_or(row.value_ink);
        let value = crate::theme::text_as(row.value, Emphasis::Strong)
            .size(row.size)
            .class(cosmic::theme::Text::Color(color))
            .width(Length::Fill);
        widget::Row::new()
            .push_maybe(
                row.glyph.map(|glyph| {
                    lead_glyph(glyph, row.size).class(cosmic::theme::Text::Color(color))
                }),
            )
            .push(
                crate::theme::text_as(row.label, Emphasis::Quiet)
                    .size(row.size)
                    .class(cosmic::theme::Text::Color(row.label_ink))
                    .width(Length::Fixed((row.size * LABEL_EMS).ceil())),
            )
            .push(value)
            .align_y(Alignment::Center)
            .spacing(ROW_GAP)
            .into()
    }
}

/// How much larger than its row's text a leading glyph is drawn. The Mono
/// nerd font squeezes every icon into a 0.6em cell, so at the text's own size
/// an icon is about half the height of the capitals beside it: legible on the
/// bar, where [`crate::theme::glyph_text`] lifts it a fifth, and still too
/// small in a popup row, where it is the first thing the eye reads.
const LEAD_GLYPH_SCALE: f32 = 1.45;

/// A glyph leading a row of `size` text: drawn at [`LEAD_GLYPH_SCALE`],
/// centred in a fixed column so the text of every row starts on one edge, and
/// with the text's own line height so the larger icon does not make its row
/// taller than one without.
pub fn lead_glyph<'a>(glyph: impl Into<Cow<'a, str>> + 'a, size: f32) -> Text<'a> {
    use cosmic::iced::widget::text::LineHeight;

    let glyph_size = size * LEAD_GLYPH_SCALE;
    crate::theme::icon_text(glyph)
        .size(glyph_size)
        .line_height(LineHeight::Absolute(cosmic::iced::Pixels(size * 1.3)))
        .width(Length::Fixed(lead_slot(size)))
        .align_x(Alignment::Center)
}

/// Width of the column [`lead_glyph`] centres its glyph in: the glyph's mono
/// cell and a little air.
pub fn lead_slot(size: f32) -> f32 {
    (size * LEAD_GLYPH_SCALE * 0.6).ceil() + 4.0
}

/// `text` cut to at most `limit` characters on one line, ending in `…` when
/// anything was cut.
///
/// Every popup label that comes from outside the bar - a window title, an SSID,
/// a notification summary - goes through here, because iced has no ellipsis of
/// its own for a label that must stay on one line: left alone, a long title
/// either wraps the row or pushes its chips off the card.
///
/// Line breaks become spaces, since a label that is one line by design cannot
/// show them anyway. The cut falls on a grapheme boundary, so a flag, a family
/// emoji or a letter with a combining accent is kept or dropped whole rather
/// than rendered as half of itself, and trailing whitespace before the `…` is
/// dropped so it never reads as `word …`. Borrowed when nothing changes, which
/// is the common case on every frame.
pub fn elide(text: &str, limit: usize) -> Cow<'_, str> {
    use unicode_segmentation::UnicodeSegmentation;

    // A string of at most `limit` bytes has at most `limit` chars, which has
    // at most `limit` graphemes, and that is nearly every label: the cheap
    // counts settle it and segmentation only runs on long ones.
    let too_long = text.len() > limit
        && text.chars().nth(limit).is_some()
        && text.graphemes(true).nth(limit).is_some();
    if !too_long && !text.contains(['\n', '\r']) {
        return Cow::Borrowed(text);
    }
    // One grapheme goes to the `…` itself.
    let keep = match too_long {
        true => limit.saturating_sub(1),
        false => usize::MAX,
    };
    let mut line: String = text
        .graphemes(true)
        .take(keep)
        .map(|grapheme| match grapheme {
            "\n" | "\r" | "\r\n" => " ",
            grapheme => grapheme,
        })
        .collect();
    if too_long {
        line.truncate(line.trim_end().len());
        line.push('…');
    }
    Cow::Owned(line)
}

/// `text` held to one line, cut with `…` wherever the width it is laid out in
/// runs out.
///
/// [`elide`] counts characters, which is the right bound for a label whose
/// space grows with the card. A label in a box whose width and height are both
/// fixed - a quick-settings tile - needs the cut where the pixels end instead:
/// twenty characters of a proportional font can be any width, and text that
/// wraps there spills a second line the box then clips through the middle.
/// Pass it through [`elide`] first when it may hold line breaks: each line
/// would be drawn, and cut, on its own.
pub fn one_line(text: Text<'_>) -> Text<'_> {
    use cosmic::iced::advanced::text::EllipsizeHeightLimit;
    use cosmic::iced::widget::text::{Ellipsize, Wrapping};

    text.wrapping(Wrapping::None)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
}

/// How loud an action is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    /// One verb among several: `check now`, `scan`, `activate`.
    Plain,
    /// The one thing this popup is really offering: `update`.
    Accent,
    /// Destructive: `cancel`, `disconnect`, `log out`.
    Danger,
    /// Taking one entry off a list - closing a window, dismissing a
    /// notification - on every row of it. Red ink with no fill until
    /// hovered: a column of solid red chips is the loudest thing a card
    /// could hold, for the most routine thing it offers.
    Remove,
}

impl Chip {
    fn class(self, palette: Palette) -> cosmic::theme::Button {
        match self {
            Self::Plain => crate::theme::chip(palette),
            Self::Accent => crate::theme::chip_accent(palette),
            Self::Danger => crate::theme::chip_danger(palette),
            Self::Remove => crate::theme::chip_remove(palette),
        }
    }
}

/// Vertical padding inside a chip. The horizontal one is [`ROW_GAP`], so a
/// chip's label keeps the same distance from its edge that two chips keep from
/// each other.
pub const CHIP_PAD: f32 = 3.0;

/// An inline action. `None` draws it disabled, which still says the affordance
/// exists — a cancel already requested, an update with nothing to update.
///
/// Built from `button::custom` rather than `button::text` because
/// `button::text` renders libcosmic's own interface font at its own fixed size:
/// chips built that way are a different typeface at a different size from the
/// popup they sit in, and they cannot show a nerd-font glyph at all.
pub fn chip<'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    style: Chip,
    ctx: &Ctx,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    button(
        crate::theme::text_as(label, Emphasis::Strong)
            .size(ctx.small())
            .into(),
        style,
        ctx,
        on_press,
    )
}

/// A chip whose label is a nerd-font glyph: the actions with no word short
/// enough to fit beside three others.
pub fn icon_chip<'a>(
    glyph: impl Into<Cow<'a, str>> + 'a,
    style: Chip,
    ctx: &Ctx,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    button(
        crate::theme::icon_text(glyph).size(ctx.small()).into(),
        style,
        ctx,
        on_press,
    )
}

/// A chip with a glyph before its word: a verb that hands off somewhere else
/// (`raise`) reads better with the icon that says so.
pub fn glyph_chip<'a>(
    glyph: impl Into<Cow<'a, str>> + 'a,
    label: impl Into<Cow<'a, str>> + 'a,
    style: Chip,
    ctx: &Ctx,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    button(
        widget::Row::new()
            .push(crate::theme::icon_text(glyph).size(ctx.small()))
            .push(crate::theme::text_as(label, Emphasis::Strong).size(ctx.small()))
            .spacing(4.0)
            .align_y(Alignment::Center)
            .into(),
        style,
        ctx,
        on_press,
    )
}

/// nf-md-chevron_left: what opens a menu beside it, on its left, as the
/// control center's menus open.
pub const CHEVRON_CLOSED: &str = "\u{f0141}";
/// nf-md-chevron_right: a menu open beside what opened it, which the chevron
/// puts away again.
pub const CHEVRON_BACK: &str = "\u{f0142}";

/// nf-md-check: the one of a [`choice`] list in effect.
pub const CHECK: &str = "\u{f012c}";

/// nf-md-radiobox_marked / nf-md-radiobox_blank: the one of a set in effect,
/// where a menu someone else describes (a tray item's) asks for radios.
pub const RADIO_ON: &str = "\u{f043e}";
pub const RADIO_OFF: &str = "\u{f043d}";

/// A chip that shows or hides what belongs to it, its chevron saying which:
/// the device beside a quick-settings slider, opening the sound menu beside
/// them. Always pressable; it is also how that menu is put away again.
pub fn disclosure<'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    open: bool,
    ctx: &Ctx,
    on_press: Message,
) -> Element<'a, Message> {
    widget::button::custom(
        widget::Row::new()
            .push(crate::theme::text_as(label, Emphasis::Strong).size(ctx.small()))
            .push(
                crate::theme::icon_text(match open {
                    true => CHEVRON_BACK,
                    false => CHEVRON_CLOSED,
                })
                .size(ctx.small()),
            )
            .spacing(4.0)
            .align_y(Alignment::Center),
    )
    .class(Chip::Plain.class(ctx.palette))
    .padding([CHIP_PAD, ROW_GAP])
    .on_press(on_press)
    .into()
}

/// Standard external-app action for popup headers: an unobtrusive
/// open-in-new glyph, always plain rather than a primary call to action.
pub fn popout<'a>(ctx: &Ctx, on_press: Option<Message>) -> Element<'a, Message> {
    // nf-md-open_in_new
    icon_chip("\u{f03cc}", Chip::Plain, ctx, on_press)
}

fn button<'a>(
    label: Element<'a, Message>,
    style: Chip,
    ctx: &Ctx,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let pressable = on_press.is_some();
    let chip = widget::button::custom(label)
        .class(style.class(ctx.palette))
        .padding([CHIP_PAD, ROW_GAP])
        .on_press_maybe(on_press);
    // A disabled chip is not somewhere the keyboard should stop.
    match pressable {
        true => chip.into(),
        false => crate::focus::inert(chip),
    }
}

/// nf-md-magnify: what a search field leads with.
pub const SEARCH: &str = "\u{f0349}";

/// A one-line text field, the height of the chips beside it: same text size,
/// same vertical padding, same corner.
///
/// Drawn rather than a `text_input`, because a popup never has the keyboard:
/// niri keeps keyboard focus on the bar's layer surface while its grabbing
/// popup is open, so a `text_input` in the popup would show a caret and never
/// see a key. The module that owns the field reads the keys arriving at the
/// bar instead (see `brightness::keys`) and passes the text back in here.
pub fn field<'a>(value: &'a str, placeholder: &'a str, ctx: &Ctx) -> Element<'a, Message> {
    entry(
        value,
        placeholder,
        None,
        ctx.small(),
        CHIP_PAD,
        crate::theme::CHIP_RADIUS,
        ctx,
    )
}

/// A field that narrows the list under it: led by a magnifier, at the body
/// size of the rows it filters and as tall as one of them, with a row's
/// corner. It stands alone in its block, so it can be the size a search box
/// is expected to be rather than the size of a chip.
pub fn search<'a>(value: &'a str, placeholder: &'a str, ctx: &Ctx) -> Element<'a, Message> {
    entry(
        value,
        placeholder,
        Some(SEARCH),
        ctx.body(),
        GAP,
        crate::theme::FIELD_RADIUS,
        ctx,
    )
}

fn entry<'a>(
    value: &'a str,
    placeholder: &'a str,
    glyph: Option<&'a str>,
    size: f32,
    pad_y: f32,
    radius: f32,
    ctx: &Ctx,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    let text = match value.is_empty() {
        true => crate::theme::text_as(placeholder, Emphasis::Quiet)
            .class(cosmic::theme::Text::Color(palette.faint())),
        false => crate::theme::text_as(value, Emphasis::Strong),
    }
    .size(size);
    let caret = widget::space::horizontal()
        .width(Length::Fixed(1.5))
        .height(Length::Fixed(size + 2.0))
        .apply(widget::container)
        .class(crate::theme::caret(palette));
    // The caret sits at the end, where typing goes; over a placeholder it
    // leads, the way a real field's does.
    let typed = match value.is_empty() {
        true => widget::Row::new().push(caret).push(text),
        false => widget::Row::new().push(text).push(caret),
    }
    .spacing(1.0)
    .align_y(Alignment::Center);
    widget::Row::new()
        .push_maybe(glyph.map(|glyph| {
            lead_glyph(glyph, size).class(cosmic::theme::Text::Color(palette.muted()))
        }))
        .push(typed)
        .spacing(ROW_GAP)
        .align_y(Alignment::Center)
        .apply(widget::container)
        .padding([pad_y, ROW_GAP])
        .width(Length::Fill)
        .class(crate::theme::field(palette, radius))
        .into()
}

/// A filled bar: a load, a memory pool, a run against its time limit: a fill
/// pill and a track pill side by side, in the meter's own colour, because
/// `progress_bar::linear` has no per-value colour and a meter's colour is
/// usually what it is saying.
///
/// One leaf widget rather than a row of two containers: the cpu popup draws
/// one per core, and five widgets a meter is most of its layout. The split is
/// snapped to the physical pixel grid, so a load that moves by less than a
/// pixel draws nothing new and damages nothing.
pub fn meter<'a>(
    fraction: f32,
    color: Color,
    palette: &Palette,
    height: f32,
) -> Element<'a, Message> {
    Element::new(Meter {
        fraction: Meter::fill(fraction),
        fill: color,
        track: palette.surface1,
        height,
    })
}

struct Meter {
    fraction: f32,
    fill: Color,
    track: Color,
    height: f32,
}

impl Meter {
    /// `fraction` as a fill: a reading divided by a zero limit is an empty
    /// meter, not a broken one.
    fn fill(fraction: f32) -> f32 {
        match fraction.is_nan() {
            true => 0.0,
            false => fraction.clamp(0.0, 1.0),
        }
    }

    /// Where the fill ends, `width` logical pixels in, at `scale` physical
    /// pixels per logical one: on a pixel boundary, and at least a pixel in
    /// from either end unless the meter is empty or full.
    fn split(&self, width: f32, scale: f32) -> f32 {
        let pixels = (width * scale).round().max(0.0);
        let mut filled = (self.fraction * pixels).round();
        if self.fraction > 0.0 {
            filled = filled.max(1.0);
        }
        if self.fraction < 1.0 {
            filled = filled.min(pixels - 1.0);
        }
        filled.clamp(0.0, pixels) / scale
    }
}

impl Widget<Message, Theme, Renderer> for Meter {
    fn tag(&self) -> tree::Tag {
        tree::Tag::stateless()
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, Length::Fill, self.height)
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        let bounds = layout.bounds();
        let scale = match style.scale_factor as f32 {
            scale if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        };
        let snap = |at: f32| (at * scale).round() / scale;
        let (left, right) = (snap(bounds.x), snap(bounds.x + bounds.width));
        let split = self.split(right - left, scale);
        let pill = |x: f32, width: f32, color: Color, renderer: &mut Renderer| {
            if width <= 0.0 {
                return;
            }
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle { x, width, ..bounds },
                    border: cosmic::iced::Border {
                        radius: (self.height / 2.0).into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                cosmic::iced::Background::Color(color),
            );
        };
        pill(left, split, self.fill, renderer);
        pill(left + split, right - left - split, self.track, renderer);
    }
}

/// A level the user can set - a volume, a brightness, a position in a track -
/// in the bar's palette. `on_change` gets every new value along a drag; add
/// [`Slider::on_release`] for work that should happen once per gesture, and
/// leave `on_change` out entirely (build a [`Slider`] directly) for a track
/// that only reports.
pub fn slider<'a>(
    range: std::ops::RangeInclusive<u32>,
    value: u32,
    on_change: impl Fn(u32) -> Message + 'a,
    ctx: &Ctx,
) -> crate::slider::Slider<'a> {
    crate::slider::Slider::new(range, value, ctx.palette).on_change(on_change)
}

/// What an armed [`crate::confirm::Confirm`] draws in place of the row it
/// guards: a red-tinted block naming the action, why it needs a second press,
/// and the two ways out of it. The confirm chip carries the verb itself
/// (`reboot now`), so the decision is made on the words, not on a position.
///
/// Rendering only: which key is armed, and what Esc, the chips and the expiry
/// do, belong to the module that owns the `Confirm`.
pub struct Confirmation<'a> {
    glyph: Option<&'a str>,
    title: Cow<'a, str>,
    detail: Option<Cow<'a, str>>,
    verb: Cow<'a, str>,
    on_confirm: Message,
    on_cancel: Message,
    /// Under the detail: anything a line of text cannot say (the jobs a
    /// reboot would kill).
    body: Option<Element<'a, Message>>,
    /// A gentler way to the same end, offered above the two ways out.
    alternative: Option<(Cow<'a, str>, Message)>,
}

/// A confirmation titled `title` (`Reboot?`), confirmed by a chip reading
/// `verb`.
pub fn confirm<'a>(
    title: impl Into<Cow<'a, str>>,
    verb: impl Into<Cow<'a, str>>,
    on_confirm: Message,
    on_cancel: Message,
) -> Confirmation<'a> {
    Confirmation {
        glyph: None,
        title: title.into(),
        detail: None,
        verb: verb.into(),
        on_confirm,
        on_cancel,
        body: None,
        alternative: None,
    }
}

impl<'a> Confirmation<'a> {
    /// The guarded row's own glyph, so the block still says which row it is.
    pub fn glyph(mut self, glyph: &'a str) -> Self {
        self.glyph = Some(glyph);
        self
    }

    /// What the action will cost: unsaved work, the notifications it clears.
    pub fn detail(mut self, detail: impl Into<Cow<'a, str>>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// More than a line of detail can carry, drawn under it.
    pub fn body(mut self, body: impl Into<Element<'a, Message>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// A second way to do it that costs less (`when the queue drains`): an
    /// accented chip the full width of the block, above cancel and the verb.
    /// It is a press on the armed block like the verb is, so it goes through
    /// the same settle rule in the module that owns the `Confirm`.
    pub fn alternative(mut self, label: impl Into<Cow<'a, str>>, on_press: Message) -> Self {
        self.alternative = Some((label.into(), on_press));
        self
    }

    pub fn view(self, ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let mut head = widget::Row::new()
            .spacing(ROW_GAP)
            .align_y(Alignment::Center);
        if let Some(glyph) = self.glyph {
            head = head.push(crate::theme::glyph_text(glyph, ctx.body()));
        }
        let head = head.push(item(self.title, ctx).width(Length::Fill)).push(
            crate::theme::text("Esc")
                .size(ctx.small() - 1.0)
                .class(cosmic::theme::Text::Color(palette.muted()))
                .apply(widget::container)
                .padding([0.0, 4.0])
                .class(crate::theme::keycap(palette)),
        );
        // Both ways out are the same size, side by side: neither is the
        // default, and the one that ends something is the red one.
        let wide = |label: Cow<'a, str>, style: Chip, message: Message| -> Element<'a, Message> {
            widget::button::custom(
                // Centred by the text itself: a container in between would
                // reset the colour the chip's style gives its label.
                crate::theme::text_as(label, Emphasis::Strong)
                    .size(ctx.small())
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .class(style.class(palette))
            .padding([CHIP_PAD, ROW_GAP])
            .on_press(message)
            .into()
        };
        let choices = widget::Row::new()
            .spacing(GAP)
            .push(wide("cancel".into(), Chip::Plain, self.on_cancel))
            .push(wide(self.verb, Chip::Danger, self.on_confirm));
        let alternative = self
            .alternative
            .map(|(label, message)| wide(label, Chip::Accent, message));
        widget::Column::new()
            .spacing(GAP)
            .push(head)
            .push_maybe(self.detail.map(|text| {
                crate::theme::text_as(text, Emphasis::Quiet)
                    .size(ctx.small())
                    .class(cosmic::theme::Text::Color(palette.faint()))
            }))
            .push_maybe(self.body)
            .push_maybe(alternative)
            .push(choices)
            .apply(widget::container)
            .padding([PAD_Y, ROW_GAP + 2.0])
            .width(Length::Fill)
            .class(crate::theme::confirm(palette))
            .into()
    }
}

/// Where an action started from a popup row has got to. The row that started
/// it shows this under its own text, so the answer lands where the question
/// was asked instead of the popup closing on a call that may still fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Sent, no answer yet: `connecting…`.
    Pending(&'static str),
    /// Done: `connected`.
    Succeeded(&'static str),
    /// Refused or failed, with the reason as the service gave it.
    Failed(String),
}

impl Outcome {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    /// The line a row shows for it: pending in the in-progress colour the bar
    /// uses for "connecting", success green, failure red.
    pub fn view<'a>(&'a self, ctx: &Ctx) -> Text<'a> {
        let (text, color) = match self {
            Self::Pending(text) => (*text, ctx.palette.peach),
            Self::Succeeded(text) => (*text, ctx.palette.green),
            Self::Failed(error) => (error.as_str(), ctx.palette.red),
        };
        crate::theme::text_as(text, Emphasis::Quiet)
            .size(ctx.small())
            .class(cosmic::theme::Text::Color(color))
    }
}

/// Padding inside a row that lights up: enough that the highlight has a border
/// around its text instead of a seam against it, and no more, because the
/// difference is also how far that row's text sits in from the text of a block
/// that has no rows to light.
pub const ROW_INSET_X: f32 = 6.0;
const ROW_INSET_Y: f32 = 3.0;

/// A row you can click: a launcher target, a device to switch to, a
/// notification, a power action. It spans the block and fades between the
/// card's own colour and a lift away from it, the way a menu item does.
///
/// The fade is the point. A popup row is as wide as the card, so switching
/// between two flat greys on the frame the pointer arrives is the most visible
/// thing the bar can do; `fill` paints the background at every state and the
/// button on top paints nothing but the text colour.
pub fn row<'a>(
    content: impl Into<Element<'a, Message>>,
    palette: Palette,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    row_on(content, palette, palette.base, on_press)
}

/// A [`row`] lit from `surface`, the colour already under it.
fn row_on<'a>(
    content: impl Into<Element<'a, Message>>,
    palette: Palette,
    surface: Color,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let pressable = on_press.is_some();
    let button = widget::button::custom(content.into())
        .width(Length::Fill)
        .padding([ROW_INSET_Y, ROW_INSET_X])
        .class(crate::theme::row(palette))
        .on_press_maybe(on_press);
    // A row with nothing to press is a line of text that happens to be laid out
    // like a row: lighting up under the pointer would promise a click it does
    // not have. `fill` follows the pointer over its own bounds and knows
    // nothing about the button inside it, so the decision has to be here.
    match pressable {
        true => crate::fill::fill(
            button,
            crate::theme::row_fill(palette, surface),
            crate::theme::ROW_CORNERS,
        ),
        false => crate::focus::inert(button),
    }
}

/// A row of a list where one entry is in effect - the output sound goes
/// to, the brightness mode applied. The chosen one stays lit and carries a
/// check on its right; the rest are plain rows with the check's room kept
/// empty, so whatever sits at their right edge lines up with the chosen
/// one's. A radio circle on every row says the same thing at the size of a
/// full stop, and says it least clearly on the row that matters.
pub fn choice<'a>(
    content: impl Into<Element<'a, Message>>,
    chosen: bool,
    ctx: &Ctx,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    let check = lead_glyph(if chosen { CHECK } else { "" }, ctx.body())
        .class(cosmic::theme::Text::Color(palette.accent()));
    // Every row is wrapped, lit or not, so choosing one changes its style
    // and not its widget tree: a row that gained a container as it was
    // picked would drop the keyboard focus that picked it.
    let surface = match chosen {
        true => palette.chosen(),
        false => palette.base,
    };
    row_on(split(content, [check.into()]), palette, surface, on_press)
        .apply(widget::container)
        .class(crate::theme::selected(palette, chosen))
        .into()
}

/// Opening and content-switch motion. The child keeps its final layout for the
/// whole animation; only the renderer translation changes, so no text is
/// reshaped and autosize is not invalidated on every frame.
const ENTER_MS: f32 = 140.0;
const ENTER_OFFSET: f32 = 8.0;

pub fn transition<'a>(
    content: impl Into<Element<'a, Message>>,
    key: ModuleId,
) -> Element<'a, Message> {
    Element::new(PopupTransition {
        content: content.into(),
        key,
    })
}

struct PopupTransition<'a> {
    content: Element<'a, Message>,
    key: ModuleId,
}

struct TransitionState {
    key: ModuleId,
    started: Instant,
    offset: f32,
}

impl TransitionState {
    fn new(key: ModuleId) -> Self {
        Self {
            key,
            started: Instant::now(),
            offset: -ENTER_OFFSET,
        }
    }

    fn restart(&mut self, key: ModuleId) {
        *self = Self::new(key);
    }

    fn sample(&self, at: Instant) -> (f32, bool) {
        let elapsed = at
            .checked_duration_since(self.started)
            .unwrap_or_default()
            .as_secs_f32()
            * 1_000.0;
        let progress = (elapsed / ENTER_MS).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        (-ENTER_OFFSET * (1.0 - eased), progress < 1.0)
    }
}

impl Widget<Message, Theme, Renderer> for PopupTransition<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<TransitionState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(TransitionState::new(self.key))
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
        let state = tree.state.downcast_mut::<TransitionState>();
        if state.key != self.key {
            state.restart(self.key);
        }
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
            let state = tree.state.downcast_mut::<TransitionState>();
            let (offset, animating) = state.sample(*now);
            state.offset = offset;
            if animating {
                shell.request_redraw();
            }
        }
        let offset = tree.state.downcast_ref::<TransitionState>().offset;
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor - Vector::new(0.0, offset),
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
        let offset = tree.state.downcast_ref::<TransitionState>().offset;
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor - Vector::new(0.0, offset),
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

        let offset = tree.state.downcast_ref::<TransitionState>().offset;
        let cursor = cursor - Vector::new(0.0, offset);
        renderer.with_layer(layout.bounds(), |renderer| {
            renderer.with_translation(Vector::new(0.0, offset), |renderer| {
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    layout,
                    cursor,
                    viewport,
                );
            });
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let offset = tree.state.downcast_ref::<TransitionState>().offset;
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            Vector::new(translation.x, translation.y + offset),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter_at(fraction: f32) -> Meter {
        Meter {
            fraction,
            fill: Color::WHITE,
            track: Color::BLACK,
            height: 4.0,
        }
    }

    #[test]
    fn a_meter_splits_on_the_pixel_grid() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for fraction in [0.0, 0.004, 0.33, 0.5, 0.999, 1.0] {
                let split = meter_at(fraction).split(150.0, scale) * scale;
                assert!((split - split.round()).abs() < 1e-3, "{fraction} @ {scale}");
            }
        }
    }

    #[test]
    fn a_meter_moves_only_when_its_fill_crosses_a_pixel() {
        assert_eq!(
            meter_at(0.500).split(100.0, 1.0),
            meter_at(0.502).split(100.0, 1.0)
        );
        assert_ne!(
            meter_at(0.50).split(100.0, 1.0),
            meter_at(0.51).split(100.0, 1.0)
        );
    }

    #[test]
    fn a_meter_of_nothing_draws_an_empty_track() {
        assert_eq!(meter_at(0.0).split(0.0, 1.0), 0.0);
        assert_eq!(meter_at(0.5).split(0.0, 1.0), 0.0);
        assert_eq!(Meter::fill(f32::NAN), 0.0);
        assert_eq!(Meter::fill(f32::INFINITY), 1.0);
        assert_eq!(Meter::fill(-2.0), 0.0);
    }

    #[test]
    fn a_meter_shows_any_load_and_any_headroom() {
        assert_eq!(meter_at(0.0).split(100.0, 1.0), 0.0);
        assert_eq!(meter_at(0.001).split(100.0, 1.0), 1.0);
        assert_eq!(meter_at(0.999).split(100.0, 1.0), 99.0);
        assert_eq!(meter_at(1.0).split(100.0, 1.0), 100.0);
    }

    #[test]
    fn elide_borrows_text_that_already_fits() {
        assert!(matches!(elide("wlan0", 5), Cow::Borrowed("wlan0")));
        assert!(matches!(elide("", 0), Cow::Borrowed("")));
    }

    #[test]
    fn elide_keeps_the_limit_including_the_ellipsis() {
        assert_eq!(elide("abcdefgh", 5), "abcd…");
        assert_eq!(elide("abcdefgh", 5).chars().count(), 5);
        assert_eq!(elide("abcdef", 1), "…");
        assert_eq!(elide("abcdef", 0), "…");
    }

    #[test]
    fn elide_drops_whitespace_before_the_ellipsis() {
        assert_eq!(elide("one two three", 5), "one…");
    }

    #[test]
    fn elide_flattens_line_breaks_into_one_line() {
        assert_eq!(elide("a\nb", 10), "a b");
        assert_eq!(elide("a\r\nb\rc", 10), "a b c");
        assert_eq!(elide("first\nsecond line", 9), "first se…");
    }

    #[test]
    fn elide_cuts_on_grapheme_boundaries() {
        // A family emoji is seven chars and one grapheme, and so is an `e`
        // with a combining accent across two: neither may be split.
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(
            elide(&format!("{family}{family}{family}"), 2),
            format!("{family}…")
        );
        assert_eq!(
            elide("e\u{301}e\u{301}e\u{301}", 3),
            "e\u{301}e\u{301}e\u{301}"
        );
        assert_eq!(elide("e\u{301}e\u{301}e\u{301}", 2), "e\u{301}…");
    }
}
