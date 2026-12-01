//! Per-output workspaces, driven by niri's IPC event stream.
//!
//! waybar could only draw `●`/`○` and had no idea which workspaces held
//! windows. Here the compositor pushes the whole workspace table plus window
//! placement, so a dot can say *empty*, *occupied*, *visible*, *focused* and
//! *urgent* apart, a click focuses that workspace, and scrolling over the
//! module walks the workspaces of the output the pointer is on.
//!
//! Under `workspace_windows = true` an occupied workspace is a capsule holding
//! its windows' icons in niri's column order instead, so the strip says which
//! window is where without a separate taskbar. A click on an icon focuses that
//! window, a middle click closes it, a click on the capsule focuses the
//! workspace, and the popup is the window list, grouped by workspace.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cosmic::app::Task;
use cosmic::iced::keyboard::{Key, Modifiers};
use cosmic::iced::{Alignment, Background, Border, Color, Shadow, Subscription, mouse};
use cosmic::widget;
use cosmic::{Apply, Element};

use crate::bar::Message;
use crate::focus::Keyed;
use crate::modules::niri::{self, Model, Needs, Space, Verb, Win};
use crate::modules::taskbar::{self, STRIP_SHARE, Source};
use crate::modules::{Ctx, ModuleEvent};
use crate::theme::{Island, Palette};

/// mantle, the same role the waybar `#workspaces` island had.
pub const ISLAND: Island = Island::Start;

/// Pill corner radius; the pills sit inside the island so they stay tighter.
const PILL_RADIUS: f32 = 9.0;
/// The waybar `format-icons` this module inherits (`●` for the workspace you
/// are on, `○` for the rest), drawn instead of typed: a glyph sits where its
/// font's metrics put it, which at bar size is visibly off-centre. Sized from
/// the bar's text so it tracks `font_size` the way the glyph did.
const DOT_RATIO: f32 = 0.42;
const DOT_MIN: f32 = 5.0;
/// Ring thickness for a workspace you are not on.
const DOT_RING: f32 = 1.5;
/// Space around a dot inside its own cell, so the hover and active fills read as
/// a circle centred in the bar instead of a bar-tall oval.
const DOT_PAD: f32 = 5.0;
/// A named workspace keeps waybar's capsule: room for text on both sides.
const NAME_PAD_Y: f32 = 2.0;
const NAME_PAD_X: f32 = 6.0;
/// Gap between two workspaces in the strip.
const SPACING: f32 = 3.0;
/// A touchpad can emit dozens of scroll events per flick; one workspace step
/// per this window keeps a flick from crossing the whole monitor.
const SCROLL_INTERVAL: Duration = Duration::from_millis(180);

/// Icons a capsule shows before the rest of its windows become `+N`.
const MAX_ICONS: usize = 4;
/// Inside a capsule: the padding at its ends, and the gap between its label
/// and each icon.
const CAPSULE_PAD_X: f32 = 5.0;
const CAPSULE_GAP: f32 = 3.0;
/// The ring an urgent window's icon wears, and the room every icon keeps for
/// it so an icon does not shift when its window starts asking for attention.
const RING: f32 = 1.5;
const ICON_RADIUS: f32 = 4.0;
/// The bar under the focused window's icon. Every icon keeps the room, and the
/// same again above it, so the icons stay centred on the capsule.
const MARK: f32 = 2.0;
/// The mark is this much narrower than the icon at each end.
const MARK_INSET: f32 = 3.0;
/// The focused window's title only appears on an output at least this wide;
/// a narrower bar needs the room for its cells.
const TITLE_MIN_WIDTH: f32 = 1600.0;
const TITLE_LIMIT: usize = 48;
const TITLE_GAP: f32 = 10.0;
/// Average advance of the bar's text in ems, to budget labels before layout.
/// An estimate, but a conservative one for digits and short names, and the
/// budget is a share of the bar rather than an edge.
const ADVANCE: f32 = 0.6;

