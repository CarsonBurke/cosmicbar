//! niri's window and workspace tables, shared by `workspaces` and `taskbar`.
//!
//! Both modules draw from the same event stream, so they read one. iced runs a
//! subscription once per identity, and both ask for [`subscription`] with the
//! same [`Needs`] (decided once, from the config, by `Modules::configure`): a
//! bar that places both opens one socket, parks one reader thread and turns a
//! niri event into one message rather than one per module. Every message the bar
//! handles rebuilds every surface, so that halves what niri costs it.
//!
//! The stream also drops what would change no pixel. niri reports a window's
//! layout whenever any of it moves, which includes its position in the view
//! while the view scrolls, and it reports a window again whenever its title
//! changes. Neither the strip nor the dots draw a pixel position, and the dots
//! draw no title, so [`Projector`] keeps what was last sent and passes an event
//! on only when what it carries for the bar differs.

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream};
use cosmic::iced::keyboard::{Key, Modifiers, key::Named};
use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::widget;
use cosmic::{Apply, Element};
use niri_ipc::socket::Socket;
use niri_ipc::{Action, Event as NiriEvent, Request, Window, WindowLayout, Workspace};

use crate::bar::Message;
use crate::focus::Keyed;
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip};

/// Reconnect ladder for a compositor that is restarting or not there yet.
const RECONNECT_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];
/// A stream that lasted this long was healthy: the next failure restarts the
/// ladder instead of inheriting an old outage's delay.
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// `fa-xmark`, for the per-window close buttons in the window list.
const CLOSE_ICON: &str = "\u{f00d}";
/// `md-bell_outline`, for a window asking for attention.
const URGENT_ICON: &str = "\u{f009c}";
/// The letter tile for a window that has no app_id at all, and so no letter of
/// its own to draw.
const UNKNOWN_LETTER: &str = "?";
/// Longest window title in the window list.
const LIST_TITLE_LIMIT: usize = 44;
/// Longest workspace name a capsule labels itself with; the window list's
/// heading has room for the whole name.
const LABEL_LIMIT: usize = 12;
/// The slot a floating window sorts in: after every tiled one, rather than
/// jumping to the front of its workspace.
const FLOATING: (usize, usize) = (usize::MAX, usize::MAX);

/// How much of each window the bar's placed niri modules draw. Part of the
/// stream's identity, so a config that changes it reconnects and starts from
/// niri's full tables, which is also how a model that has been dropping detail
/// gets it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Needs {
    /// Which workspace each window is on: all the workspace dots draw.
    #[default]
    Placement,
    /// Title, app, focus, urgency and column too: what an icon strip, its
    /// marks and the window list draw.
    Detail,
    /// [`Needs::Detail`] plus which window each workspace shows, for the title
    /// next to the workspace strip.
    Titled,
}

impl Needs {
    /// From what is placed: workspaces drawing windows (`strip`), with the
    /// title beside them, and the taskbar.
    pub fn of(strip: bool, title: bool, taskbar: bool) -> Self {
        if strip && title {
            Self::Titled
        } else if strip || taskbar {
            Self::Detail
        } else {
            Self::Placement
        }
    }

    fn detail(self) -> bool {
        self != Self::Placement
    }
}

/// One window, as much of it as the bar draws. Under [`Needs::Placement`] only
/// `id` and `workspace` are filled in, so a title change compares equal and is
/// never sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Win {
    pub id: u64,
    pub title: Option<String>,
    pub app_id: Option<String>,
    pub workspace: Option<u64>,
    pub focused: bool,
    pub urgent: bool,
    /// `(column, tile)` in the scrolling layout, which is the strip's
    /// left-to-right order; [`FLOATING`] for a window outside it.
    pub slot: (usize, usize),
}

impl Win {
    fn project(window: Window, needs: Needs) -> Self {
        if !needs.detail() {
            return Self {
                id: window.id,
                title: None,
                app_id: None,
                workspace: window.workspace_id,
                focused: false,
                urgent: false,
                slot: FLOATING,
            };
        }
        Self {
            slot: slot(&window.layout),
            id: window.id,
            title: window.title,
            app_id: window.app_id,
            workspace: window.workspace_id,
            focused: window.is_focused,
            urgent: window.is_urgent,
        }
    }

    /// What a window without a title is listed as: something still has to be
    /// there to click on.
    pub fn title(&self) -> &str {
        match (self.title.as_deref(), self.app_id.as_deref()) {
            (Some(title), _) if !title.is_empty() => title,
            (_, Some(app_id)) if !app_id.is_empty() => app_id,
            _ => "untitled",
        }
    }
}

fn slot(layout: &WindowLayout) -> (usize, usize) {
    layout.pos_in_scrolling_layout.unwrap_or(FLOATING)
}

/// What the stream tells the niri modules, already cut down to what they draw.
#[derive(Debug, Clone)]
pub enum Event {
    /// Full window table: this replaces everything known about windows.
    Windows(Arc<Vec<Win>>),
    /// A window opened, or something the bar draws of it changed.
    Changed(Arc<Win>),
    Closed(u64),
    /// Focus moved; every other window is no longer focused.
    FocusChanged(Option<u64>),
    Urgency {
        id: u64,
        urgent: bool,
    },
    /// Windows whose column or tile changed, and only those.
    Slots(Arc<Vec<(u64, (usize, usize))>>),
    /// Full workspace table.
    Workspaces(Arc<Vec<Workspace>>),
    /// A workspace became the visible one on its output.
    Activated {
        id: u64,
        focused: bool,
    },
    WorkspaceUrgency {
        id: u64,
        urgent: bool,
    },
    /// The window a workspace shows changed.
    ActiveWindow {
        workspace: u64,
        window: Option<u64>,
    },
    /// The event stream went away, and why; the subscription is retrying.
    Disconnected(String),
}

/// The window table, with niri's semantics for each event. Both the model and
/// the stream's [`Projector`] keep one, so the stream knows exactly what the
/// model would make of an event before sending it.
#[derive(Debug, Default)]
struct Table(HashMap<u64, Win>);

