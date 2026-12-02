//! Groups: modules drawn as one island with one popup.
//!
//! A group is declared in the config (`[groups.status] members = [...]`) and
//! placed as `group:<name>`. Its members keep their own cells, wheels and
//! right-clicks. The group has one of two shapes:
//!
//! - quick settings: each member's cell opens the member's own popup, and the
//!   island ends in a cell of the group's own ([`cell`]) that opens the
//!   control center. That has a tile for each member that is a switch (Wi-Fi,
//!   Bluetooth, do not disturb, stay awake), then the sound levels (output,
//!   input) and the display levels (every display, and the brightness modes
//!   as chips) under headings. A tile's chevron, a heading or a device chip
//!   opens that member's menu in a second column beside it: the networks, the
//!   devices, the sound devices, the displays. A member that is only a switch
//!   is its tile, and on the bar only while it is on ([`member_cell`]). No
//!   media: the config keeps mpris and extensions out of a quick group
//!   ([`GroupLayout::quick_holds`]);
//! - tabs: a left click on any member opens the group's popup, one tab per
//!   member, on the clicked one. The cpu, memory and gpu tabs chart their
//!   history with mlq jobs' starts and ends marked on it, and share one
//!   process table sorted by the tab.
//!
//! The popup state is the group and its expanded member; see
//! [`crate::modules::Open`]. What a member streams only while its popup is
//! open, it streams while its part of the group's is drawn
//! ([`State::shows`]): a member folded away behind a tile costs what its cell
//! costs.

mod processes;

use std::borrow::Cow;
use std::sync::Arc;

use cosmic::app::Task;
use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::widget;
use cosmic::{Apply, Element};

use crate::bar::Message;
use crate::config::{Config, GroupLayout, Resolved};
use crate::modules::power::mlq;
use crate::modules::{Ctx, ModuleEvent, ModuleId, Modules, Open};
use crate::plot::Mark;
use crate::popup::{self, Card};

/// Members whose tab charts a history and shares the process table.
const CHARTED: [ModuleId; 3] = [ModuleId::Cpu, ModuleId::Memory, ModuleId::Gpu];
/// Members whose quick-settings controls need what the module reads only
/// while its popup is open: a display's level is a DDC read nobody makes
/// while the popup is shut.
const LIVE_IN_QUICK: [ModuleId; 1] = [ModuleId::Brightness];

/// nf-md-tune-variant: the control center's cell.
const CONTROL_CENTER: &str = "\u{f1542}";

/// Each quick-settings column's width: two tiles to a row, each a name and
/// what it is on; and the menu beside them.
pub const QUICK_COLUMN: f32 = 360.0;
/// A tile is two lines of text and its padding.
const TILE_HEIGHT: f32 = 44.0;
/// Process table columns, right-aligned.
const CPU_COLUMN: f32 = 44.0;
const SIZE_COLUMN: f32 = 56.0;
/// An mlq job's name on a chart mark, in characters.
const MARK_NAME: usize = 14;

#[derive(Debug, Clone)]
pub enum Event {
    Table(Arc<processes::Table>),
    /// mlq's queue, or `None` while mlqd cannot be reached.
    Queue(Option<mlq::Queue>),
}

/// The quick-settings tile of a member that is a switch.
pub struct Tile<'a> {
    pub glyph: &'static str,
    pub name: &'static str,
    /// What it is on, or that it is off.
    pub detail: Cow<'a, str>,
    pub on: bool,
    /// What pressing it does. `None` when it is not a switch (a wired link)
    /// or a change is in flight; pressing it then expands the member.
    pub toggle: Option<Message>,
}

#[derive(Debug, Default)]
pub struct State {
    /// As the config declares them; see [`State::configure`].
    groups: Vec<Resolved>,
    /// The process table, while a tab that shows it is on screen.
    table: Option<Arc<processes::Table>>,
    /// mlq's queue, while a charted tab is on screen.
    queue: Option<mlq::Queue>,
}

impl State {
    pub fn configure(&mut self, config: &Config) {
        self.groups = config.groups().to_vec();
    }

