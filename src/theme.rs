//! System-derived palette and widget styling.
//!
//! COSMIC owns the color preference. The default palette projects its semantic
//! roles into the compact bar vocabulary below, so custom widgets, stock
//! libcosmic controls, and applet popups all react to the same light/dark and
//! accent settings. Catppuccin remains available as an explicit override.

use cosmic::iced::font::{Family, Weight};
use cosmic::iced::{Background, Border, Color, Font, Shadow};
use cosmic::widget::container;

/// Radius of a module island, in logical pixels.
pub const ISLAND_RADIUS: f32 = 16.0;
/// How far a hovered and a pressed cell move toward the text colour. Measured
/// against the waybar CSS, whose `@hover-bg` sat about a fifth of the way from
/// `surface0` to the text; a fifth of the way from *any* island is too loud on
/// the light roles, so the bar lifts less and does it everywhere.
pub const HOVER_LIFT: f32 = 0.07;
pub const PRESS_LIFT: f32 = 0.14;

const fn c(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    }
}

/// Catppuccin Mocha, plus the semantic aliases the bar uses.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub crust: Color,
    pub mantle: Color,
    pub base: Color,
    pub surface0: Color,
    pub surface1: Color,
    pub text: Color,
    pub subtext0: Color,
    pub overlay0: Color,
    pub lavender: Color,
    pub blue: Color,
    pub green: Color,
    pub yellow: Color,
    pub peach: Color,
    pub red: Color,
    pub mauve: Color,
    pub teal: Color,
}

impl Palette {
    pub const MOCHA: Self = Self {
        crust: c(0x11, 0x11, 0x1b),
        mantle: c(0x18, 0x18, 0x25),
        base: c(0x1e, 0x1e, 0x2e),
        surface0: c(0x31, 0x32, 0x44),
        surface1: c(0x45, 0x47, 0x5a),
        text: c(0xcd, 0xd6, 0xf4),
        subtext0: c(0xa6, 0xad, 0xc8),
        overlay0: c(0x6c, 0x70, 0x86),
        lavender: c(0xb4, 0xbe, 0xfe),
        blue: c(0x89, 0xb4, 0xfa),
        green: c(0xa6, 0xe3, 0xa1),
        yellow: c(0xf9, 0xe2, 0xaf),
        peach: c(0xfa, 0xb3, 0x87),
        red: c(0xf3, 0x8b, 0xa8),
        mauve: c(0xcb, 0xa6, 0xf7),
        teal: c(0x94, 0xe2, 0xd5),
    };

    pub const LATTE: Self = Self {
        crust: c(0xdc, 0xe0, 0xe8),
        mantle: c(0xe6, 0xe9, 0xef),
        base: c(0xef, 0xf1, 0xf5),
        surface0: c(0xcc, 0xd0, 0xda),
        surface1: c(0xbc, 0xc0, 0xcc),
        text: c(0x4c, 0x4f, 0x69),
        subtext0: c(0x6c, 0x6f, 0x85),
        overlay0: c(0x9c, 0xa0, 0xb0),
        lavender: c(0x72, 0x87, 0xfd),
        blue: c(0x1e, 0x66, 0xf5),
        green: c(0x40, 0xa0, 0x2b),
        yellow: c(0xdf, 0x8e, 0x1d),
        peach: c(0xfe, 0x64, 0x0b),
        red: c(0xd2, 0x0f, 0x39),
        mauve: c(0x88, 0x39, 0xef),
        teal: c(0x17, 0x92, 0x99),
    };

    pub fn by_name(name: &str) -> Self {
        match name {
            "catppuccin-mocha" | "mocha" => Self::MOCHA,
            "catppuccin-latte" | "latte" => Self::LATTE,
            _ => Self::system(),
        }
    }

    fn system() -> Self {
        let theme = cosmic::theme::active();
        let cosmic = theme.cosmic();
        let background = cosmic.background(theme.transparent);
        let colors = &cosmic.palette;

        Self {
            crust: background.base.into(),
            mantle: background.component.base.into(),
            base: background.base.into(),
            surface0: background.component.hover.into(),
            surface1: background.divider.into(),
            text: background.on.into(),
            subtext0: background.component.on.into(),
            overlay0: background.component.on_disabled.into(),
            lavender: cosmic.accent.base.into(),
            blue: colors.accent_blue.into(),
            green: colors.bright_green.into(),
            yellow: colors.accent_yellow.into(),
            peach: colors.bright_orange.into(),
            red: colors.bright_red.into(),
            mauve: colors.accent_purple.into(),
            teal: colors.accent_green.into(),
        }
    }