impl Table {
    /// Apply a window event. Whether the table changed, except that a full
    /// table always counts: it is also how a reconnect is announced.
    fn record(&mut self, event: &Event) -> bool {
        match event {
            Event::Windows(windows) => {
                self.0 = windows.iter().map(|win| (win.id, win.clone())).collect();
                true
            }
            Event::Changed(win) => {
                if self.0.get(&win.id) == Some(&**win) {
                    return false;
                }
                if win.focused {
                    // niri's contract: a focused window unfocuses every other.
                    for other in self.0.values_mut() {
                        other.focused = false;
                    }
                }
                self.0.insert(win.id, Win::clone(win));
                true
            }
            Event::Closed(id) => self.0.remove(id).is_some(),
            Event::FocusChanged(id) => {
                let mut changed = false;
                for win in self.0.values_mut() {
                    let focused = Some(win.id) == *id;
                    changed |= win.focused != focused;
                    win.focused = focused;
                }
                changed
            }
            Event::Urgency { id, urgent } => match self.0.get_mut(id) {
                Some(win) if win.urgent != *urgent => {
                    win.urgent = *urgent;
                    true
                }
                _ => false,
            },
            Event::Slots(slots) => {
                let mut changed = false;
                for (id, slot) in slots.iter() {
                    if let Some(win) = self.0.get_mut(id) {
                        changed |= win.slot != *slot;
                        win.slot = *slot;
                    }
                }
                changed
            }
            Event::Workspaces(_)
            | Event::Activated { .. }
            | Event::WorkspaceUrgency { .. }
            | Event::ActiveWindow { .. }
            | Event::Disconnected(_) => false,
        }
    }
}

/// Turns niri's events into [`Event`]s for one connection, dropping those that
/// change nothing the bar draws.
#[derive(Debug, Default)]
pub struct Projector {
    needs: Needs,
    /// What the model holds, as of the last event sent.
    sent: Table,
}

impl Projector {
    pub fn new(needs: Needs) -> Self {
        Self {
            needs,
            sent: Table::default(),
        }
    }

    pub fn project(&mut self, event: NiriEvent) -> Option<Event> {
        let detail = self.needs.detail();
        let event = match event {
            NiriEvent::WindowsChanged { windows } => Event::Windows(Arc::new(
                windows
                    .into_iter()
                    .map(|window| Win::project(window, self.needs))
                    .collect(),
            )),
            NiriEvent::WindowOpenedOrChanged { window } => {
                Event::Changed(Arc::new(Win::project(window, self.needs)))
            }
            NiriEvent::WindowClosed { id } => Event::Closed(id),
            NiriEvent::WindowFocusChanged { id } if detail => Event::FocusChanged(id),
            NiriEvent::WindowUrgencyChanged { id, urgent } if detail => {
                Event::Urgency { id, urgent }
            }
            NiriEvent::WindowLayoutsChanged { changes } if detail => {
                // Nearly every one of these is a window sliding through the
                // view; only a change of column or tile reorders anything.
                let moved: Vec<_> = changes
                    .iter()
                    .map(|(id, layout)| (*id, slot(layout)))
                    .filter(|(id, slot)| self.sent.0.get(id).is_some_and(|win| win.slot != *slot))
                    .collect();
                if moved.is_empty() {
                    return None;
                }
                Event::Slots(Arc::new(moved))
            }
            NiriEvent::WorkspacesChanged { workspaces } => {
                return Some(Event::Workspaces(Arc::new(workspaces)));
            }
            NiriEvent::WorkspaceActivated { id, focused } => {
                return Some(Event::Activated { id, focused });
            }
            NiriEvent::WorkspaceUrgencyChanged { id, urgent } => {
                return Some(Event::WorkspaceUrgency { id, urgent });
            }
            NiriEvent::WorkspaceActiveWindowChanged {
                workspace_id,
                active_window_id,
            } if self.needs == Needs::Titled => {
                return Some(Event::ActiveWindow {
                    workspace: workspace_id,
                    window: active_window_id,
                });
            }
            _ => return None,
        };
        self.sent.record(&event).then_some(event)
    }
}

/// One workspace in the order the bar draws it, with everything a frame needs
/// already worked out: a frame happens on every message the bar handles, and
/// none but niri's can change this.
#[derive(Debug)]
pub struct Space {
    pub id: u64,
    /// The capsule's label: the workspace's name, or its index.
    pub label: Box<str>,
    /// The window list's heading for it.
    pub heading: Box<str>,
    /// The name, which the dots draw in full in place of a dot.
    pub name: Option<Box<str>>,
    /// Visible on its output, and visible on the focused output.
    pub active: bool,
    pub focused: bool,
    pub urgent: bool,
    /// The window it shows, for the title beside the strip.
    pub active_window: Option<u64>,
    /// Its windows by id, left to right as niri lays them out.
    pub windows: Vec<u64>,
}

/// What one app_id draws as, in the form the widget takes.
///
/// A frame draws every visible icon, so anything left undone here — rebuilding
/// a handle from a path, uppercasing a letter — is work per icon per frame.
#[derive(Debug, Clone)]
pub enum AppIcon {
    /// A theme or desktop-entry icon file. `icon::Handle` is what
    /// `widget::icon::icon` consumes, and cloning one is a refcount bump.
    File(widget::icon::Handle),
    /// The app has no icon anywhere, so its windows are letter tiles instead.
    Letter(Arc<str>),
}

/// A window id with the slot it sorts by.
type Slotted = ((usize, usize), u64);

/// niri's state as the niri modules draw it.
#[derive(Debug, Default)]
pub struct Model {
    windows: Table,
    /// As niri sends them; `reorder` imposes the display order.
    workspaces: Vec<Workspace>,
    /// Every workspace in display order, one output's after another's.
    spaces: Vec<Space>,
    /// Where each output's workspaces sit in `spaces`. The name is shared, so
    /// a closure that has to send it back costs a refcount bump per frame.
    outputs: Vec<(Arc<str>, Range<usize>)>,
    /// app_id -> what its windows draw as, while this model's module draws
    /// icons at all. Resolved when a window arrives, never per frame.
    icons: Option<HashMap<String, AppIcon>>,
    connected: bool,
    /// Why the event stream last dropped, while it is down.
    lost: Option<String>,
}