    fn get(&self, id: ModuleId) -> Option<&Resolved> {
        match id {
            ModuleId::Group(_) => self.groups.iter().find(|group| group.id == id),
            _ => None,
        }
    }

    /// How a group's popup is laid out; `None` for anything else.
    pub fn layout(&self, id: ModuleId) -> Option<GroupLayout> {
        self.get(id).map(|group| group.layout)
    }

    /// A group's members; empty for anything else.
    pub fn members(&self, id: ModuleId) -> &[ModuleId] {
        self.get(id).map_or(&[], |group| &group.members)
    }

    /// Whether `id`'s popup detail is drawn while `open` is on screen: its own
    /// popup, the expanded part of a group's, or quick settings whose sliders
    /// read what `id` only reads for its popup.
    pub fn shows(&self, open: Open, id: ModuleId) -> bool {
        open.id == id
            || open.expanded == Some(id)
            || self.get(open.id).is_some_and(|group| {
                group.layout == GroupLayout::Quick
                    && group.members.contains(&id)
                    && LIVE_IN_QUICK.contains(&id)
            })
    }

    /// See [`Modules::expanded`].
    pub fn expanded(
        &self,
        id: ModuleId,
        expanded: Option<ModuleId>,
        has_popup: impl Fn(ModuleId) -> bool,
    ) -> Option<ModuleId> {
        let group = self.get(id)?;
        let wanted = expanded.filter(|member| group.members.contains(member) && has_popup(*member));
        match group.layout {
            GroupLayout::Quick => wanted,
            GroupLayout::Tabs => wanted.or_else(|| {
                group
                    .members
                    .iter()
                    .copied()
                    .find(|&member| has_popup(member))
            }),
        }
    }

    /// Whether `open` shows the process table: a charted tab of a tabs group.
    pub fn table(&self, open: Option<Open>) -> bool {
        open.is_some_and(|open| {
            self.get(open.id)
                .is_some_and(|group| group.layout == GroupLayout::Tabs)
                && open
                    .expanded
                    .is_some_and(|member| CHARTED.contains(&member))
        })
    }

    /// The process table and mlq's queue, exactly while a charted tab is on
    /// screen; nothing otherwise.
    pub fn subscription(&self, open: Option<Open>) -> Subscription<Message> {
        if !self.table(open) {
            return Subscription::none();
        }
        Subscription::batch([
            Subscription::run(processes::stream),
            Subscription::run(mlq::watch).map(|queue| event_message(Event::Queue(queue))),
        ])
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Table(table) => self.table = Some(table),
            Event::Queue(queue) => self.queue = queue,
        }
        Task::none()
    }

    /// Drop what only an open charted tab keeps, so the next one does not
    /// open on a table minutes old.
    pub fn set_table(&mut self, table: bool) {
        if !table {
            self.table = None;
            self.queue = None;
        }
    }

    /// mlq jobs' starts and ends within a chart's span, as of `now_ms`.
    fn marks(&self, now_ms: i64, ctx: &Ctx) -> Vec<Mark> {
        let Some(queue) = &self.queue else {
            return Vec::new();
        };
        let palette = ctx.palette;
        let started = |id: i64, at: Option<i64>| {
            Some(Mark {
                slot: Mark::slot(now_ms, at?)?,
                color: palette.green,
                label: format!("#{id} started"),
            })
        };
        let running = queue
            .running
            .iter()
            .filter_map(|job| started(job.id, job.started_ms));
        let ended = queue.ended.iter().flat_map(|job| {
            let end = Mark::slot(now_ms, job.finished_ms).map(|slot| Mark {
                slot,
                color: match job.succeeded {
                    true => palette.green,
                    false => palette.red,
                },
                label: format!("{} ended", popup::elide(&job.name, MARK_NAME)),
            });
            [started(job.id, job.started_ms), end].into_iter().flatten()
        });
        running.chain(ended).collect()
    }

    /// An mlq job's name, while the queue still reports it.
    fn job_name(&self, id: i64) -> Option<&str> {
        let queue = self.queue.as_ref()?;
        queue
            .running
            .iter()
            .find(|job| job.id == id)
            .map(|job| job.name.as_str())
            .or_else(|| {
                queue
                    .ended
                    .iter()
                    .find(|job| job.id == id)
                    .map(|job| job.name.as_str())
            })
    }
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Group(event))
}