    /// A chosen row's tint: the accent, an eighth of the way in from the card.
    /// Strong enough to find at a glance, quiet enough that the text on it
    /// keeps its contrast.
    pub fn chosen(&self) -> Color {
        mix(self.base, self.accent(), 0.12)
    }

    /// Bar background.
    pub fn bar_bg(&self) -> Color {
        self.crust
    }

    /// Every island's background. One step above the bar behind it, so a pill
    /// reads as a pill without any island being lighter than another.
    pub fn island(&self) -> Color {
        self.mantle
    }

    pub fn fg(&self) -> Color {
        self.text
    }

    pub fn accent(&self) -> Color {
        self.lavender
    }

    /// The seam between two cells of one island. `surface0` is one step off
    /// the island colour, enough to divide without drawing a box.
    pub fn hairline(&self) -> Color {
        self.surface0
    }

    pub fn muted(&self) -> Color {
        self.subtext0
    }

    /// Secondary popup text must remain readable at the small type scale.
    /// Decorative overlays and disabled controls keep their original role;
    /// labels choose the quietest text role with at least 4.5:1 contrast.
    pub fn faint(&self) -> Color {
        for color in [self.overlay0, self.subtext0, self.text] {
            let color = Color { a: 1.0, ..color };
            if contrast(color, self.base) >= 4.5 {
                return color;
            }
        }
        // A custom desktop palette may make all its text roles unreadable.
        // Black or white always provides the required contrast on a solid base.
        if luminance(self.base) > 0.179 {
            Color::BLACK
        } else {
            Color::WHITE
        }
    }

    /// Hover and press fills, as a lift away from whatever the cell is sitting
    /// on. waybar's CSS named one flat `@hover-bg` (`surface1`) for every
    /// module; on a 24px strip that reads as a grey slab on the dark islands
    /// and as nothing at all on `surface0`, which is one of the island roles.
    /// A proportional lift is always visible and never louder than the island
    /// it belongs to.
    pub fn hover_over(&self, base: Color) -> Color {
        self.lift(base, HOVER_LIFT)
    }

    pub fn press_over(&self, base: Color) -> Color {
        self.lift(base, PRESS_LIFT)
    }

    /// `base` mixed `amount` of the way toward the text colour.
    fn lift(&self, base: Color, amount: f32) -> Color {
        mix(base, self.text, amount)
    }
}

fn luminance(color: Color) -> f32 {
    let linear = |channel: f32| {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

fn contrast(a: Color, b: Color) -> f32 {
    let a = luminance(a);
    let b = luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Where one island ends and the next begins. waybar coloured its modules from a
/// three-step chain (`mantle`/`base`/`surface0`); on a 24px strip that reads as
/// three unrelated greys rather than one bar, so every island here paints the
/// same background and a module only says whether it opens an island or shares
/// its neighbour's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Island {
    /// Opens an island of its own.
    Start,
    /// Shares the island its left neighbour opened, so the two read as one pill
    /// with square corners between them.
    Join,
    /// No island: the module sits directly on the bar background.
    Flat,
}

impl Island {
    /// `None` for a module that paints no island.
    pub fn color(self, palette: &Palette) -> Option<Color> {
        match self {
            Self::Start | Self::Join => Some(palette.island()),
            Self::Flat => None,
        }
    }

    /// What a module actually opens when it has no left neighbour to join: a
    /// region cannot begin with a continuation.
    pub fn opened(self) -> Self {
        match self {
            Self::Join => Self::Start,
            other => other,
        }
    }

    /// Whether a module with this island welds onto the island opened before
    /// it in its region, `open`: only a continuation, and only of a real
    /// island. The bar groups cells by this and the overflow fold measures by
    /// it, so the two cannot disagree about where the hairlines are.
    pub fn joins(self, open: Option<Self>) -> bool {
        self == Self::Join && open == Some(Self::Start)
    }
}

/// Container style for a module island.
pub fn island(palette: Palette, island: Island) -> cosmic::theme::Container<'static> {
    let background = island.color(&palette);
    cosmic::theme::Container::custom(move |_theme| container::Style {
        text_color: Some(palette.fg()),
        background: background.map(Background::Color),
        border: Border {
            radius: ISLAND_RADIUS.into(),
            ..Default::default()
        },
        shadow: Shadow::default(),
        icon_color: Some(palette.fg()),
        snap: true,
    })
}

/// Corner of a popup card: the desktop's medium radius, so a popup matches
/// COSMIC's own.
pub fn popup_radius() -> f32 {
    cosmic::theme::active().cosmic().corner_radii.radius_m[0]
}

/// Popup surface style: a raised card with an accent-free 1px border.
pub fn popup(palette: Palette) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| container::Style {
        text_color: Some(palette.fg()),
        background: Some(Background::Color(palette.base)),
        border: Border {
            radius: theme.cosmic().corner_radii.radius_m.into(),
            width: 1.0,
            color: palette.surface1,
        },
        shadow: Shadow::default(),
        icon_color: Some(palette.fg()),
        snap: true,
    })
}