impl Model {
    /// Apply one event. True when niri is answering again after an outage, so
    /// a module can forget failures that were only the outage.
    pub fn update(&mut self, event: &Event) -> bool {
        let was_connected = self.connected;
        self.windows.record(event);
        match event {
            Event::Windows(windows) => {
                for win in windows.iter() {
                    self.learn_icon(win);
                }
                self.reconnected();
            }
            Event::Changed(win) => {
                self.learn_icon(win);
                self.reconnected();
            }
            Event::Workspaces(workspaces) => {
                self.workspaces = Vec::clone(workspaces);
                self.reconnected();
            }
            Event::Activated { id, focused } => {
                // niri's contract: activating a workspace deactivates every
                // other workspace on the same output, and a focused workspace
                // is the only focused one anywhere.
                let output = self
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == *id)
                    .and_then(|workspace| workspace.output.clone());
                for workspace in &mut self.workspaces {
                    if workspace.output == output {
                        workspace.is_active = workspace.id == *id;
                    }
                    if *focused {
                        workspace.is_focused = workspace.id == *id;
                    }
                }
            }
            Event::WorkspaceUrgency { id, urgent } => {
                if let Some(workspace) = self.workspaces.iter_mut().find(|w| w.id == *id) {
                    workspace.is_urgent = *urgent;
                }
            }
            Event::ActiveWindow { workspace, window } => {
                if let Some(workspace) = self.workspaces.iter_mut().find(|w| w.id == *workspace) {
                    workspace.active_window_id = *window;
                }
            }
            Event::Disconnected(reason) => {
                self.connected = false;
                self.lost = Some(reason.clone());
            }
            Event::Closed(_) | Event::FocusChanged(_) | Event::Urgency { .. } | Event::Slots(_) => {
            }
        }
        // Focus and urgency repaint windows already placed; everything else
        // can move a window or change a workspace.
        if !matches!(
            event,
            Event::FocusChanged(_) | Event::Urgency { .. } | Event::Disconnected(_)
        ) {
            self.reorder();
        }
        !was_connected && self.connected
    }

    fn reconnected(&mut self) {
        self.connected = true;
        self.lost = None;
    }

    /// Whether this model's module draws app icons. Turning it on resolves the
    /// icons of the windows already open; turning it off forgets them.
    pub fn set_icons(&mut self, on: bool) {
        match (on, self.icons.is_some()) {
            (true, false) => {
                self.icons = Some(HashMap::new());
                let app_ids: Vec<String> = self
                    .windows
                    .0
                    .values()
                    .filter_map(|win| win.app_id.clone())
                    .collect();
                for app_id in app_ids {
                    self.learn_app(app_id);
                }
            }
            (false, true) => self.icons = None,
            _ => {}
        }
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    #[cfg(test)]
    pub fn lost(&self) -> Option<&str> {
        self.lost.as_deref()
    }

    pub fn window(&self, id: u64) -> Option<&Win> {
        self.windows.0.get(&id)
    }

    /// The workspaces one bar surface draws, in order. No output name means
    /// every workspace, so a compositor that never named its outputs still gets
    /// a usable bar.
    pub fn spaces(&self, output: Option<&str>) -> &[Space] {
        match output {
            Some(name) => self
                .outputs
                .iter()
                .find(|(known, _)| &**known == name)
                .map_or(&[], |(_, range)| &self.spaces[range.clone()]),
            None => &self.spaces,
        }
    }

    /// The shared copy of an output's name, for a closure that sends it back.
    pub fn output_name(&self, output: &str) -> Option<&Arc<str>> {
        self.outputs
            .iter()
            .find(|(known, _)| &**known == output)
            .map(|(name, _)| name)
    }

    /// The output a workspace is on.
    pub fn output_of(&self, space: u64) -> Option<&str> {
        let at = self.spaces.iter().position(|known| known.id == space)?;
        self.outputs
            .iter()
            .find(|(_, range)| range.contains(&at))
            .map(|(name, _)| &**name)
    }

    /// The workspace an output is showing. With no output name the focused
    /// workspace is the only sensible answer.
    pub fn visible(&self, output: Option<&str>) -> Option<&Space> {
        let spaces = self.spaces(output);
        match output {
            // Every output has an active workspace; the focused one is the
            // fallback for a compositor that has not said which.
            Some(_) => spaces
                .iter()
                .find(|space| space.active)
                .or_else(|| spaces.iter().find(|space| space.focused)),
            None => spaces.iter().find(|space| space.focused),
        }
    }

    /// Rebuild the draw order from the window and workspace tables. Called
    /// from `update` for the events that can change it, which keeps it out of
    /// every frame.
    fn reorder(&mut self) {
        // One pass over the windows: asking each workspace which windows are
        // on it instead rescans the whole table per workspace.
        let mut placed: HashMap<u64, Vec<Slotted>> = HashMap::new();
        for win in self.windows.0.values() {
            if let Some(workspace) = win.workspace {
                placed
                    .entry(workspace)
                    .or_default()
                    .push((win.slot, win.id));
            }
        }

        // niri's workspace table order is unspecified — `Request::Workspaces`
        // really does hand back 3, 2, 1 — so the order is imposed here, and
        // each output's workspaces then fall out as one run.
        let mut sorted: Vec<&Workspace> = self.workspaces.iter().collect();
        sorted.sort_unstable_by(|a, b| a.output.cmp(&b.output).then(a.idx.cmp(&b.idx)));

        self.outputs.clear();
        let mut start = 0;
        for group in sorted.chunk_by(|a, b| a.output == b.output) {
            let end = start + group.len();
            // A workspace niri has not put on an output has no row of its own;
            // only a bar with no output name ever draws it.
            if let Some(output) = group[0].output.as_deref() {
                let name = self
                    .outputs
                    .iter()
                    .find(|(known, _)| &**known == output)
                    .map_or_else(|| Arc::from(output), |(known, _)| known.clone());
                self.outputs.push((name, start..end));
            }
            start = end;
        }

        self.spaces = sorted
            .into_iter()
            .map(|workspace| Space {
                id: workspace.id,
                label: match &workspace.name {
                    Some(name) => popup::elide(name, LABEL_LIMIT).into(),
                    None => workspace.idx.to_string().into(),
                },
                heading: match &workspace.name {
                    Some(name) => format!("{} · {name}", workspace.idx),
                    None => format!("workspace {}", workspace.idx),
                }
                .into(),
                name: workspace.name.as_deref().map(Box::from),
                active: workspace.is_active,
                focused: workspace.is_focused,
                urgent: workspace.is_urgent,
                active_window: workspace.active_window_id,
                windows: placed
                    .remove(&workspace.id)
                    .map(|mut windows| {
                        // Left to right as niri lays them out: by column, then
                        // tile, then id so two equal slots cannot wobble.
                        windows.sort_unstable();
                        windows.into_iter().map(|(_, id)| id).collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
    }

    fn learn_icon(&mut self, win: &Win) {
        if let Some(app_id) = &win.app_id {
            self.learn_app(app_id.clone());
        }
    }

    fn learn_app(&mut self, app_id: String) {
        let Some(icons) = &mut self.icons else {
            return;
        };
        icons
            .entry(app_id)
            .or_insert_with_key(|app_id| resolve(app_id));
    }

    /// The themed app icon, or a letter tile when the app has no icon. Always
    /// something the size of an icon, even for a window with no app_id.
    pub fn icon(&self, win: &Win, size: u16) -> Element<'_, Message> {
        match win
            .app_id
            .as_deref()
            .and_then(|app_id| self.icons.as_ref()?.get(app_id))
        {
            Some(AppIcon::File(handle)) => widget::icon::icon(handle.clone()).size(size).into(),
            Some(AppIcon::Letter(letter)) => letter_tile(letter, size),
            None => letter_tile(UNKNOWN_LETTER, size),
        }
    }

    /// Every window on this output grouped by workspace, as a popup card: the
    /// switcher waybar could not draw. `on` turns a row's verb into the
    /// module's message, so each module's failures come back to it, and
    /// `filter` narrows it to what has been typed.
    ///
    /// The list has no upper bound, so it is the card's one scrolling block,
    /// headings and all.
    pub fn window_card<'a>(
        &'a self,
        ctx: &Ctx,
        on: fn(Verb) -> Message,
        filter: &'a Filter,
        failure: Option<(&'static str, &'a str)>,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let icon_size = list_icon_size(ctx);
        let mut list = popup::column();
        let mut total = 0usize;
        let mut shown = 0usize;
        filter.first.set(None);

        for space in self.spaces(ctx.output.as_deref()) {
            total += space.windows.len();
            let mut windows = space
                .windows
                .iter()
                .filter_map(|id| self.window(*id))
                .filter(|win| filter.matches(win))
                .peekable();
            let Some(first) = windows.peek() else {
                continue;
            };
            if filter.first.get().is_none() {
                filter.first.set(Some(first.id));
            }
            // A heading is a row like any other because clicking it switches to
            // that workspace.
            let heading = popup::section(&*space.heading, ctx);
            let heading = match space.focused {
                true => heading.class(cosmic::theme::Text::Color(palette.accent())),
                false => heading,
            };
            list = list.push(popup::row(
                heading,
                palette,
                Some(on(Verb::FocusWorkspace(space.id))),
            ));

            for win in windows {
                shown += 1;
                let mut lines = popup::lines().push(popup::item(
                    popup::elide(win.title(), LIST_TITLE_LIMIT),
                    ctx,
                ));
                if let Some(app_id) = win.app_id.as_deref() {
                    lines = lines.push(popup::detail(app_id, ctx));
                }
                let entry = widget::Row::new()
                    .push(self.icon(win, icon_size))
                    .push(lines)
                    .push_maybe(win.urgent.then(|| {
                        crate::theme::icon_text(URGENT_ICON)
                            .size(ctx.small())
                            .class(cosmic::theme::Text::Color(palette.red))
                    }))
                    .spacing(popup::ROW_GAP)
                    .align_y(Alignment::Center);
                // Closing sits beside the row rather than in it: a row is
                // one button, and its close would light it up as well.
                list = list.push(popup::split(
                    popup::row(entry, palette, Some(on(Verb::FocusWindow(win.id)))),
                    [popup::icon_chip(
                        CLOSE_ICON,
                        Chip::Remove,
                        ctx,
                        Some(on(Verb::CloseWindow(win.id))),
                    )],
                ));
            }
        }

        filter.listed.set(total > 0);
        let count = match (filter.query().is_empty(), total) {
            (true, 1) => "1 window".to_owned(),
            (true, total) => format!("{total} windows"),
            (false, 1) => format!("{shown} of 1 window"),
            (false, total) => format!("{shown} of {total} windows"),
        };
        let mut card = Card::new()
            .block(popup::split(popup::title(count, ctx), []))
            // Typing goes here whatever has focus; the field says so.
            .maybe(
                (total > 0).then(|| popup::search(filter.query(), "filter by title or app", ctx)),
            );
        if shown > 0 {
            card = card.list(list);
        }
        card.maybe((total > 0 && shown == 0).then(|| popup::detail("no window matches", ctx)))
            .maybe((total == 0).then(|| popup::detail("no windows on this output", ctx)))
            .maybe((!self.connected).then(|| {
                popup::lines()
                    .push(
                        popup::detail("reconnecting to niri…", ctx)
                            .class(cosmic::theme::Text::Color(palette.peach)),
                    )
                    .push_maybe(
                        self.lost
                            .as_deref()
                            .map(|reason| popup::detail(reason, ctx)),
                    )
            }))
            .maybe(failure.map(|(what, error)| {
                popup::lines()
                    .push(popup::detail(what, ctx).class(cosmic::theme::Text::Color(palette.red)))
                    .push(popup::detail(error, ctx))
            }))
            .build()
    }
}

/// What has been typed into the window list to narrow it: the windows whose
/// title or app id contain it, ignoring case. Workspaces with no window left
/// drop out with their heading.
///
/// The keys reach the bar's layer surface, not the popup (see
/// `popup::field`); the list's module claims [`Claims::text`] so the bar hands
/// them here first (see [`crate::focus`]). While the query is empty, only text
/// is taken and the list navigates like any popup. Once it holds text, Esc
/// clears it and Enter presses the focused row, or focuses the first window
/// shown if no row is focused, as a launcher would. Each edit takes the focus
/// off whatever row it was on, since that row may now be another window.
///
/// [`Claims::text`]: crate::focus::Claims::text
#[derive(Debug, Default)]
pub struct Filter {
    query: String,
    /// `query` trimmed and lowercased, once per key rather than once per
    /// frame.
    folded: String,
    /// What the list last showed, recorded as it is built: the windows it
    /// shows depend on the output its popup is on, which only the view knows.
    /// The first window, for Enter, and whether there were any to filter.
    first: Cell<Option<u64>>,
    listed: Cell<bool>,
}

impl Filter {
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn clear(&mut self) {
        self.query.clear();
        self.folded.clear();
    }

    /// Whether the list reads typing: always, while it is open.
    pub fn claims(&self) -> crate::focus::Claims {
        crate::focus::Claims {
            text: true,
            ..Default::default()
        }
    }

    /// Take `key` if it edits the query. `pick` is the module's message for
    /// Enter with nothing focused; see [`Filter::picked`].
    pub fn key(
        &mut self,
        key: &Key,
        modifiers: Modifiers,
        text: Option<&str>,
        pick: Message,
    ) -> Keyed {
        let filtering = !self.query.is_empty();
        match key {
            Key::Named(Named::Escape) if filtering => self.query.clear(),
            Key::Named(Named::Enter) if filtering => return Keyed::Otherwise(pick),
            Key::Named(Named::Backspace) if filtering => match modifiers.control() {
                true => {
                    let kept = self
                        .query
                        .trim_end()
                        .rfind(' ')
                        .map_or(0, |space| space + 1);
                    self.query.truncate(kept);
                }
                false => {
                    self.query.pop();
                }
            },
            // Nothing to filter, and no field to show the text in.
            Key::Character(_) if self.listed.get() => {
                let text = text.unwrap_or_default();
                // Space on an empty filter presses the focused row instead.
                let text = match filtering {
                    true => text,
                    false => text.trim_start(),
                };
                let before = self.query.len();
                self.query.extend(text.chars().filter(|c| !c.is_control()));
                if self.query.len() == before {
                    return Keyed::Pass;
                }
            }
            _ => return Keyed::Pass,
        }
        // Folded char by char, as `contains_folded` folds the titles: a
        // string-wide `to_lowercase` treats a word-final sigma differently.
        // Trimmed, so the space before the next word does not empty the list
        // while that word is still to come.
        self.folded = self
            .query
            .trim()
            .chars()
            .flat_map(char::to_lowercase)
            .collect();
        Keyed::Taken
    }

    /// The window Enter takes when no row is focused: the first one shown,
    /// while there is a filter. Read when the message arrives, by which time
    /// the list has been rebuilt for every key before it.
    pub fn picked(&self) -> Option<u64> {
        self.first.get().filter(|_| !self.query.is_empty())
    }

    fn matches(&self, win: &Win) -> bool {
        self.folded.is_empty()
            || contains_folded(win.title(), &self.folded)
            || win
                .app_id
                .as_deref()
                .is_some_and(|app_id| contains_folded(app_id, &self.folded))
    }
}

/// Whether `haystack`, lowercased, contains `needle`, which already is. Walks
/// the string in place: the list is filtered on every frame it is drawn.
fn contains_folded(haystack: &str, needle: &str) -> bool {
    haystack.char_indices().any(|(at, _)| {
        let mut folded = haystack[at..].chars().flat_map(char::to_lowercase);
        needle.chars().all(|c| folded.next() == Some(c))
    })
}

/// What a row of the window list asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    FocusWindow(u64),
    CloseWindow(u64),
    FocusWorkspace(u64),
}

impl Verb {
    pub fn action(self) -> Action {
        match self {
            Self::FocusWindow(id) => Action::FocusWindow { id },
            Self::CloseWindow(id) => Action::CloseWindow { id: Some(id) },
            Self::FocusWorkspace(id) => Action::FocusWorkspace {
                reference: niri_ipc::WorkspaceReferenceArg::Id(id),
            },
        }
    }

    /// Picking a window or a workspace out of the list ends that interaction;
    /// closing does not, because closing several in a row is the point and the
    /// list reflows from the event stream as they go.
    pub fn closes_popup(self) -> bool {
        !matches!(self, Self::CloseWindow(_))
    }
}

/// Run one niri action off the UI thread and report how it went.
pub fn act(action: Action, done: fn(Result<(), String>) -> Message) -> Task<Message> {
    Task::future(async move { cosmic::Action::App(done(request(action).await)) })
}

/// One short-lived request socket per action. `niri_ipc`'s socket is blocking,
/// so it runs on the blocking pool and never stalls a frame.
async fn request(action: Action) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut socket = Socket::connect().context("connecting to $NIRI_SOCKET")?;
        socket
            .send(Request::Action(action))
            .context("sending action")?
            .map_err(|message| anyhow!("niri refused the action: {message}"))?;
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("{error:#}"))
}