#[derive(Debug, Clone)]
pub enum Event {
    /// A dot, a capsule or an icon in the strip was clicked, or a row of the
    /// window list (`from_popup`, which closes the list once it has picked).
    Act { verb: Verb, from_popup: bool },
    /// The pointer scrolled over the module on `output`. The name is the one
    /// the row was keyed by, so the frame that built the closure did not have
    /// to copy it.
    Cycle {
        output: Option<Arc<str>>,
        forward: bool,
    },
    /// Result of an action. With dots there is no popup to show a refusal, so
    /// it goes to the taskbar's; with capsules, the window list shows it.
    Acted(Source, Result<(), String>),
    /// Enter on a filtered list with no row focused: the first window shown.
    Pick,
    /// The window list closed.
    Dismissed,
}

#[derive(Debug, Default)]
pub struct State {
    model: Model,
    /// What the placed niri modules need of the shared stream.
    needs: Needs,
    /// `workspace_windows`: capsules with icons rather than dots.
    windows: bool,
    /// `workspace_title`: the visible window's title beside the strip.
    title: bool,
    /// With dots: the last action failed and the taskbar was told, so the next
    /// one that works has to tell it too.
    failing: bool,
    /// With capsules: the last failed action, shown in the window list until
    /// its kind next works, niri reconnects or the list closes.
    failure: Option<(Source, String)>,
    /// Rate limit for pointer scrolling, see [`SCROLL_INTERVAL`].
    last_cycle: Option<Instant>,
    /// What has been typed into the window list.
    filter: niri::Filter,
}

impl State {
    /// The compositor's event stream is the module's only source, and it is
    /// shared with the taskbar: see [`niri`]. Nothing is gated on the popup,
    /// because the stream already carries everything the window list shows.
    pub fn subscription(&self, _open: bool) -> Subscription<Message> {
        niri::subscription(self.needs)
    }

    /// The window list reads typing, for its filter.
    pub fn claims(&self) -> crate::focus::Claims {
        self.filter.claims()
    }

    /// A key for the window list's filter; see [`niri::Filter`].
    pub fn key(&mut self, key: &Key, modifiers: Modifiers, text: Option<&str>) -> Keyed {
        self.filter
            .key(key, modifiers, text, event_message(Event::Pick))
    }

    /// The config's say, from `Modules::configure`. Icons are only resolved
    /// while capsules are placed to draw them.
    pub fn configure(&mut self, needs: Needs, placed: bool, windows: bool, title: bool) {
        self.needs = needs;
        self.windows = windows;
        self.title = title;
        self.model.set_icons(placed && windows);
        if !windows {
            self.failure = None;
        }
    }