/// The bar surface itself.
pub fn bar(palette: Palette) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| container::Style {
        text_color: Some(palette.fg()),
        background: Some(Background::Color(palette.bar_bg())),
        border: Border::default(),
        shadow: Shadow::default(),
        icon_color: Some(palette.fg()),
        snap: true,
    })
}

/// Popup radii: rows fill the card's width, chips sit inline in a header.
const ROW_RADIUS: f32 = 8.0;
pub const CHIP_RADIUS: f32 = 6.0;

/// A full-width row in a popup: a list entry, a device, a launcher target. It is
/// transparent on the card until hovered, the way a menu item is - COSMIC's own
/// `Button::MenuItem` reads its colours from the desktop theme, which is not
/// this bar's palette and paints a grey slab when no COSMIC session is running.
///
/// The row fades through these colours instead of switching between them: it is
/// as wide as the card, so a snap between two greys is the most visible thing
/// the bar could do. The button on top paints nothing (`cell`), exactly as a
/// bar cell does.
///
/// The lift is taken from `surface`, whatever is under the row - the card,
/// or a chosen row's tint, which then lifts from itself under the pointer
/// instead of turning the card's hover grey.
pub fn row_fill(palette: Palette, surface: Color) -> crate::fill::Fill {
    crate::fill::Fill {
        base: None,
        over: Some(palette.hover_over(surface)),
        pressed: Some(palette.press_over(surface)),
    }
}

/// The corner a popup row's fade paints, so a caller does not have to know
/// `ROW_RADIUS`.
pub const ROW_CORNERS: [f32; 4] = [ROW_RADIUS; 4];

/// An inline action in a popup header or footer: `check now`, `dismiss all`,
/// `cancel`. Filled at rest so it reads as a button next to plain text.
pub fn chip(palette: Palette) -> cosmic::theme::Button {
    let base = palette.hover_over(palette.base);
    button(
        palette.fg(),
        Some(base),
        palette.hover_over(base),
        palette.press_over(base),
        palette.accent(),
        [CHIP_RADIUS; 4],
    )
}

/// The accented version, for the one action a popup is really offering.
pub fn chip_accent(palette: Palette) -> cosmic::theme::Button {
    button(
        palette.crust,
        Some(palette.accent()),
        palette.hover_over(palette.accent()),
        palette.press_over(palette.accent()),
        // An accent ring would vanish into an accent chip.
        palette.fg(),
        [CHIP_RADIUS; 4],
    )
}

/// A destructive action, armed and waiting for the second click.
pub fn chip_danger(palette: Palette) -> cosmic::theme::Button {
    button(
        palette.crust,
        Some(palette.red),
        palette.hover_over(palette.red),
        palette.press_over(palette.red),
        palette.fg(),
        [CHIP_RADIUS; 4],
    )
}