/// The popup of the group `id`, with `expanded`'s part open.
pub fn popup<'a>(
    modules: &'a Modules,
    id: ModuleId,
    expanded: Option<ModuleId>,
    ctx: &Ctx,
) -> Option<Element<'a, Message>> {
    let group = modules.group.get(id)?;
    if !modules.has_popup(id) {
        return None;
    }
    match group.layout {
        GroupLayout::Quick => quick(modules, &group.members, expanded, ctx),
        GroupLayout::Tabs => tabs(modules, &group.members, expanded, ctx),
    }
}

/// What expanding `member` from a popup whose expanded member is `expanded`
/// does: open it, or close it when it is the one open.
fn expand(expanded: Option<ModuleId>, member: ModuleId) -> Message {
    Message::Expand((expanded != Some(member)).then_some(member))
}

/// The cell a quick group draws of its own, last in its island: the control
/// center's.
pub fn cell(ctx: &Ctx) -> Element<'static, Message> {
    crate::theme::glyph_only(CONTROL_CENTER, ctx.font_size)
        .class(cosmic::theme::Text::Color(ctx.palette.fg()))
        .align_y(Alignment::Center)
        .into()
}

/// `member`'s cell in a quick group's island. A member with no popup of its
/// own that is a switch is its control-center tile: a cell beside it would
/// only repeat it, so it is on the bar just while it is on, which is when it
/// changes what the machine does (the stay-awake lock holding off sleep).
pub fn member_cell<'a>(
    modules: &'a Modules,
    member: ModuleId,
    ctx: &Ctx,
) -> Option<Element<'a, Message>> {
    match only_a_tile(modules, member) {
        true => None,
        false => modules.view(member, ctx),
    }
}

/// Whether a quick group's `member` is, as things stand, nothing its tile
/// does not already say: a switch, switched off, with no popup of its own.
fn only_a_tile(modules: &Modules, member: ModuleId) -> bool {
    !modules.has_popup(member) && tile_of(modules, member).is_some_and(|tile| !tile.on)
}

fn tile_of<'a>(modules: &'a Modules, member: ModuleId) -> Option<Tile<'a>> {
    match member {
        ModuleId::Network => modules.network.tile(),
        ModuleId::Bluetooth => modules.bluetooth.tile(),
        ModuleId::Notifications => modules.notifications.tile(),
        ModuleId::IdleInhibitor => Some(modules.idle_inhibitor.tile()),
        _ => None,
    }
}