/// `+N`, for the windows a strip had no room for. Shared and built once,
/// because a frame happens on every message and these never change.
pub fn more(hidden: usize) -> std::borrow::Cow<'static, str> {
    static MORE: LazyLock<Vec<String>> =
        LazyLock::new(|| (0..=64).map(|n| format!("+{n}")).collect());
    match MORE.get(hidden) {
        Some(text) => std::borrow::Cow::Borrowed(text.as_str()),
        None => std::borrow::Cow::Owned(format!("+{hidden}")),
    }
}

/// The window list's icons follow the text, not the bar.
fn list_icon_size(ctx: &Ctx) -> u16 {
    ((ctx.height as f32 * 0.75).round() as u16).clamp(12, 28)
}

/// A window with no icon still has to be the size of one, so its letter sits in
/// a box as big as the icon it stands in for.
pub(crate) fn letter_tile(letter: &str, size: u16) -> Element<'_, Message> {
    crate::theme::text(letter)
        .size(f32::from(size) * 0.75)
        .apply(widget::container)
        .width(Length::Fixed(f32::from(size)))
        .height(Length::Fixed(f32::from(size)))
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .into()
}

/// What an app_id draws as, looked up once per process: both niri modules
/// and the volume mixer may draw the same app, and the lookup touches the
/// disk.
///
/// The cache is not held across the lookup, so a hit never waits on another
/// app's disk reads: the mixer resolves on a blocking thread, and a window
/// whose icon is already known must not queue behind it on the UI thread. Two
/// misses can still serialize, inside libcosmic's own icon theme lock that
/// `Named::path` takes. Two lookups of one app racing only means the first to
/// finish is kept.
pub(crate) fn resolve(app_id: &str) -> AppIcon {
    static RESOLVED: LazyLock<Mutex<HashMap<String, AppIcon>>> = LazyLock::new(Default::default);
    // A panic mid-insert leaves the map whole; a poisoned cache is still a
    // cache.
    let cache = || RESOLVED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(icon) = cache().get(app_id) {
        return icon.clone();
    }
    let icon = match lookup_icon(app_id) {
        Some(path) => AppIcon::File(widget::icon::from_path(path)),
        None => AppIcon::Letter(letter_of(app_id)),
    };
    cache().entry(app_id.to_owned()).or_insert(icon).clone()
}