/// Removing one entry of a list ([`crate::popup::Chip::Remove`]): red ink,
/// no fill until the pointer is on it, then a red-tinted one.
pub fn chip_remove(palette: Palette) -> cosmic::theme::Button {
    button(
        palette.red,
        None,
        mix(palette.base, palette.red, 0.18),
        mix(palette.base, palette.red, 0.30),
        palette.red,
        [CHIP_RADIUS; 4],
    )
}

/// Corner of a quick-settings tile.
pub const TILE_RADIUS: f32 = 10.0;

/// A quick-settings tile, or one of its two halves (`radius` says which
/// corners are its own): the accent while what it switches is on, the chip's
/// fill while it is off, so the four tiles read as four switches at a glance.
pub fn tile(palette: Palette, on: bool, radius: [f32; 4]) -> cosmic::theme::Button {
    let (text, base) = match on {
        true => (palette.crust, palette.accent()),
        false => (palette.fg(), palette.hover_over(palette.base)),
    };
    let ring = match on {
        true => palette.fg(),
        false => palette.accent(),
    };
    button(
        text,
        Some(base),
        palette.hover_over(base),
        palette.press_over(base),
        ring,
        radius,
    )
}

/// One tab of a tab strip: lifted while selected, bare until hovered
/// otherwise, like a row.
pub fn tab(palette: Palette, selected: bool) -> cosmic::theme::Button {
    let lifted = palette.hover_over(palette.base);
    button(
        palette.fg(),
        selected.then_some(lifted),
        match selected {
            true => palette.hover_over(lifted),
            false => lifted,
        },
        palette.press_over(lifted),
        palette.accent(),
        [ROW_RADIUS; 4],
    )
}

/// Corner of an armed confirmation block: between a row's and the card's, so
/// it reads as the row grown into a panel rather than as a card of its own.
const CONFIRM_RADIUS: f32 = 10.0;

/// An armed confirmation ([`crate::popup::confirm`]): the card's own colour
/// with a tenth of red in it. Enough to say "this one is different" around the
/// red confirm chip, not so much that the text on it loses contrast.
pub fn confirm(palette: Palette) -> cosmic::theme::Container<'static> {
    let tint = mix(palette.base, palette.red, 0.10);
    cosmic::theme::Container::custom(move |_theme| container::Style {
        text_color: Some(palette.fg()),
        background: Some(Background::Color(tint)),
        border: Border {
            radius: CONFIRM_RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// A key named in the interface (`Esc`): outlined like a keycap, no fill.
pub fn keycap(palette: Palette) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| container::Style {
        border: Border {
            radius: 4.0.into(),
            width: 1.0,
            color: palette.surface1,
        },
        ..Default::default()
    })
}

/// The insertion point in a [`crate::popup::field`].
pub fn caret(palette: Palette) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| container::Style {
        background: Some(Background::Color(palette.accent())),
        ..Default::default()
    })
}

/// Corner of a search field: a row's, so the field and the rows it filters
/// share one shape.
pub const FIELD_RADIUS: f32 = ROW_RADIUS;

/// A text field in a popup: sunk into the card rather than raised off it, so
/// it reads as somewhere to type and not as one more button, and ringed in a
/// softened accent, since a popup field only exists while it is taking keys
/// and a full-strength ring would be the loudest thing on the card.
pub fn field(palette: Palette, radius: f32) -> cosmic::theme::Container<'static> {
    let well = mix(palette.base, palette.crust, 0.5);
    let ring = Color {
        a: 0.6,
        ..palette.accent()
    };
    cosmic::theme::Container::custom(move |_theme| container::Style {
        background: Some(Background::Color(well)),
        border: Border {
            radius: radius.into(),
            width: 1.0,
            color: ring,
        },
        ..Default::default()
    })
}