/// Quick settings: the control center, and on its left the expanded member's
/// menu.
///
/// The control center reads top to bottom: tiles, the sound levels, the
/// display levels, the members that are none of these as rows, and updates as
/// the footer. Whatever opens a menu (a tile's chevron, a device chip, a
/// heading, a row) is marked while its menu is the one open, and pressing it
/// again puts the menu away. The bar places the popup for both columns
/// whether or not a menu is open, so opening one only fills space the popup
/// already had.
fn quick<'a>(
    modules: &'a Modules,
    members: &'a [ModuleId],
    expanded: Option<ModuleId>,
    ctx: &Ctx,
) -> Option<Element<'a, Message>> {
    let palette = ctx.palette;
    let mut tiles = Vec::new();
    let mut sound = None;
    let mut display = None;
    let mut others = popup::column();
    let mut other = false;
    for &member in members {
        if let Some(tile) = tile_of(modules, member) {
            tiles.push(tile_view(modules, member, tile, expanded, ctx));
            continue;
        }
        let open = expanded == Some(member);
        match member {
            ModuleId::Volume => {
                let levels = modules.volume.levels(ctx, expand(expanded, member), open);
                if !levels.is_empty() {
                    sound = Some(heading("Sound", member, expanded, ctx).extend(levels));
                }
            }
            ModuleId::Brightness => {
                let sliders = modules.brightness.sliders(ctx);
                if !sliders.is_empty() {
                    display = Some(
                        heading("Display", member, expanded, ctx)
                            .extend(sliders)
                            .push_maybe(
                                modules.brightness.mode_chips(ctx, expand(expanded, member)),
                            ),
                    );
                }
            }
            // The footer.
            ModuleId::Updates => {}
            member => {
                let Some(cell) = modules.view(member, ctx) else {
                    continue;
                };
                let line = widget::Row::new()
                    .push(cell)
                    .push(widget::space::horizontal().width(Length::Fill))
                    .push(popup::detail(crate::overflow::name(member), ctx))
                    .push_maybe(modules.has_popup(member).then(|| chevron(open, ctx)))
                    .spacing(popup::ROW_GAP)
                    .align_y(Alignment::Center);
                others = others.push(popup::row(
                    line,
                    palette,
                    modules.has_popup(member).then(|| expand(expanded, member)),
                ));
                other = true;
            }
        }
    }

    let mut center = Card::new();
    if !tiles.is_empty() {
        center = center.block(grid(tiles));
    }
    center = center.maybe(sound).maybe(display);
    if other {
        center = center.list(others);
    }
    if members.contains(&ModuleId::Updates) {
        center = center.maybe(
            modules
                .updates
                .footer(ctx, expand(expanded, ModuleId::Updates)),
        );
    }
    let center = crate::focus::pane(
        center
            .build()
            .apply(widget::container)
            .width(Length::Fixed(QUICK_COLUMN)),
    );
    // The menu opens on the left, where the popup grows (see
    // `Bar::placement`), and the control center stays the row's third child
    // whether or not one is open: opening or closing a menu leaves its widget
    // tree, and the keyboard focus in it, where they were.
    let (menu, divider): (Element<'a, Message>, Element<'a, Message>) =
        match expanded.and_then(|member| menu(modules, member, ctx)) {
            Some(menu) => (
                crate::focus::pane(
                    menu.apply(widget::container)
                        .width(Length::Fixed(QUICK_COLUMN)),
                ),
                // The rule the card draws between its blocks, upright.
                widget::divider::vertical::default().into(),
            ),
            None => (
                widget::space::horizontal().width(0).into(),
                widget::space::horizontal().width(0).into(),
            ),
        };
    Some(
        widget::Row::new()
            .push(menu)
            .push(divider)
            .push(center)
            .into(),
    )
}

/// The menu a quick-settings member opens beside the control center: `Some`
/// exactly when the member has a popup, which is what the bar sizes the popup
/// by (see `Bar::popup_widths`).
fn menu<'a>(modules: &'a Modules, member: ModuleId, ctx: &Ctx) -> Option<Element<'a, Message>> {
    match member {
        ModuleId::Volume => modules.volume.devices(ctx),
        ModuleId::Brightness => modules.brightness.menu(ctx),
        member => modules.popup(member, ctx),
    }
}

/// The heading over a section of the control center, which opens `member`'s
/// menu as the section's chips do.
fn heading<'a>(
    text: &'static str,
    member: ModuleId,
    expanded: Option<ModuleId>,
    ctx: &Ctx,
) -> widget::Column<'a, Message, cosmic::Theme> {
    let open = expanded == Some(member);
    let ink = match open {
        true => ctx.palette.fg(),
        false => ctx.palette.faint(),
    };
    let line = popup::split(
        popup::section(text, ctx).class(cosmic::theme::Text::Color(ink)),
        [chevron(open, ctx)
            .class(cosmic::theme::Text::Color(ink))
            .into()],
    );
    popup::column().push(popup::row(
        line,
        ctx.palette,
        Some(expand(expanded, member)),
    ))
}

/// Tiles two to a row.
fn grid(tiles: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    let mut grid = popup::column();
    let mut tiles = tiles.into_iter();
    while let Some(first) = tiles.next() {
        let second = tiles
            .next()
            .unwrap_or_else(|| widget::space::horizontal().width(Length::Fill).into());
        grid = grid.push(
            widget::Row::new()
                .push(first)
                .push(second)
                .spacing(popup::GAP)
                .width(Length::Fill),
        );
    }
    grid.into()
}