/// The letter an app with no icon draws instead. A string rather than a `char`
/// because `char::to_uppercase` is an iterator: one letter can upcase to
/// several.
fn letter_of(app_id: &str) -> Arc<str> {
    match app_id.chars().find(|c| c.is_alphanumeric()) {
        Some(first) => first.to_uppercase().collect::<String>().into(),
        None => UNKNOWN_LETTER.into(),
    }
}

/// `Named::path` is the only way to tell a hit from a miss: `handle()` quietly
/// returns an empty SVG for an unknown name, which would render as a hole.
/// app_ids are not icon names, so the obvious rewrites are tried in turn:
/// `org.wezfurlong.wezterm` -> `wezterm`. When no theme icon carries the
/// app_id, the app's own desktop entry is asked: that is the only place an
/// AppImage records its icon, and it records an absolute path
/// (`Icon=/home/…/.icons/orca`, extension optional).
fn lookup_icon(app_id: &str) -> Option<PathBuf> {
    let lower = app_id.to_lowercase();
    let tail = lower.rsplit('.').next().unwrap_or(lower.as_str());
    let mut candidates = vec![app_id.to_string(), lower.clone()];
    if tail != lower {
        candidates.push(tail.to_string());
    }
    candidates.dedup();
    candidates
        .iter()
        .find_map(|name| themed_icon(name))
        .or_else(|| desktop_entry_icon(app_id, &candidates))
}