/// The one thing a list has chosen - the output sound is going to - drawn
/// as a row that stays lit: [`Palette::chosen`].
/// Strong enough to find at a glance, quiet enough that the text on it keeps
/// its contrast. Unlit while not `on`, and then nothing at all: no fill and
/// no text colour of its own, unlike COSMIC's `Transparent`, which imposes
/// the desktop theme's.
pub fn selected(palette: Palette, on: bool) -> cosmic::theme::Container<'static> {
    let tint = on.then(|| palette.chosen());
    cosmic::theme::Container::custom(move |_theme| container::Style {
        background: tint.map(Background::Color),
        border: Border {
            radius: ROW_RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// The square an icon sits in at the head of a card or a menu row: the
/// chip's fill, so the glyph has a shape to read against instead of floating
/// at text size beside its label, or `tint` mixed into the card's colour.
pub fn badge(palette: Palette, tint: Option<Color>) -> cosmic::theme::Container<'static> {
    let fill = match tint {
        Some(tint) => mix(palette.base, tint, 0.2),
        None => palette.hover_over(palette.base),
    };
    cosmic::theme::Container::custom(move |_theme| container::Style {
        background: Some(Background::Color(fill)),
        border: Border {
            radius: CHIP_RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// `from` moved `amount` of the way to `to`, opaque.
pub fn mix(from: Color, to: Color, amount: f32) -> Color {
    let channel = |from: f32, to: f32| from + (to - from) * amount;
    Color {
        r: channel(from.r, to.r),
        g: channel(from.g, to.g),
        b: channel(from.b, to.b),
        a: 1.0,
    }
}

/// Width of the keyboard focus ring, drawn inside the control's own edge so it
/// never needs room the layout did not give it.
pub const RING_WIDTH: f32 = 2.0;

/// The border a control draws while it has keyboard focus. A button only gains
/// focus from an operation - a click takes it away - and only keyboard
/// navigation runs one (see `focus`), so `focused` means "focused from the
/// keyboard" and the ring never shows for the pointer.
fn ring(focused: bool, color: Color) -> (f32, Color) {
    match focused {
        true => (RING_WIDTH, color),
        false => (0.0, Color::TRANSPARENT),
    }
}

fn button(
    text_color: Color,
    background: Option<Color>,
    hovered: Color,
    pressed: Color,
    ring_color: Color,
    radius: [f32; 4],
) -> cosmic::theme::Button {
    let style = move |background: Option<Color>, focused: bool| {
        let (border_width, border_color) = ring(focused, ring_color);
        cosmic::widget::button::Style {
            shadow_offset: cosmic::iced::Vector::ZERO,
            background: background.map(Background::Color),
            overlay: None,
            border_radius: radius.into(),
            border_width,
            border_color,
            outline_width: 0.0,
            outline_color: Color::TRANSPARENT,
            icon_color: Some(text_color),
            text_color: Some(text_color),
        }
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, _theme| style(background, focused)),
        hovered: Box::new(move |focused, _theme| style(Some(hovered), focused)),
        pressed: Box::new(move |focused, _theme| style(Some(pressed), focused)),
        disabled: Box::new(move |_theme| cosmic::widget::button::Style {
            // A disabled entry still has to read as text, not as a hole.
            text_color: Some(text_color.scale_alpha(0.5)),
            icon_color: Some(text_color.scale_alpha(0.5)),
            ..style(background, false)
        }),
    }
}

/// A clickable surface on the bar: a module cell, a workspace pill, a taskbar
/// item. `fill::fill` paints the background at every state, so the button only
/// carries the text and icon colour and never repaints on hover - which is what
/// makes the fade visible instead of being overwritten by a flat style.
///
/// Its keyboard focus ring is in the text colour, which is the one colour such
/// a cell is sure to stand out in whatever it sits on (a calendar day on the
/// accent, say). Only popup controls are ever focused.
pub fn cell(text_color: Color, radius: [f32; 4]) -> cosmic::theme::Button {
    cell_ringed(text_color, text_color, radius)
}

/// A clickable row in a popup ([`crate::popup::row`]): a [`cell`] whose focus
/// ring is the accent.
pub fn row(palette: Palette) -> cosmic::theme::Button {
    cell_ringed(palette.fg(), palette.accent(), ROW_CORNERS)
}

fn cell_ringed(text_color: Color, ring_color: Color, radius: [f32; 4]) -> cosmic::theme::Button {
    let style = move |focused: bool| {
        let (border_width, border_color) = ring(focused, ring_color);
        cosmic::widget::button::Style {
            shadow_offset: cosmic::iced::Vector::ZERO,
            background: None,
            overlay: None,
            border_radius: radius.into(),
            border_width,
            border_color,
            outline_width: 0.0,
            outline_color: Color::TRANSPARENT,
            icon_color: Some(text_color),
            text_color: Some(text_color),
        }
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, _theme| style(focused)),
        hovered: Box::new(move |focused, _theme| style(focused)),
        pressed: Box::new(move |focused, _theme| style(focused)),
        disabled: Box::new(move |_theme| style(false)),
    }
}

/// Font used for normal bar text.
///
/// Unless the config names a family, COSMIC resolves this from the desktop's
/// interface-font setting, so the bar follows the system instead of replacing
/// it with a bar-specific face; only the configured weight is adjusted.
pub fn font(family: Option<&str>, bold: bool) -> Font {
    let mut font = cosmic::font::default();
    if let Some(family) = family {
        font.family = Family::Name(intern(family));
    }
    font.weight = if bold { Weight::Bold } else { Weight::Normal };
    font
}

/// A family name as the `'static` str a [`Font`] holds. Each distinct name is
/// leaked once, however often the config is reloaded with it.
fn intern(name: &str) -> &'static str {
    static NAMES: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut names = NAMES.lock().expect("font name table poisoned");
    if let Some(&known) = names.iter().find(|&&known| known == name) {
        return known;
    }
    let leaked: &'static str = Box::leak(name.into());
    names.push(leaked);
    leaked
}

/// Nerd-font family used for glyph icons, `CommitMono Nerd Font Mono` unless
/// the config names another.
///
/// The *Mono* variant matters. In the plain `CommitMono Nerd Font`, every icon
/// advances one cell (0.6em) but its ink is drawn at its natural width - 0.5em
/// for a thermometer, a full 1.0em for the wifi fan, which overflows the cell by
/// 0.4em and crowds whatever follows it. The Mono variant squeezes every icon to
/// the cell (ink 0.599em of a 0.600em advance, side bearings 0.001em).
pub fn icon_font(family: &str, bold: bool) -> Font {
    Font {
        family: Family::Name(intern(family)),
        weight: if bold { Weight::Bold } else { Weight::Normal },
        ..Font::DEFAULT
    }
}

/// Fonts follow both startup configuration and live configuration reloads.
static SYSTEM_FONT: std::sync::LazyLock<std::sync::RwLock<Font>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(font(None, true)));

/// Apply the config's text and icon fonts, at startup and on every reload.
pub fn set_fonts(config: &crate::config::Config) {
    let bold = config.font_weight_bold;
    *SYSTEM_FONT.write().expect("system font lock poisoned") = font(config.font.as_deref(), bold);
    *ICON_FONT.write().expect("icon font lock poisoned") = icon_font(&config.icon_font, bold);
}

pub fn bar_font() -> Font {
    *SYSTEM_FONT.read().expect("system font lock poisoned")
}

/// The icon font, updated so icon-only widgets use the configured
/// weight without changing the system font used by normal text.
static ICON_FONT: std::sync::LazyLock<std::sync::RwLock<Font>> = std::sync::LazyLock::new(|| {
    std::sync::RwLock::new(icon_font("CommitMono Nerd Font Mono", true))
});

fn bar_icon_font() -> Font {
    *ICON_FONT.read().expect("icon font lock poisoned")
}

/// How much a line of popup text weighs. A popup is all one size range, so
/// weight is most of what tells its title from its rows and its rows from
/// their detail; with every line in the bar's own weight (bold by default) a
/// section label, a device name and the detail beside it read as one thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emphasis {
    /// The card's title: bold when the config asks for bold text, and
    /// otherwise a step above regular, so a card still has a title.
    Title,
    /// A row's own name, a value, a section label: a step under the title.
    Strong,
    /// Detail, labels beside values, notes: the face's regular weight.
    Quiet,
}

/// Text in the system interface font at `emphasis`, a ladder that keeps its
/// shape whether the config asks for bold or regular text.
pub fn text_as<'a>(
    content: impl Into<std::borrow::Cow<'a, str>> + 'a,
    emphasis: Emphasis,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    let font = bar_font();
    let bold = font.weight == Weight::Bold;
    let weight = match (emphasis, bold) {
        (Emphasis::Title, true) => Weight::Bold,
        (Emphasis::Title, false) | (Emphasis::Strong, true) => Weight::Semibold,
        (Emphasis::Strong, false) => Weight::Medium,
        (Emphasis::Quiet, _) => Weight::Normal,
    };
    cosmic::widget::text(content).font(Font { weight, ..font })
}