/// A tile: the switch, and beside it a chevron that expands the member.
fn tile_view<'a>(
    modules: &Modules,
    member: ModuleId,
    tile: Tile<'a>,
    expanded: Option<ModuleId>,
    ctx: &Ctx,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    let radius = crate::theme::TILE_RADIUS;
    let more = modules.has_popup(member).then(|| expand(expanded, member));
    let (text, faint) = match tile.on {
        true => (palette.crust, palette.crust.scale_alpha(0.7)),
        false => (palette.fg(), palette.faint()),
    };
    // Both lines are cut where the tile's width runs out, not at a character
    // count: the tile is a fixed height, so a detail that wrapped would show
    // the top half of its second line. `elide` only flattens line breaks here,
    // and hands the detail back as it was when there are none.
    let detail = match popup::elide(&tile.detail, usize::MAX) {
        Cow::Borrowed(_) => tile.detail,
        Cow::Owned(line) => Cow::Owned(line),
    };
    let label = widget::Row::new()
        .push(
            crate::theme::icon_text(tile.glyph)
                .size(ctx.font_size + 2.0)
                .class(cosmic::theme::Text::Color(text)),
        )
        .push(
            popup::lines()
                .push(popup::one_line(
                    popup::item(tile.name, ctx).class(cosmic::theme::Text::Color(text)),
                ))
                .push(popup::one_line(
                    popup::detail(detail, ctx).class(cosmic::theme::Text::Color(faint)),
                )),
        )
        .spacing(popup::ROW_GAP)
        .align_y(Alignment::Center)
        .apply(widget::container)
        .height(Length::Fill)
        .align_y(Alignment::Center);
    let main_radius = match more.is_some() {
        true => [radius, 0.0, 0.0, radius],
        false => [radius; 4],
    };
    let main = widget::button::custom(label)
        .padding([0.0, 9.0])
        .width(Length::Fill)
        .height(Length::Fill)
        .class(crate::theme::tile(palette, tile.on, main_radius))
        .on_press_maybe(tile.toggle.or_else(|| more.clone()));
    let mut row = widget::Row::new().push(main).spacing(1.0);
    if let Some(more) = more {
        row = row.push(
            widget::button::custom(
                // In the tile's own ink: the theme's text colour is close to
                // the accent a switched-on tile is filled with.
                chevron(expanded == Some(member), ctx)
                    .class(cosmic::theme::Text::Color(text))
                    .apply(widget::container)
                    .height(Length::Fill)
                    .align_y(Alignment::Center),
            )
            .padding([0.0, 7.0])
            .height(Length::Fill)
            .class(crate::theme::tile(
                palette,
                tile.on,
                [0.0, radius, radius, 0.0],
            ))
            .on_press(more),
        );
    }
    row.height(Length::Fixed(TILE_HEIGHT))
        .width(Length::FillPortion(1))
        .into()
}

/// What opens a member's menu beside the control center: pointing at where it
/// opens, and back once it is open.
fn chevron<'a>(open: bool, ctx: &Ctx) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    crate::theme::icon_text(match open {
        true => popup::CHEVRON_BACK,
        false => popup::CHEVRON_CLOSED,
    })
    .size(ctx.small())
}