fn themed_icon(name: &str) -> Option<PathBuf> {
    widget::icon::from_name(name)
        // No fallback: the default one strips `-` segments and can land on
        // a completely unrelated icon.
        .fallback(None)
        .size(24)
        .path()
}

/// The `Icon=` of the desktop entry that claims this app_id. Entries are found
/// by file name first (`orca` -> `orca.desktop`, the common case), then by
/// `StartupWMClass`, which is how an app declares a window class that does not
/// match its file name.
fn desktop_entry_icon(app_id: &str, names: &[String]) -> Option<PathBuf> {
    let icon = desktop_dirs().find_map(|dir| {
        names
            .iter()
            .find_map(|name| entry_icon(&dir.join(format!("{name}.desktop"))))
            .or_else(|| scan_for_wm_class(&dir, app_id))
    })?;
    match icon.starts_with('/') {
        true => icon_file(Path::new(&icon)),
        false => themed_icon(&icon),
    }
}

/// `applications/` under every XDG data directory, in precedence order.
fn desktop_dirs() -> impl Iterator<Item = PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")));
    let system = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    home.into_iter()
        .chain(
            system
                .split(':')
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
        )
        .map(|dir| dir.join("applications"))
}

/// `Icon=` of one desktop entry, from its first (`[Desktop Entry]`) group: a
/// per-action `Icon=` further down belongs to that action, not the app.
fn entry_icon(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            if in_entry {
                return None;
            }
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some(icon) = line.strip_prefix("Icon=") {
            let icon = icon.trim();
            if !icon.is_empty() {
                return Some(icon.to_string());
            }
        }
    }
    None
}

/// One directory scan, only for an app_id no file name matched. The result is
/// cached per app_id by the caller, so this runs once per app.
fn scan_for_wm_class(dir: &Path, app_id: &str) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "desktop") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let claims = text
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_prefix("StartupWMClass="))
            .any(|class| class.trim().eq_ignore_ascii_case(app_id));
        if claims && let Some(icon) = entry_icon(&path) {
            return Some(icon);
        }
    }
    None
}

/// An absolute `Icon=` may omit the extension, in which case the file next to
/// it decides the format.
fn icon_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    ["png", "svg", "xpm", "jpg"]
        .into_iter()
        .map(|ext| path.with_extension(ext))
        .find(|candidate| candidate.is_file())
}

/// niri's event stream, for every module that draws from it. Two modules asking
/// with the same `needs` share one stream; see the module docs.
pub fn subscription(needs: Needs) -> Subscription<Message> {
    Subscription::run_with(needs, stream)
}