/// Text in the system interface font.
pub fn text<'a>(
    content: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    cosmic::widget::text(content).font(bar_font())
}

/// Text rendered with the bar's Nerd Font icon face.
pub fn icon_text<'a>(
    content: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    cosmic::widget::text(content).font(bar_icon_font())
}

/// Gap between a module's glyph *ink* and its system-font text, in logical
/// pixels. A fixed gap keeps icon bearings from changing the spacing between
/// modules.
pub const GLYPH_GAP: f32 = 6.0;

/// Icons in the Mono nerd variant fill exactly one text cell, so at the text's
/// own size they read smaller than the digits beside them; this brings the ink
/// back to the height a Nerd Font icon normally has.
const GLYPH_SCALE: f32 = 1.2;

/// A module's bar label: nerd-font glyph, gap, text. Both halves share one
/// class, so a call site still colours a single thing.
///
/// The gap is measured to the glyph's ink, not to its cell: a narrow icon in a
/// mono cell carries empty space on its right, and a fixed row spacing would
/// hand a thermometer twice the gap a memory chip gets.
pub fn label<'a, Message: 'a>(
    glyph: impl Into<std::borrow::Cow<'a, str>> + 'a,
    rest: impl Into<std::borrow::Cow<'a, str>> + 'a,
    size: f32,
    class: cosmic::theme::Text,
) -> cosmic::Element<'a, Message> {
    let glyph = glyph.into();
    let rest = rest.into();
    // Nothing to sit beside: the gap and the empty text run would pad the cell
    // on the right and push the icon off its centre.
    if rest.is_empty() {
        return glyph_only(glyph, size).class(class).into();
    }
    let bearing = crate::glyph::right_bearing(&glyph) * size * GLYPH_SCALE;
    cosmic::widget::Row::new()
        .push(glyph_text(glyph, size).class(class))
        .push(text(rest).size(size).class(class))
        .spacing((GLYPH_GAP - bearing).max(0.0))
        .align_y(cosmic::iced::Alignment::Center)
        .into()
}