/// Tabs: one per member with a popup, each its bar cell under its name, and
/// the expanded member's popup below; the charted ones with mlq's jobs marked
/// and the shared process table in place of their own lists.
fn tabs<'a>(
    modules: &'a Modules,
    members: &'a [ModuleId],
    expanded: Option<ModuleId>,
    ctx: &Ctx,
) -> Option<Element<'a, Message>> {
    let palette = ctx.palette;
    let mut strip = widget::Row::new().spacing(popup::GAP).width(Length::Fill);
    for &member in members.iter().filter(|&&member| modules.has_popup(member)) {
        let selected = expanded == Some(member);
        let name = popup::detail(crate::overflow::name(member), ctx).class(
            cosmic::theme::Text::Color(match selected {
                true => palette.fg(),
                false => palette.muted(),
            }),
        );
        let content = popup::lines()
            .push(name)
            .push_maybe(modules.view(member, ctx))
            .width(Length::Fill);
        strip = strip.push(
            widget::button::custom(content)
                .padding([4.0, 8.0])
                .width(Length::FillPortion(1))
                .class(crate::theme::tab(palette, selected))
                .on_press(Message::Expand(Some(member))),
        );
    }
    let mut card = Card::new().block(crate::focus::tabs(strip));
    let Some(member) = expanded else {
        return Some(card.build());
    };
    if CHARTED.contains(&member) {
        // The marks move a slot per reading; between readings they hold still,
        // so the chart's cache is not redrawn for them.
        let marks = modules
            .group
            .marks(jiff::Timestamp::now().as_millisecond(), ctx);
        // The table under the chart, where the mockup has it, rather than
        // under every block the tab's popup has.
        let table = table(modules, member, ctx);
        card = card.card(match member {
            ModuleId::Cpu => modules.cpu.popup_with(ctx, marks, table),
            ModuleId::Memory => modules.memory.popup_with(ctx, marks, table),
            _ => modules.gpu.popup_with(ctx, marks, table),
        });
    } else {
        card = card.card(modules.popup(member, ctx));
    }
    Some(card.build())
}

/// One row of the process table, joined from the table and the gpu's list.
struct Row<'a> {
    pid: u32,
    name: &'a str,
    context: Cow<'a, str>,
    cpu: Option<f32>,
    rss_bytes: Option<u64>,
    vram_bytes: Option<u64>,
}

/// The rows a tab lists, sorted by its own column: cpu share, resident
/// memory, or VRAM.
fn rows<'a>(
    table: &'a processes::Table,
    gpu: impl Iterator<Item = (u32, &'a str, Option<u64>)>,
    sort: ModuleId,
    job_name: impl Fn(i64) -> Option<&'a str>,
) -> Vec<Row<'a>> {
    let gpu: Vec<(u32, &str, Option<u64>)> = gpu.collect();
    let vram = |pid: u32| {
        gpu.iter()
            .find(|(holder, ..)| *holder == pid)
            .and_then(|(.., bytes)| *bytes)
    };
    let row = |process: &'a processes::Process, identity: &'a processes::Identity| Row {
        pid: process.pid,
        name: identity.name.as_str(),
        context: match identity.job {
            Some(job) => match job_name(job) {
                Some(name) => format!("{name} · mlq #{job}").into(),
                None => format!("mlq #{job}").into(),
            },
            None => identity.context.as_str().into(),
        },
        cpu: Some(process.cpu),
        rss_bytes: Some(process.rss_bytes),
        vram_bytes: vram(process.pid),
    };
    let mut rows: Vec<Row<'a>> = match sort {
        // Whoever holds VRAM, named the way the table names them where it
        // ranked them too.
        ModuleId::Gpu => gpu
            .iter()
            .map(|&(pid, name, bytes)| {
                let process = table.get(pid);
                match process.and_then(|process| Some((process, process.identity.as_deref()?))) {
                    Some((process, identity)) => row(process, identity),
                    None => Row {
                        pid,
                        name,
                        context: Cow::Borrowed(""),
                        cpu: process.map(|process| process.cpu),
                        rss_bytes: process.map(|process| process.rss_bytes),
                        vram_bytes: bytes,
                    },
                }
            })
            .collect(),
        _ => table
            .processes
            .iter()
            .filter_map(|process| Some(row(process, process.identity.as_deref()?)))
            .collect(),
    };
    let key = |row: &Row<'_>| -> f64 {
        match sort {
            ModuleId::Cpu => row.cpu.unwrap_or(0.0) as f64,
            ModuleId::Memory => row.rss_bytes.unwrap_or(0) as f64,
            _ => row.vram_bytes.unwrap_or(0) as f64,
        }
    };
    rows.sort_by(|a, b| key(b).total_cmp(&key(a)).then(a.pid.cmp(&b.pid)));
    rows.truncate(processes::ROWS);
    rows
}