    /// One event from niri's stream.
    pub fn niri(&mut self, event: &niri::Event) {
        if self.model.update(event) {
            self.failure = None;
        }
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Act { verb, from_popup } => {
                let act = act(verb);
                if from_popup && verb.closes_popup() {
                    return Task::batch([act, Task::done(cosmic::Action::App(Message::ClosePopup))]);
                }
                return act;
            }
            Event::Cycle { output, forward } => {
                let now = Instant::now();
                if self
                    .last_cycle
                    .is_some_and(|last| now.duration_since(last) < SCROLL_INTERVAL)
                {
                    return Task::none();
                }
                let Some(target) = self.step(output.as_deref(), forward) else {
                    return Task::none();
                };
                self.last_cycle = Some(now);
                return act(Verb::FocusWorkspace(target));
            }
            Event::Acted(source, result) if self.windows => match result {
                Err(error) => {
                    log::warn!("niri: {}: {error}", source.what());
                    self.failure = Some((source, error));
                }
                Ok(()) => {
                    if self.failure.as_ref().is_some_and(|(failed, _)| *failed == source) {
                        self.failure = None;
                    }
                }
            },
            // The dots have no popup of their own; the taskbar's shows it. A
            // success only travels after a failure, so a working click costs
            // nothing beyond itself.
            Event::Acted(source, result) => {
                let failed = result.is_err();
                if failed || std::mem::take(&mut self.failing) {
                    self.failing = failed;
                    return Task::done(cosmic::Action::App(Message::Module(
                        ModuleEvent::Taskbar(taskbar::Event::Ipc(source, result)),
                    )));
                }
            }
            Event::Pick => {
                if let Some(id) = self.filter.picked() {
                    return self.update(Event::Act {
                        verb: Verb::FocusWindow(id),
                        from_popup: true,
                    });
                }
            }
            Event::Dismissed => {
                self.failure = None;
                self.filter.clear();
            }
        }
        Task::none()
    }

    /// The workspace a scroll lands on, if it moves at all. Scrolling walks
    /// the output under the pointer, which is not necessarily the focused
    /// one, so the step is resolved here and sent as an absolute id.
    fn step(&self, output: Option<&str>, forward: bool) -> Option<u64> {
        // The focused workspace's output, when the bar has no name of its own.
        let output = output.or_else(|| {
            let focused = self.model.spaces(None).iter().find(|space| space.focused)?;
            self.model.output_of(focused.id)
        });
        let row = self.model.spaces(output);
        let current = row.iter().position(|space| space.active)?;
        // No wrap-around, matching niri's own focus-workspace-up and -down
        // binds.
        let step = if forward {
            current.saturating_add(1).min(row.len().saturating_sub(1))
        } else {
            current.saturating_sub(1)
        };
        (step != current).then(|| row[step].id)
    }

    /// One dot or capsule per workspace on this frame's output. `None` hides
    /// the module while niri has not told us anything yet, so no empty island
    /// shows up.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let spaces = self.model.spaces(ctx.output.as_deref());
        if spaces.is_empty() {
            return None;
        }
        // The shared name, so the scroll closure costs a refcount bump rather
        // than a copy of the name per frame.
        let output = ctx
            .output
            .as_deref()
            .and_then(|name| self.model.output_name(name))
            .cloned();

        let mut row = widget::Row::new().spacing(SPACING).align_y(Alignment::Center);
        let cap = match (self.windows, ctx.width) {
            (true, Some(width)) => fit(
                spaces
                    .iter()
                    .map(|space| (space.windows.len(), space.label.chars().count())),
                width * STRIP_SHARE,
                &Metrics::of(ctx),
            ),
            _ => MAX_ICONS,
        };
        for space in spaces {
            row = row.push(match (self.windows, space.windows.is_empty()) {
                (true, false) => self.capsule(space, cap, ctx),
                (true, true) => self.pill(space, false, ctx),
                (false, occupied) => self.pill(space, !occupied, ctx),
            });
        }

        // Scrolling belongs to the whole strip, not to one workspace; the
        // workspaces capture clicks before this ever sees them.
        let strip = widget::mouse_area(row).on_scroll(move |delta| {
            event_message(Event::Cycle {
                output: output.clone(),
                // Wheel up goes to the previous workspace, matching the
                // direction niri's own scroll binds use.
                forward: scrolled_down(delta),
            })
        });
        Some(match self.title(ctx) {
            Some(title) => widget::Row::new()
                .push(strip)
                .push(title)
                .spacing(TITLE_GAP)
                .align_y(Alignment::Center)
                .into(),
            None => strip.into(),
        })
    }

    /// A workspace as a dot, or as its name when it has one: the strip without
    /// windows, and an empty workspace's place in the strip with them.
    fn pill<'a>(&'a self, space: &'a Space, occupied: bool, ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let style = Style::of(space, occupied, self.model.connected());
        let text_color = style.colors(palette).0;
        let focus = event_message(Event::Act {
            verb: Verb::FocusWorkspace(space.id),
            from_popup: false,
        });
        match &space.name {
            // A named workspace is a capsule around its text, so it keeps
            // waybar's pill shape and fills the island's height.
            Some(name) => crate::fill::fill(
                crate::theme::text(&**name)
                    .size(ctx.font_size)
                    .align_y(Alignment::Center)
                    .apply(widget::button::custom)
                    .padding([NAME_PAD_Y, NAME_PAD_X])
                    .class(crate::theme::cell(text_color, [PILL_RADIUS; 4]))
                    .on_press(focus),
                style.fill(palette),
                [PILL_RADIUS; 4],
            ),
            // A dot is lit by a circle centred in the bar, not by its own
            // cell: the cell is as tall as the bar, so filling it would draw
            // an oval around a round dot. Clicks still belong to the whole
            // cell, which is why the dot is not simply padded.
            None => crate::fill::spot(
                dot(style, palette, ctx)
                    .apply(widget::button::custom)
                    .padding([0.0, DOT_PAD])
                    .class(crate::theme::cell(text_color, [0.0; 4]))
                    .on_press(focus),
                style.fill(palette),
                dot_size(ctx) + 2.0 * DOT_PAD,
            ),
        }
    }

    /// An occupied workspace as a capsule: its label, then up to `cap` of its
    /// windows in column order, then `+N` for the rest.
    fn capsule<'a>(&'a self, space: &'a Space, cap: usize, ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let connected = self.model.connected();
        let look = Capsule::of(space, connected, palette);
        let size = strip_icon_size(ctx);
        let height = capsule_height(size);
        let radius = [height / 2.0; 4];

        let mut content = widget::Row::new()
            .spacing(CAPSULE_GAP)
            .align_y(Alignment::Center)
            .push(
                crate::theme::text(&*space.label)
                    .size(ctx.small())
                    .class(cosmic::theme::Text::Color(look.label)),
            );
        let shown = space.windows.len().min(cap);
        // A window's hover lifts from the capsule it sits on, not the island.
        let under = look.background.unwrap_or_else(|| island(palette));
        for win in space.windows[..shown].iter().filter_map(|id| self.model.window(*id)) {
            content = content.push(self.window(win, size, under, connected, ctx));
        }
        let hidden = space.windows.len() - shown;
        if hidden > 0 {
            content = content.push(
                crate::theme::text(niri::more(hidden))
                    .size(ctx.small())
                    .class(cosmic::theme::Text::Color(palette.muted())),
            );
        }

        let capsule = crate::fill::fill(
            content
                .apply(widget::container)
                .height(height)
                .align_y(Alignment::Center)
                .apply(widget::button::custom)
                .padding([0.0, CAPSULE_PAD_X])
                .class(crate::theme::cell(look.label, radius))
                .on_press(event_message(Event::Act {
                    verb: Verb::FocusWorkspace(space.id),
                    from_popup: false,
                })),
            crate::fill::Fill {
                base: look.background,
                over: Some(palette.hover_over(under)),
                pressed: Some(palette.press_over(under)),
            },
            radius,
        );
        match look.ring {
            // Shown on another output: outlined, so it reads as on screen
            // without competing with the focused workspace's fill.
            Some(color) => capsule
                .apply(widget::container)
                .class(ring(color, 1.0, height / 2.0))
                .into(),
            None => capsule,
        }
    }

    /// One window in a capsule: its icon, ringed in red while it asks for
    /// attention, with a bar under it while it has the keyboard.
    fn window<'a>(
        &'a self,
        win: &'a Win,
        size: u16,
        under: Color,
        connected: bool,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let urgent = (win.urgent && connected).then_some(palette.red);
        let tile = self
            .model
            .icon(win, size)
            .apply(widget::container)
            .padding(RING)
            .class(ring(urgent.unwrap_or(Color::TRANSPARENT), RING, ICON_RADIUS));
        let mark_width = (f32::from(size) + 2.0 * RING - 2.0 * MARK_INSET).max(MARK);
        let mark = widget::space::horizontal()
            .width(mark_width)
            .height(MARK)
            .apply(widget::container)
            .class(bar(match win.focused && connected {
                true => palette.accent(),
                false => Color::TRANSPARENT,
            }));
        let item = widget::Column::new()
            .push(widget::space::vertical().height(MARK))
            .push(tile)
            .push(mark)
            .align_x(Alignment::Center)
            .apply(widget::button::custom)
            .padding(0)
            .class(crate::theme::cell(palette.fg(), [ICON_RADIUS; 4]))
            .on_press(event_message(Event::Act {
                verb: Verb::FocusWindow(win.id),
                from_popup: false,
            }));
        let item = crate::fill::fill(
            item,
            crate::fill::Fill {
                base: None,
                over: Some(palette.hover_over(under)),
                pressed: Some(palette.press_over(under)),
            },
            [ICON_RADIUS; 4],
        );
        // As in the taskbar: a compositor request with the exact window id.
        widget::mouse_area(item)
            .on_middle_press(event_message(Event::Act {
                verb: Verb::CloseWindow(win.id),
                from_popup: false,
            }))
            .into()
    }

    /// The title of the window this output is showing, beside the strip, when
    /// asked for and the output has the room.
    fn title(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        if !(self.windows && self.title && ctx.width? >= TITLE_MIN_WIDTH) {
            return None;
        }
        let space = self.model.visible(ctx.output.as_deref())?;
        let win = self.model.window(space.active_window?)?;
        Some(
            crate::theme::text(crate::popup::elide(win.title(), TITLE_LIMIT))
                .size(ctx.body())
                .class(cosmic::theme::Text::Color(ctx.palette.muted()))
                .into(),
        )
    }

    /// With capsules the window list is this module's popup, so a right click
    /// opens it. Mirrors `popup`'s own test, so the bar can ask which cells
    /// are clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.windows
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        self.windows.then(|| {
            self.model.window_card(
                ctx,
                |verb| {
                    event_message(Event::Act {
                        verb,
                        from_popup: true,
                    })
                },
                &self.filter,
                self.failure
                    .as_ref()
                    .map(|(source, error)| (source.what(), error.as_str())),
            )
        })
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }
}