/// Advance of one character in the Nerd Font's monospaced icon cell.
const MONO_ADVANCE: f32 = 0.6;

/// A bar label whose text keeps a fixed field, so the island does not resize as
/// the digits change and shove the centre of the bar around — waybar's
/// `min-length`, without its cost: padding the *string* to that width would put
/// a whole space between the glyph and a two-digit number, and none in front of
/// a three-digit one.
///
/// What the module actually shows is centred inside the reservation, the way a
/// GTK label with a `min-length` sat in its box: a short value then leaves half
/// its slack at each edge of the cell instead of piling all of it against the
/// right one, where it read as a section with more padding than its neighbours.
///
/// `widest` is the widest text the module can produce (`"100°C"` for a
/// temperature), not a guess. It is measured in the bar's font with every digit
/// tried (see [`crate::reserve`]), so its digits only have to be the right
/// *count*. The glyph's share is its fixed mono cell plus the largest gap any
/// glyph can be given, so a glyph that changes with the value (a battery
/// filling up) does not move the width either.
pub fn label_fixed<'a>(
    glyph: impl Into<std::borrow::Cow<'a, str>> + 'a,
    rest: impl Into<std::borrow::Cow<'a, str>> + 'a,
    widest: impl Into<std::borrow::Cow<'a, str>>,
    size: f32,
    class: cosmic::theme::Text,
) -> cosmic::Element<'a, crate::bar::Message> {
    let glyph = glyph.into();
    let bearing = crate::glyph::right_bearing(&glyph) * size * GLYPH_SCALE;
    let gap = (GLYPH_GAP - bearing).max(0.0);
    let row = cosmic::widget::Row::new()
        .push(glyph_text(glyph, size).class(class))
        .push(text(rest).size(size).class(class))
        .spacing(gap)
        .align_y(cosmic::iced::Alignment::Center);
    crate::reserve::reserve(
        row,
        widest,
        bar_font(),
        size,
        MONO_ADVANCE * GLYPH_SCALE * size + GLYPH_GAP,
    )
}