/// The process table block.
fn table<'a>(modules: &'a Modules, sort: ModuleId, ctx: &Ctx) -> Option<Element<'a, Message>> {
    let table = modules.group.table.as_deref()?;
    let palette = ctx.palette;
    let rows = rows(table, modules.gpu.processes(), sort, |job| {
        modules.group.job_name(job)
    });
    let column = |text: String, width: f32, active: bool, ctx: &Ctx| -> Element<'a, Message> {
        popup::detail(text, ctx)
            .class(cosmic::theme::Text::Color(match active {
                true => palette.accent(),
                false => palette.muted(),
            }))
            .apply(widget::container)
            .width(Length::Fixed(width))
            .align_x(Alignment::End)
            .into()
    };
    let columns = |cpu: String, rss: String, vram: String, ctx: &Ctx| {
        [
            column(cpu, CPU_COLUMN, sort == ModuleId::Cpu, ctx),
            column(rss, SIZE_COLUMN, sort == ModuleId::Memory, ctx),
            column(vram, SIZE_COLUMN, sort == ModuleId::Gpu, ctx),
        ]
    };
    let mut block = popup::column().push(popup::split(
        popup::section("processes", ctx),
        columns("cpu".into(), "rss".into(), "vram".into(), ctx),
    ));
    if rows.is_empty() {
        block = block.push(popup::detail("reading…", ctx));
    }
    for row in rows {
        let name = popup::lines()
            .push(popup::item(popup::elide(row.name, 28).into_owned(), ctx))
            .push_maybe((!row.context.is_empty()).then(|| {
                popup::detail(popup::elide(&row.context, 40).into_owned(), ctx)
                    .class(cosmic::theme::Text::Color(palette.faint()))
            }));
        block = block.push(popup::split(
            name,
            columns(
                row.cpu.map_or_else(dash, |cpu| format!("{cpu:.1}%")),
                row.rss_bytes.map_or_else(dash, bytes),
                row.vram_bytes.map_or_else(dash, bytes),
                ctx,
            ),
        ));
    }
    Some(block.into())
}

fn dash() -> String {
    "—".to_owned()
}