/// How a capsule is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Capsule {
    label: Color,
    background: Option<Color>,
    ring: Option<Color>,
}

impl Capsule {
    fn of(space: &Space, connected: bool, palette: Palette) -> Self {
        let label = if !connected {
            palette.overlay0
        } else if space.urgent {
            palette.red
        } else if space.focused {
            palette.accent()
        } else {
            palette.muted()
        };
        Self {
            label,
            background: (connected && space.focused).then_some(palette.surface0),
            ring: (connected && space.active && !space.focused).then_some(palette.surface1),
        }
    }
}

/// What the strip's widths are estimated from, before layout.
#[derive(Debug, Clone, Copy)]
struct Metrics {
    /// One icon with its ring, and the gap before it.
    icon: f32,
    /// One character of a label or a `+N`.
    char: f32,
    /// A capsule's ends.
    pad: f32,
    gap: f32,
    /// An empty workspace's dot cell.
    dot: f32,
}

impl Metrics {
    fn of(ctx: &Ctx) -> Self {
        Self {
            icon: f32::from(strip_icon_size(ctx)) + 2.0 * RING,
            char: ctx.small() * ADVANCE,
            pad: 2.0 * CAPSULE_PAD_X,
            gap: CAPSULE_GAP,
            dot: dot_size(ctx) + 2.0 * DOT_PAD,
        }
    }