/// Bare text that keeps the width of `widest`, for a reading with no glyph of
/// its own: the battery beside a bluetooth device's icon.
pub fn text_fixed<'a>(
    content: impl Into<std::borrow::Cow<'a, str>> + 'a,
    widest: impl Into<std::borrow::Cow<'a, str>>,
    size: f32,
    class: cosmic::theme::Text,
) -> cosmic::Element<'a, crate::bar::Message> {
    crate::reserve::reserve(
        text(content).size(size).class(class),
        widest,
        bar_font(),
        size,
        0.0,
    )
}

/// A standalone glyph, sized like the ones inside labels: the cells that are
/// nothing but an icon (launcher, power, the idle inhibitor) have to match.
pub fn glyph_text<'a>(
    glyph: impl Into<std::borrow::Cow<'a, str>> + 'a,
    size: f32,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    icon_text(glyph).size(size * GLYPH_SCALE)
}

/// Icon-only cells: a lone glyph has no digits to sit level with, so it is drawn
/// at the size a Nerd Font icon is meant to have instead of the size that keeps
/// its ink in line with text. At the label size a bell or a wifi arc alone in a
/// cell reads as shrunken.
const GLYPH_ONLY_SCALE: f32 = 1.45;

pub fn glyph_only<'a>(
    glyph: impl Into<std::borrow::Cow<'a, str>> + 'a,
    size: f32,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    icon_text(glyph).size(size * GLYPH_ONLY_SCALE).line_height(
        cosmic::iced::widget::text::LineHeight::Absolute(cosmic::iced::Pixels(
            size * GLYPH_ONLY_SCALE,
        )),
    )
}

/// Gap between the readings of one cell: a sparkline and its number, a meter
/// and its size. Tighter than [`GLYPH_GAP`], so the parts read as one reading.
pub const READING_GAP: f32 = 4.0;

/// A cell drawn as a glyph and then shapes and numbers (a sparkline, a meter):
/// the glyph in `glyph_color`, its ink [`GLYPH_GAP`] from the first reading
/// as in [`label`], and the readings [`READING_GAP`] apart.
pub fn lead<'a>(
    glyph: &'a str,
    size: f32,
    glyph_color: Color,
    readings: impl IntoIterator<Item = cosmic::Element<'a, crate::bar::Message>>,
) -> cosmic::Element<'a, crate::bar::Message> {
    let bearing = crate::glyph::right_bearing(glyph) * size * GLYPH_SCALE;
    let readings = readings.into_iter().fold(
        cosmic::widget::Row::new()
            .spacing(READING_GAP)
            .align_y(cosmic::iced::Alignment::Center),
        cosmic::widget::Row::push,
    );
    cosmic::widget::Row::new()
        .push(glyph_text(glyph, size).class(cosmic::theme::Text::Color(glyph_color)))
        .push(readings)
        .spacing((GLYPH_GAP - bearing).max(0.0))
        .align_y(cosmic::iced::Alignment::Center)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faint_text_has_readable_contrast_in_both_builtin_palettes() {
        assert!((contrast(Palette::MOCHA.overlay0, Palette::MOCHA.base) - 3.358).abs() < 0.001);
        assert!((contrast(Palette::LATTE.overlay0, Palette::LATTE.base) - 2.302).abs() < 0.001);
        for palette in [Palette::MOCHA, Palette::LATTE, Palette::system()] {
            assert!(contrast(palette.faint(), palette.base) >= 4.5);
        }
        assert_eq!(Palette::MOCHA.faint(), Palette::MOCHA.subtext0);
        assert_eq!(Palette::LATTE.faint(), Palette::LATTE.text);
    }

    #[test]
    fn unreadable_custom_text_roles_fall_back_across_light_and_dark_bases() {
        for channel in 0..=255 {
            let base = c(channel, channel, channel);
            let palette = Palette {
                base,
                overlay0: base,
                subtext0: base,
                text: base,
                ..Palette::MOCHA
            };
            assert!(contrast(palette.faint(), base) >= 4.5);
        }
    }
}