fn stream(needs: &Needs) -> impl Stream<Item = Message> + use<> {
    let needs = *needs;
    cosmic::iced::stream::channel(16, async move |mut sender| {
        let mut attempt = 0usize;
        loop {
            let started = Instant::now();
            let reason = match session(&mut sender, needs).await {
                Ok(Subscriber::Gone) => return,
                Ok(Subscriber::Live) => "niri closed the event stream".to_owned(),
                Err(error) => format!("{error:#}"),
            };
            log::debug!("niri event stream ended: {reason}");
            if sender
                .send(event_message(Event::Disconnected(reason)))
                .await
                .is_err()
            {
                return;
            }
            if started.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            let delay = RECONNECT_BACKOFF_SECS[attempt.min(RECONNECT_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// Why a session ended: the compositor let go, or the bar did.
enum Subscriber {
    Live,
    Gone,
}

/// One event-stream connection's worth of events. The stream always opens with
/// the full window and workspace state, so there is nothing to request first,
/// and a fresh [`Projector`] starts from nothing to match.
async fn session(
    sender: &mut cosmic::iced::futures::channel::mpsc::Sender<Message>,
    needs: Needs,
) -> anyhow::Result<Subscriber> {
    let (events, mut incoming) = tokio::sync::mpsc::channel::<NiriEvent>(64);
    let reader = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut socket = Socket::connect().context("connecting to $NIRI_SOCKET")?;
        socket
            .send(Request::EventStream)
            .context("requesting the event stream")?
            .map_err(|message| anyhow!("niri refused the event stream: {message}"))?;
        let mut read = socket.read_events();
        while let Ok(event) = read() {
            if events.blocking_send(event).is_err() {
                // The bar stopped listening.
                return Ok(());
            }
        }
        Ok(())
    });

    let mut projector = Projector::new(needs);
    while let Some(event) = incoming.recv().await {
        let Some(event) = projector.project(event) else {
            continue;
        };
        if sender.send(event_message(event)).await.is_err() {
            return Ok(Subscriber::Gone);
        }
    }
    reader.await.context("niri reader task")??;
    Ok(Subscriber::Live)
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Niri(event))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn the_filter_takes_text_and_only_takes_keys_it_needs_while_it_has_some() {
        let pick = || Message::CursorLeft;
        let none = Modifiers::empty();
        let named = Key::Named;
        let mut filter = Filter::default();
        let typed = |filter: &mut Filter, text: &str| {
            let key = Key::Character(text.into());
            filter.key(&key, none, Some(text), pick())
        };
        // No windows listed: nothing to filter.
        assert!(matches!(typed(&mut filter, "a"), Keyed::Pass));
        filter.listed.set(true);
        // Space on an empty filter presses the focused row.
        assert!(matches!(typed(&mut filter, " "), Keyed::Pass));
        // So do Esc, Enter and Backspace: nothing to clear, pick or erase.
        for key in [Named::Escape, Named::Enter, Named::Backspace] {
            assert!(matches!(
                filter.key(&named(key), none, None, pick()),
                Keyed::Pass
            ));
        }
        assert!(matches!(typed(&mut filter, "Fire"), Keyed::Taken));
        assert!(matches!(typed(&mut filter, " "), Keyed::Taken));
        typed(&mut filter, "fox");
        assert_eq!(filter.query(), "Fire fox");

        let win = |title: &str, app_id: &str| Win {
            id: 1,
            title: Some(title.into()),
            app_id: Some(app_id.into()),
            workspace: None,
            focused: false,
            urgent: false,
            slot: FLOATING,
        };
        assert!(filter.matches(&win("Mozilla FIRE FOX", "x")));
        assert!(!filter.matches(&win("firefox", "x")));
        filter.key(&named(Named::Backspace), Modifiers::CTRL, None, pick());
        assert_eq!(filter.query(), "Fire ");
        // The trailing space waits for the next word rather than emptying it.
        assert!(filter.matches(&win("kitty", "org.firefox")));
        filter.key(&named(Named::Backspace), none, None, pick());
        filter.key(&named(Named::Backspace), none, None, pick());
        assert_eq!(filter.query(), "Fir");

        // Enter is the focused row's first, and the first window's otherwise.
        assert!(matches!(
            filter.key(&named(Named::Enter), none, None, pick()),
            Keyed::Otherwise(Message::CursorLeft)
        ));
        filter.first.set(Some(7));
        assert_eq!(filter.picked(), Some(7));
        assert!(matches!(
            filter.key(&named(Named::Escape), none, None, pick()),
            Keyed::Taken
        ));
        assert_eq!((filter.query(), filter.picked()), ("", None));
        assert!(filter.matches(&win("anything", "x")));
    }

    #[test]
    fn folded_search_matches_across_case_and_unicode() {
        assert!(contains_folded("Straße – ÉTÉ", "été"));
        assert!(contains_folded("abc", ""));
        assert!(!contains_folded("ab", "abc"));
        assert!(contains_folded("xxABab", "abab"));
        // Folded a char at a time on both sides, so a final sigma matches.
        let mut filter = Filter::default();
        filter.listed.set(true);
        let key = Key::Character("ΟΔΟΣ".into());
        filter.key(&key, Modifiers::empty(), Some("ΟΔΟΣ"), Message::CursorLeft);
        assert!(contains_folded("ΟΔΟΣ", &filter.folded));
    }

    pub fn window(id: u64, workspace: u64, column: usize) -> Window {
        Window {
            id,
            title: Some(format!("window {id}")),
            app_id: Some("foot".into()),
            pid: None,
            workspace_id: Some(workspace),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: layout(column),
            focus_timestamp: None,
        }
    }

    pub fn layout(column: usize) -> WindowLayout {
        WindowLayout {
            pos_in_scrolling_layout: Some((column, 1)),
            tile_size: (100.0, 100.0),
            window_size: (100, 100),
            tile_pos_in_workspace_view: Some((0.0, 0.0)),
            window_offset_in_tile: (0.0, 0.0),
        }
    }

    pub fn workspace(id: u64, idx: u8, output: &str, active: bool) -> Workspace {
        Workspace {
            id,
            idx,
            name: None,
            output: Some(output.into()),
            is_urgent: false,
            is_active: active,
            is_focused: active && output == "DP-1",
            active_window_id: None,
        }
    }

    /// Feed niri events through a projector into a model, the way the stream
    /// and `Modules` do. How many reached the model is the message count.
    pub fn feed(projector: &mut Projector, model: &mut Model, events: Vec<NiriEvent>) -> usize {
        events
            .into_iter()
            .filter_map(|event| projector.project(event))
            .map(|event| model.update(&event))
            .count()
    }

    fn opening() -> Vec<NiriEvent> {
        vec![
            NiriEvent::WorkspacesChanged {
                workspaces: vec![
                    workspace(2, 2, "DP-1", false),
                    workspace(1, 1, "DP-1", true),
                    workspace(3, 1, "HDMI-A-1", true),
                ],
            },
            NiriEvent::WindowsChanged {
                windows: vec![window(10, 1, 2), window(11, 1, 1), window(12, 3, 1)],
            },
        ]
    }

    #[test]
    fn orders_workspaces_per_output_and_windows_by_column() {
        let mut projector = Projector::new(Needs::Detail);
        let mut model = Model::default();
        feed(&mut projector, &mut model, opening());

        let dp1 = model.spaces(Some("DP-1"));
        assert_eq!(dp1.iter().map(|s| s.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(dp1[0].windows, [11, 10]);
        assert_eq!(&*dp1[0].label, "1");
        assert!(dp1[1].windows.is_empty());
        assert_eq!(model.spaces(Some("HDMI-A-1"))[0].windows, [12]);
        assert!(model.spaces(Some("nowhere")).is_empty());
        assert_eq!(model.spaces(None).len(), 3);
        assert_eq!(model.visible(Some("DP-1")).map(|s| s.id), Some(1));

        // A column swap reorders; a floating window goes last.
        let mut floating = layout(1);
        floating.pos_in_scrolling_layout = None;
        feed(
            &mut projector,
            &mut model,
            vec![NiriEvent::WindowLayoutsChanged {
                changes: vec![(10, layout(1)), (11, floating)],
            }],
        );
        assert_eq!(model.spaces(Some("DP-1"))[0].windows, [10, 11]);
    }

    #[test]
    fn drops_events_that_change_nothing_drawn() {
        let mut projector = Projector::new(Needs::Detail);
        let mut model = Model::default();
        assert_eq!(feed(&mut projector, &mut model, opening()), 2);

        // The view scrolling moves every tile without changing a column.
        let mut scrolled = layout(2);
        scrolled.tile_pos_in_workspace_view = Some((-400.0, 0.0));
        let sent = feed(
            &mut projector,
            &mut model,
            vec![NiriEvent::WindowLayoutsChanged {
                changes: vec![(10, scrolled)],
            }],
        );
        assert_eq!(sent, 0);

        // A re-report of the same window is nothing; a new title is something.
        assert_eq!(
            feed(
                &mut projector,
                &mut model,
                vec![NiriEvent::WindowOpenedOrChanged {
                    window: window(10, 1, 2)
                }]
            ),
            0
        );
        let mut retitled = window(10, 1, 2);
        retitled.title = Some("vim".into());
        assert_eq!(
            feed(
                &mut projector,
                &mut model,
                vec![NiriEvent::WindowOpenedOrChanged { window: retitled }]
            ),
            1
        );
        assert_eq!(
            model.window(10).and_then(|w| w.title.as_deref()),
            Some("vim")
        );

        // Focus that is already where it was is nothing.
        let focus = || NiriEvent::WindowFocusChanged { id: Some(11) };
        assert_eq!(feed(&mut projector, &mut model, vec![focus(), focus()]), 1);
        assert!(model.window(11).is_some_and(|w| w.focused));
        assert!(model.window(10).is_some_and(|w| !w.focused));
    }

    #[test]
    fn placement_only_passes_moves_between_workspaces() {
        let mut projector = Projector::new(Needs::Placement);
        let mut model = Model::default();
        feed(&mut projector, &mut model, opening());

        let mut retitled = window(10, 1, 2);
        retitled.title = Some("vim".into());
        retitled.is_focused = true;
        let sent = feed(
            &mut projector,
            &mut model,
            vec![
                NiriEvent::WindowOpenedOrChanged { window: retitled },
                NiriEvent::WindowFocusChanged { id: Some(10) },
                NiriEvent::WindowUrgencyChanged {
                    id: 10,
                    urgent: true,
                },
                NiriEvent::WindowLayoutsChanged {
                    changes: vec![(10, layout(5))],
                },
                NiriEvent::WorkspaceActiveWindowChanged {
                    workspace_id: 1,
                    active_window_id: Some(10),
                },
            ],
        );
        assert_eq!(sent, 0);

        let sent = feed(
            &mut projector,
            &mut model,
            vec![NiriEvent::WindowOpenedOrChanged {
                window: window(10, 2, 1),
            }],
        );
        assert_eq!(sent, 1);
        assert_eq!(model.spaces(Some("DP-1"))[1].windows, [10]);
    }

    #[test]
    fn a_full_table_after_an_outage_reports_the_reconnect() {
        let mut model = Model::default();
        assert!(model.update(&Event::Workspaces(Arc::new(Vec::new()))));
        assert!(!model.update(&Event::Windows(Arc::new(Vec::new()))));
        assert!(!model.update(&Event::Disconnected("reset".into())));
        assert!(!model.connected());
        assert_eq!(model.lost(), Some("reset"));
        assert!(model.update(&Event::Windows(Arc::new(Vec::new()))));
        assert!(model.connected() && model.lost().is_none());
    }

    #[test]
    fn activation_moves_visibility_within_one_output() {
        let mut projector = Projector::new(Needs::Titled);
        let mut model = Model::default();
        feed(&mut projector, &mut model, opening());
        feed(
            &mut projector,
            &mut model,
            vec![
                NiriEvent::WorkspaceActivated {
                    id: 2,
                    focused: true,
                },
                NiriEvent::WorkspaceActiveWindowChanged {
                    workspace_id: 2,
                    active_window_id: Some(10),
                },
            ],
        );
        let dp1 = model.spaces(Some("DP-1"));
        assert!(!dp1[0].active && !dp1[0].focused);
        assert!(dp1[1].active && dp1[1].focused);
        assert_eq!(dp1[1].active_window, Some(10));
        // The other output keeps its own visible workspace.
        assert!(model.spaces(Some("HDMI-A-1"))[0].active);
    }

    #[test]
    fn needs_follow_the_placed_modules() {
        assert_eq!(Needs::of(false, false, false), Needs::Placement);
        // A title with no strip to sit beside is never drawn.
        assert_eq!(Needs::of(false, true, false), Needs::Placement);
        assert_eq!(Needs::of(false, false, true), Needs::Detail);
        assert_eq!(Needs::of(true, false, false), Needs::Detail);
        assert_eq!(Needs::of(true, true, true), Needs::Titled);
    }

    #[test]
    fn more_borrows_the_common_counts() {
        assert!(matches!(more(3), std::borrow::Cow::Borrowed("+3")));
        assert_eq!(more(1000), "+1000");
    }
}