    /// The strip's width with at most `cap` icons per capsule, for workspaces
    /// given as (windows, label characters).
    fn width(&self, spaces: impl Iterator<Item = (usize, usize)>, cap: usize) -> f32 {
        let mut count = 0usize;
        let total: f32 = spaces
            .inspect(|_| count += 1)
            .map(|(windows, label)| {
                if windows == 0 {
                    return self.dot;
                }
                let shown = windows.min(cap);
                let more = match windows - shown {
                    0 => 0.0,
                    hidden => self.gap + (digits(hidden) + 1) as f32 * self.char,
                };
                self.pad + label as f32 * self.char + shown as f32 * (self.gap + self.icon) + more
            })
            .sum();
        total + count.saturating_sub(1) as f32 * SPACING
    }
}

fn digits(n: usize) -> usize {
    n.checked_ilog10().map_or(1, |log| log as usize + 1)
}

/// The most icons per capsule that keeps the strip inside `budget`, down to
/// none at all (a capsule of a label and `+N`). Every capsule gets the same
/// cap: one busy workspace folding first would make its neighbours look
/// emptier than it is.
fn fit(spaces: impl Iterator<Item = (usize, usize)> + Clone, budget: f32, metrics: &Metrics) -> usize {
    (1..=MAX_ICONS)
        .rev()
        .find(|cap| metrics.width(spaces.clone(), *cap) <= budget)
        .unwrap_or(0)
}

/// The strip's icons sit inside a capsule inside the island, so they are a
/// step smaller than the taskbar's.
fn strip_icon_size(ctx: &Ctx) -> u16 {
    ((ctx.height as f32 * 0.55).round() as u16).clamp(10, 22)
}

/// The icon, its ring, and the mark's room above and below.
fn capsule_height(icon: u16) -> f32 {
    f32::from(icon) + 2.0 * RING + 2.0 * MARK
}

fn island(palette: Palette) -> Color {
    ISLAND.color(&palette).unwrap_or_else(|| palette.bar_bg())
}