/// A size as the table prints it: whole MiB up to a GiB, tenths of a GiB past.
fn bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let mib = bytes as f64 / MIB;
    match mib < 1024.0 {
        true => format!("{mib:.0}M"),
        false => format!("{:.1}G", mib / 1024.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use processes::{Identity, Process, Table};

    fn config() -> Config {
        Config::from_toml(
            r#"
            left = ["group:system"]
            center = []
            right = ["group:status"]
            [groups.status]
            members = ["network", "volume", "brightness"]
            [groups.system]
            members = ["cpu", "memory", "gpu"]
            "#,
        )
        .unwrap()
    }

    #[test]
    fn a_group_shows_its_expanded_member_and_quick_settings_their_levels() {
        let mut state = State::default();
        state.configure(&config());
        let status = ModuleId::group("status");
        let system = ModuleId::group("system");
        let open = |id, expanded| Open { id, expanded };

        let quick = open(status, Some(ModuleId::Network));
        assert!(state.shows(quick, ModuleId::Network));
        // The sliders read the displays' levels whatever is expanded.
        assert!(state.shows(quick, ModuleId::Brightness));
        // The mixer is not on screen, and volume streams nothing extra for it.
        assert!(!state.shows(quick, ModuleId::Volume));
        assert!(!state.table(Some(quick)));

        let tab = open(system, Some(ModuleId::Memory));
        assert!(state.shows(tab, ModuleId::Memory));
        assert!(
            !state.shows(tab, ModuleId::Cpu),
            "only the visible tab samples"
        );
        assert!(state.table(Some(tab)));
        assert!(!state.table(None));

        // A plain popup is its module's alone.
        let own = open(ModuleId::Cpu, None);
        assert!(state.shows(own, ModuleId::Cpu) && !state.shows(own, ModuleId::Memory));
    }

    #[test]
    fn a_switch_with_no_popup_leaves_the_bar_to_its_tile_while_off() {
        // Engaged, its tile is on (a real logind lock, so not built here).
        let modules = Modules::default();
        assert!(only_a_tile(&modules, ModuleId::IdleInhibitor));
        // A member with no tile keeps its cell; so does one with a popup.
        assert!(!only_a_tile(&modules, ModuleId::Time));
        assert!(!only_a_tile(&modules, ModuleId::Power));
    }

    #[test]
    fn tabs_always_open_on_a_tab_and_quick_settings_on_what_was_asked() {
        let mut state = State::default();
        state.configure(&config());
        let status = ModuleId::group("status");
        let system = ModuleId::group("system");
        let all = |_| true;
        let no_cpu = |member| member != ModuleId::Cpu;
        assert_eq!(state.expanded(system, None, all), Some(ModuleId::Cpu));
        assert_eq!(state.expanded(system, None, no_cpu), Some(ModuleId::Memory));
        assert_eq!(
            state.expanded(system, Some(ModuleId::Gpu), all),
            Some(ModuleId::Gpu)
        );
        // Not a member: the first tab.
        assert_eq!(
            state.expanded(system, Some(ModuleId::Volume), all),
            Some(ModuleId::Cpu)
        );
        assert_eq!(state.expanded(status, None, all), None);
        assert_eq!(
            state.expanded(status, Some(ModuleId::Network), all),
            Some(ModuleId::Network)
        );
        assert_eq!(
            state.expanded(status, Some(ModuleId::Network), |_| false),
            None
        );
        // The volume's part is the sound menu.
        assert_eq!(
            state.expanded(status, Some(ModuleId::Volume), all),
            Some(ModuleId::Volume)
        );
    }

    fn process(pid: u32, cpu: f32, rss_bytes: u64, name: &str, job: Option<i64>) -> Process {
        Process {
            pid,
            cpu,
            rss_bytes,
            identity: Some(Arc::new(Identity {
                name: name.into(),
                context: "project".into(),
                job,
            })),
        }
    }

    #[test]
    fn the_table_sorts_by_the_tab_and_joins_vram_and_jobs() {
        let table = Table {
            processes: vec![
                process(10, 80.0, 100, "python", Some(9186)),
                process(20, 5.0, 900, "helium", None),
                Process {
                    pid: 30,
                    cpu: 1.0,
                    rss_bytes: 50,
                    identity: None,
                },
            ],
        };
        let gpu = || [(30, "niri", Some(700)), (10, "python", Some(500))].into_iter();
        let jobs = |id| (id == 9186).then_some("lejepa");

        let by_cpu = rows(&table, gpu(), ModuleId::Cpu, jobs);
        let names: Vec<&str> = by_cpu.iter().map(|row| row.name).collect();
        // An unidentified process is not one the cpu or memory ranking chose.
        assert_eq!(names, ["python", "helium"]);
        assert_eq!(by_cpu[0].context, "lejepa · mlq #9186");
        assert_eq!(by_cpu[0].vram_bytes, Some(500));
        assert_eq!(by_cpu[1].vram_bytes, None);

        let by_memory: Vec<u32> = rows(&table, gpu(), ModuleId::Memory, jobs)
            .iter()
            .map(|row| row.pid)
            .collect();
        assert_eq!(by_memory, [20, 10]);

        // The gpu tab lists who holds VRAM, with the table's columns where it
        // has them and the driver's name where it never ranked the process.
        let by_vram = rows(&table, gpu(), ModuleId::Gpu, jobs);
        assert_eq!(
            by_vram
                .iter()
                .map(|row| (row.pid, row.name, row.rss_bytes))
                .collect::<Vec<_>>(),
            [(30, "niri", Some(50)), (10, "python", Some(100))]
        );
    }

    #[test]
    fn sizes_read_in_mebibytes_then_gibibytes() {
        assert_eq!(bytes(512 * 1024 * 1024), "512M");
        assert_eq!(bytes(13 * 1024 * 1024 * 1024 + 100 * 1024 * 1024), "13.1G");
    }
}