/// An outline drawn inside its box.
fn ring(color: Color, width: f32, radius: f32) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| widget::container::Style {
        border: Border {
            radius: radius.into(),
            width,
            color,
        },
        ..Default::default()
    })
}

/// A solid rounded bar.
fn bar(color: Color) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| widget::container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: (MARK / 2.0).into(),
            ..Border::default()
        },
        ..Default::default()
    })
}

/// How a pill is painted. Ordered by precedence: urgency wins over focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Urgent,
    Focused,
    Visible,
    Occupied,
    Empty,
    /// The compositor is unreachable: keep the shape, drop the colour.
    Stale,
}

impl Style {
    fn of(space: &Space, occupied: bool, connected: bool) -> Self {
        if !connected {
            Self::Stale
        } else if space.urgent {
            Self::Urgent
        } else if space.focused {
            Self::Focused
        } else if space.active {
            Self::Visible
        } else if occupied {
            Self::Occupied
        } else {
            Self::Empty
        }
    }

    /// Foreground and background. The island already paints mantle, so an
    /// unfilled pill is transparent rather than mantle-coloured.
    fn colors(self, palette: Palette) -> (Color, Option<Color>) {
        match self {
            // waybar's CSS could only recolour the label; a filled pill reads
            // at a glance from across the screen.
            Self::Urgent => (palette.crust, Some(palette.red)),
            Self::Focused => (palette.crust, Some(palette.accent())),
            Self::Visible => (palette.accent(), Some(palette.surface1)),
            Self::Occupied => (palette.fg(), Some(palette.surface0)),
            Self::Empty => (palette.muted(), None),
            Self::Stale => (palette.overlay0, None),
        }
    }

    /// A solid dot means "there is something here": the workspace you are on,
    /// one visible on another output, or one holding windows. An empty
    /// workspace is a ring, which is what waybar's `○` said.
    fn filled(self) -> bool {
        !matches!(self, Self::Empty | Self::Stale)
    }

    /// A filled pill keeps its own colour under the pointer; an unfilled one
    /// lights up, which is the affordance waybar's `:hover` gave. The lift is
    /// measured from the island the pills sit on.
    fn fill(self, palette: Palette) -> crate::fill::Fill {
        let background = self.colors(palette).1;
        let island = ISLAND.color(&palette).unwrap_or_else(|| palette.bar_bg());
        crate::fill::Fill {
            base: background,
            over: background.or(Some(palette.hover_over(island))),
            pressed: background.or(Some(palette.press_over(island))),
        }
    }
}

/// The dot's diameter, from the bar's text size: it tracks `font_size` the way
/// the glyph it replaces did.
fn dot_size(ctx: &Ctx) -> f32 {
    (ctx.font_size * DOT_RATIO).round().max(DOT_MIN)
}

/// One workspace dot: a circle the bar draws itself, so it is centred on the
/// pill rather than wherever the font's baseline happens to fall.
fn dot<'a>(style: Style, palette: Palette, ctx: &Ctx) -> Element<'a, Message> {
    let color = style.colors(palette).0;
    let size = dot_size(ctx);
    let filled = style.filled();
    widget::space::horizontal()
        .width(size)
        .height(size)
        .apply(widget::container)
        .class(cosmic::theme::Container::custom(move |_theme| {
            cosmic::widget::container::Style {
                text_color: None,
                background: filled.then_some(Background::Color(color)),
                border: Border {
                    // Half the box is a circle for any renderer that clamps the
                    // radius, which is every one of them.
                    radius: (size / 2.0).into(),
                    width: if filled { 0.0 } else { DOT_RING },
                    color,
                },
                shadow: Shadow::default(),
                icon_color: None,
                snap: false,
            }
        }))
        .into()
}

fn scrolled_down(delta: mouse::ScrollDelta) -> bool {
    let y = match delta {
        mouse::ScrollDelta::Lines { y, .. } => y,
        // Pixel deltas come from touchpads; the sign is all we need.
        mouse::ScrollDelta::Pixels { y, .. } => y,
    };
    y < 0.0
}

/// Run one niri action off the UI thread and report back what kind it was.
fn act(verb: Verb) -> Task<Message> {
    match verb {
        Verb::FocusWorkspace(_) => niri::act(verb.action(), |result| {
            event_message(Event::Acted(Source::Workspaces, result))
        }),
        Verb::FocusWindow(_) | Verb::CloseWindow(_) => niri::act(verb.action(), |result| {
            event_message(Event::Acted(Source::Taskbar, result))
        }),
    }
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Workspaces(event))
}

#[cfg(test)]
mod tests {
    use niri_ipc::Event as NiriEvent;

    use super::*;
    use crate::modules::niri::tests::{feed, window, workspace};

    fn forwarded(task: &Task<Message>) -> bool {
        // A forwarded result is a ready task; nothing else here returns one.
        task.units() > 0
    }

    fn state(windows: bool) -> State {
        let mut state = State::default();
        state.configure(Needs::Detail, false, windows, false);
        let mut projector = niri::Projector::new(Needs::Detail);
        feed(
            &mut projector,
            &mut state.model,
            vec![
                NiriEvent::WorkspacesChanged {
                    workspaces: vec![
                        workspace(1, 1, "DP-1", true),
                        workspace(2, 2, "DP-1", false),
                        workspace(3, 3, "DP-1", false),
                        workspace(4, 1, "HDMI-A-1", true),
                    ],
                },
                NiriEvent::WindowsChanged {
                    windows: vec![window(10, 1, 1)],
                },
            ],
        );
        state
    }

    #[test]
    fn only_a_failure_and_the_success_after_it_reach_the_taskbar() {
        let mut state = state(false);
        let acted = |result| Event::Acted(Source::Workspaces, result);
        assert!(!forwarded(&state.update(acted(Ok(())))));
        assert!(forwarded(&state.update(acted(Err("refused".into())))));
        assert!(forwarded(&state.update(acted(Ok(())))));
        assert!(!forwarded(&state.update(acted(Ok(())))));
    }

    #[test]
    fn capsules_keep_their_own_failures_until_the_list_closes() {
        let mut state = state(true);
        assert!(state.has_popup());
        let task = state.update(Event::Acted(Source::Taskbar, Err("refused".into())));
        assert!(!forwarded(&task));
        assert_eq!(state.failure, Some((Source::Taskbar, "refused".into())));
        // A workspace switch working says nothing about a window action.
        let _ = state.update(Event::Acted(Source::Workspaces, Ok(())));
        assert!(state.failure.is_some());
        let _ = state.update(Event::Dismissed);
        assert!(state.failure.is_none());

        state.configure(Needs::Placement, true, false, false);
        assert!(!state.has_popup());
    }

    #[test]
    fn scrolling_walks_the_output_under_the_pointer_without_wrapping() {
        let state = state(false);
        assert_eq!(state.step(Some("DP-1"), true), Some(2));
        assert_eq!(state.step(Some("DP-1"), false), None);
        assert_eq!(state.step(Some("HDMI-A-1"), true), None);
        // No output name: the focused workspace's output.
        assert_eq!(state.step(None, true), Some(2));
    }

    fn metrics() -> Metrics {
        Metrics {
            icon: 16.0,
            char: 7.0,
            pad: 10.0,
            gap: 3.0,
            dot: 16.0,
        }
    }

    #[test]
    fn capsules_fold_icons_evenly_until_the_strip_fits() {
        let metrics = metrics();
        // Workspace 1 with six windows, 2 with two, and an empty 3.
        let spaces = [(6, 1), (2, 1), (0, 1)];
        let width = |cap| metrics.width(spaces.into_iter(), cap);
        // Four icons and `+2`, then two icons, then a dot.
        assert_eq!(
            width(4),
            (10.0 + 7.0 + 4.0 * 19.0 + 3.0 + 14.0) + (10.0 + 7.0 + 2.0 * 19.0) + 16.0 + 2.0 * 3.0
        );
        assert_eq!(fit(spaces.into_iter(), 1000.0, &metrics), 4);
        assert_eq!(fit(spaces.into_iter(), width(4) - 1.0, &metrics), 3);
        assert_eq!(fit(spaces.into_iter(), width(1), &metrics), 1);
        assert_eq!(fit(spaces.into_iter(), 10.0, &metrics), 0);
        // Fewer windows than the cap fold nothing.
        assert_eq!(width(4), metrics.width([(6, 1), (2, 1), (0, 1)].into_iter(), 4));
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
    }
}
