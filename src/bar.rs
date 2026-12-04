//! The bar application: one wlr-layer-shell surface per output, plus the
//! popup surfaces its modules open.

use crate::tracked::Tracker;
use cosmic::app::{Core, Task};
use cosmic::cctk::sctk::reexports::client::protocol::wl_output::WlOutput;
use cosmic::cctk::sctk::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer};
use cosmic::iced::event::wayland::{Event as WaylandEvent, OutputEvent};
use cosmic::iced::event::{self, listen_with};
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    destroy_layer_surface, get_layer_surface, set_keyboard_interactivity,
};
use cosmic::iced::platform_specific::shell::commands::popup::{
    destroy_popup, get_popup, reposition,
};
use cosmic::iced::runtime::platform_specific::wayland::layer_surface::{
    IcedOutput, SctkLayerSurfaceSettings,
};
use cosmic::iced::runtime::platform_specific::wayland::popup::{SctkPopupSettings, SctkPositioner};
use cosmic::iced::window::Id as SurfaceId;
use cosmic::iced::{Alignment, Length, Limits, Rectangle, Subscription};
use cosmic::widget::{self, autosize};
use cosmic::{Apply, Element};

use crate::config::Config;
use crate::modules::{self, Ctx, ModuleId, Modules, Open};
use std::collections::HashMap;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

/// How long to wait for the `Done` of a popup closed before iced reported it
/// open, before sending the next popup anyway. Such a popup may never have been
/// created (libcosmic drops requests, see [`Bar::closing`]), and then no `Done`
/// comes; without this every later popup would wait forever. Firing early is no
/// worse than not waiting at all.
const TEARDOWN_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(2);

/// Popup width bounds; the height follows the content.
const POPUP_MIN_WIDTH: f32 = 280.0;
pub const POPUP_MAX_WIDTH: f32 = 420.0;
/// Quick settings with a menu open: two columns and the hairline between.
const QUICK_WIDTH: f32 = 2.0 * crate::modules::group::QUICK_COLUMN + 1.0;
/// How close to the output's left edge the control center's popup may come.
const POPUP_EDGE: f32 = 6.0;
/// Tabs' width: three tabs of a reading each, or a process name and three
/// columns.
const TABS_WIDTH: f32 = 420.0;
pub const CALENDAR_MAX_WIDTH: f32 = 600.0;
const POPUP_MAX_HEIGHT: f32 = 720.0;
/// How long after a configure a bar still drawing at scale 1 asks again: past
/// the round trip a late preferred-scale event takes, short enough that a
/// wrong first frame is barely seen.
const SCALE_RECHECK: std::time::Duration = std::time::Duration::from_millis(500);

static AUTOSIZE_ID: std::sync::LazyLock<cosmic::widget::Id> =
    std::sync::LazyLock::new(|| cosmic::widget::Id::new("cosmicbar-popup"));

#[derive(Debug, Clone)]
pub enum Message {
    /// An output appeared (or its info changed): place a bar on it.
    OutputReady(WlOutput, Option<String>),
    OutputRemoved(WlOutput),
    /// A module was clicked on a particular bar surface. A tabs group's
    /// member opens the group's popup on its tab; a quick group's own cell
    /// opens the control center.
    Toggle(SurfaceId, ModuleId),
    /// Expand this member's part of the open group popup, or collapse the
    /// expanded one: a tile's chevron, a tab.
    Expand(Option<ModuleId>),
    /// The compositor told a bar surface how wide it is. Modules that can grow
    /// without bound - the taskbar - need a budget, or they push the text of
    /// every other module off the bar.
    Sized(SurfaceId, f32),
    /// How many physical pixels a bar surface draws per logical one, as the
    /// compositor's fractional-scale protocol reported it.
    Scaled(SurfaceId, f32),
    ClosePopup,
    /// Close the popup if it is this module's. An answer that arrives after
    /// the user has moved on to another popup must not close that one.
    ClosePopupOf(ModuleId),
    Control(crate::control::Command),
    /// Popup lifecycle straight from the compositor.
    PopupEvent(cosmic::iced::event::wayland::PopupEvent, SurfaceId),
    /// A destroyed popup's `Done` is overdue; see [`TEARDOWN_BACKSTOP`].
    TeardownOverdue(SurfaceId),
    /// A module's own event.
    Module(modules::ModuleEvent),
    /// Wall-clock tick: minute aligned, or per-second while a module asks.
    Tick,
    /// A key nothing on the surface it reached took, while a popup is open,
    /// with the text it types. It goes to the popup's module if that reads
    /// text, and then on to the popup; see [`crate::focus`].
    PopupKey(
        SurfaceId,
        cosmic::iced::keyboard::Key,
        cosmic::iced::keyboard::Modifiers,
        Option<cosmic::iced::core::SmolStr>,
    ),
    /// The pointer left a bar surface. iced clears the hovered widget's own
    /// state when it sees this, but a `request_redraw` from that path does not
    /// reach a layer surface, so the stale lit cell stays on screen until
    /// something else repaints. Turning the event into a message is that
    /// something else.
    CursorLeft,
    /// A bar's layout found that a different set of cells should fold into
    /// its `⋯` cell; see [`crate::overflow`].
    Fold(crate::overflow::Update),
}

impl Message {
    /// Short label for tracing. The full `Debug` of a module event can be a
    /// whole queue snapshot, which makes a debug log unreadable.
    fn label(&self) -> String {
        match self {
            Self::OutputReady(_, name) => {
                format!("OutputReady({})", name.as_deref().unwrap_or("?"))
            }
            Self::OutputRemoved(_) => "OutputRemoved".into(),
            Self::Sized(_, width) => format!("Sized({width})"),
            Self::Scaled(_, scale) => format!("Scaled({scale})"),
            Self::Toggle(_, id) => format!("Toggle({})", id.name()),
            Self::Expand(id) => format!(
                "Expand({})",
                id.map_or(std::borrow::Cow::Borrowed("-"), ModuleId::name)
            ),
            Self::ClosePopup => "ClosePopup".into(),
            Self::ClosePopupOf(id) => format!("ClosePopupOf({})", id.name()),
            Self::Control(command) => format!("Control({command:?})"),
            Self::PopupEvent(event, id) => format!("PopupEvent({event:?}, {id:?})"),
            Self::TeardownOverdue(id) => format!("TeardownOverdue({id:?})"),
            Self::Module(event) => format!("Module({})", event.label()),
            Self::Tick => "Tick".into(),
            Self::CursorLeft => "CursorLeft".into(),
            Self::PopupKey(_, key, ..) => format!("PopupKey({key:?})"),
            Self::Fold(crate::overflow::Update::Init(_)) => "Fold(Init)".into(),
            Self::Fold(crate::overflow::Update::Plan(_, plan)) => format!("Fold({plan:?})"),
        }
    }
}

/// What the seat's modifiers are after `event`, when it says. A surface losing
/// the keyboard counts as none held: the release of a key held across the
/// leave goes to whichever surface has the keyboard now, not to the bar, and a
/// Ctrl that stayed down in our books would turn the popup's plain wheel into
/// a slider gesture. The next surface to get the keyboard is told the real
/// state on entry.
fn seat_modifiers(event: &event::Event) -> Option<cosmic::iced::keyboard::Modifiers> {
    use cosmic::iced::event::wayland::{LayerEvent, PopupEvent};
    match event {
        event::Event::Keyboard(cosmic::iced::keyboard::Event::ModifiersChanged(modifiers)) => {
            Some(*modifiers)
        }
        event::Event::Window(cosmic::iced::window::Event::Unfocused)
        | event::Event::PlatformSpecific(event::PlatformSpecific::Wayland(
            WaylandEvent::Layer(LayerEvent::Unfocused, ..)
            | WaylandEvent::Popup(PopupEvent::Unfocused, ..),
        )) => Some(cosmic::iced::keyboard::Modifiers::empty()),
        _ => None,
    }
}

/// Module rects are surface-local, so the surface is part of the key.
pub type TrackedRect = (SurfaceId, ModuleId);

struct BarSurface {
    output: WlOutput,
    name: Option<String>,
    surface: SurfaceId,
    /// Logical width, from the compositor's configure.
    width: Option<f32>,
    /// Physical pixels per logical pixel; see [`Message::Scaled`].
    scale: f32,
    /// The compositor's own scale for the surface, as last asked: 1 until it
    /// answers otherwise. `scale` has the application's factor folded in, so
    /// it cannot say whether the compositor has spoken yet.
    output_scale: f32,
    /// Cells folded into the `⋯` cell, in fold order, as the regions widget
    /// last decided for this bar's width.
    folded: Vec<ModuleId>,
}

/// One cell a region draws, as [`Bar::cells`] builds it.
struct Cell<'a> {
    /// What it shows, and what its click toggles.
    id: ModuleId,
    /// What it folds as: `id`, or the group it is drawn in.
    fold_id: ModuleId,
    island: crate::theme::Island,
    /// See [`crate::overflow::Slot::after`].
    after: Option<ModuleId>,
    content: Element<'a, Message>,
}

impl<'a> Cell<'a> {
    fn alone(id: ModuleId, content: Element<'a, Message>) -> Self {
        Self {
            id,
            fold_id: id,
            island: id.island(),
            after: None,
            content,
        }
    }
}

struct Popup {
    id: SurfaceId,
    parent: SurfaceId,
    module: ModuleId,
    /// The member of the group `module` whose part is expanded; see
    /// [`Open::expanded`].
    expanded: Option<ModuleId>,
    /// The cell it hangs from: `module`'s, or for a group the member that
    /// was clicked, so the popup opens under the pointer.
    cell: ModuleId,
    /// Whether a pointer press opened it, so it grabs. One opened from a
    /// keybind has no input serial to grab with, and so no keyboard either
    /// until the bar takes it; see [`Bar::keyboard`]. Kept for a deferred open
    /// and follows the latest toggle until then; once sent it is fixed for the
    /// surface's life, so a reposition to another module keeps the grab it had.
    grab: bool,
    /// Last compositor-confirmed geometry, required by xdg-popup reposition.
    size: (u32, u32),
    /// Whether `get_popup` has been sent. It is held back while an earlier
    /// popup is still being torn down: see [`Bar::closing`].
    requested: bool,
    /// Whether iced has opened a window for it, which proves the surface exists
    /// and so will report `Done` when destroyed.
    opened: bool,
}

pub struct Bar {
    core: Core,
    now: jiff::Zoned,
    config: Config,
    modules: Modules,
    /// Every connected output, including outputs excluded by configuration.
    /// Surface placement must not be the source of truth for output discovery.
    outputs: Vec<(WlOutput, Option<String>)>,
    bars: Vec<BarSurface>,
    popup: Option<Popup>,
    /// A popup we destroyed whose `Done` has not come back yet.
    ///
    /// libcosmic will not create a popup while any destroyed surface is still
    /// alive on iced's side: it queues the request, rechecks for about 180 ms
    /// and then drops it without a word. iced lets go of a destroyed popup when
    /// it handles that popup's `Done`, and that can be late: in a nested niri
    /// it waits for an unrelated wakeup such as a module tick, a second or
    /// more. A popup asked for in that window is never shown. So the next popup
    /// is sent only once this `Done` reaches us: iced has dropped the surface
    /// by then, and the note that it did travels to libcosmic on the same
    /// channel ahead of our request.
    closing: Option<SurfaceId>,
    /// Where each clickable cell is, for anchoring its popup.
    tracker: Tracker,
    /// The bar surface switched to Exclusive keyboard interactivity for the
    /// popup that hangs from it; see `keyboard`.
    exclusive: Option<SurfaceId>,
    /// Where the bars' layouts send fold plans, once its subscription is up.
    fold_reporter: Option<crate::overflow::Reporter>,
    /// What each surface shows, as far as updates go: see `view_key`.
    revisions: Revisions,
}

/// Counts the updates that may have changed what a surface shows, so a
/// surface whose count is unchanged keeps the frame it has.
#[derive(Default)]
struct Revisions {
    /// Every update: each module has a cell on the bar.
    all: u64,
    /// Updates that were not for one module. These may change anything.
    shared: u64,
    /// Updates for each module, which change only its cell and its popup.
    modules: HashMap<ModuleId, u64>,
}

impl Revisions {
    /// Counts an update, for `module` alone if it changes only that module.
    fn record(&mut self, module: Option<ModuleId>) {
        self.all += 1;
        match module {
            Some(module) => *self.modules.entry(module).or_default() += 1,
            None => self.shared += 1,
        }
    }

    /// A key that changes whenever the popup of `module` may have. A group's
    /// popup shows its `members`, so it changes with an update for any of
    /// them: their counts only grow, so their sum moves whenever one does.
    fn popup(&self, module: ModuleId, members: &[ModuleId]) -> u64 {
        if module == ModuleId::Overflow {
            return self.all;
        }
        let count = |module: &ModuleId| self.modules.get(module).copied().unwrap_or(0);
        let members: u64 = members.iter().map(count).sum();
        BuildHasherDefault::<DefaultHasher>::default().hash_one((
            self.shared,
            count(&module),
            members,
        ))
    }
}

impl cosmic::Application for Bar {
    /// One worker: the bar's async work is waiting on sockets and timers, and
    /// anything slow runs in `spawn_blocking`. A pool would hand every wakeup
    /// from one parked thread to another.
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = Config;
    type Message = Message;
    const APP_ID: &'static str = "dev.cosmicbar.Bar";

    fn init(mut core: Core, config: Config) -> (Self, Task<Message>) {
        // libcosmic's own Tab handling runs iced's `focus_next` over every
        // surface at once, bar cells included, and turns Esc into
        // `on_escape`. Popups have their own keyboard model (`focus`), and the
        // raw listener behind libcosmic's was handed every event, pointer
        // motion included, to look for those two keys.
        core.set_keyboard_nav(false);
        let mut modules = Modules::default();
        modules.sync_extensions(&config);
        modules.configure(&config);
        (
            Self {
                core,
                now: jiff::Zoned::now(),
                config,
                modules,
                outputs: Vec::new(),
                bars: Vec::new(),
                popup: None,
                closing: None,
                tracker: Tracker::default(),
                exclusive: None,
                fold_reporter: None,
                revisions: Revisions::default(),
            },
            modules::brightness::State::load_modes(),
        )
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        log::debug!("update {}", message.label());
        self.revisions.record(match &message {
            Message::Module(event) => event.module(),
            _ => None,
        });
        let task = match message {
            Message::OutputReady(output, name) => self.output_ready(output, name),
            Message::OutputRemoved(output) => {
                self.outputs.retain(|(known, _)| *known != output);
                self.remove_bar(&output)
            }
            Message::Fold(crate::overflow::Update::Init(reporter)) => {
                self.fold_reporter = Some(reporter);
                Task::none()
            }
            Message::Fold(crate::overflow::Update::Plan(surface, plan)) => {
                if let Some(bar) = self.bars.iter_mut().find(|bar| bar.surface == surface) {
                    bar.folded = plan;
                }
                Task::none()
            }
            Message::Toggle(parent, module) => self.toggle_popup(parent, module, true),
            Message::Control(crate::control::Command::Toggle(module)) => {
                // Keybinds have no pointer, so the popup opens on the first bar.
                match self.bars.first().map(|bar| bar.surface) {
                    // No input serial behind a keybind, so no pointer grab:
                    // the compositor would dismiss a grabbing popup at once.
                    Some(parent) => self.toggle_popup(parent, module, false),
                    None => Task::none(),
                }
            }
            Message::Control(crate::control::Command::Close) => self.close_popup(),
            Message::Control(crate::control::Command::Reload) => self.reload(),
            Message::Control(crate::control::Command::BrightnessMode(name)) => {
                self.modules.brightness.update(match name {
                    Some(name) => modules::brightness::Event::ApplyNamed(name),
                    None => modules::brightness::Event::CycleMode,
                })
            }
            Message::ClosePopup => self.close_popup(),
            Message::ClosePopupOf(module) => match &self.popup {
                Some(popup) if popup.module == module || popup.expanded == Some(module) => {
                    self.close_popup()
                }
                _ => Task::none(),
            },
            Message::Expand(member) => {
                // The popup does not move: the pointer is in it, not on the bar.
                if let Some(popup) = self.popup.as_mut() {
                    popup.expanded = self.modules.expanded(popup.module, member);
                }
                Task::none()
            }
            Message::PopupEvent(cosmic::iced::event::wayland::PopupEvent::Done, id) => {
                // The compositor already destroyed it; only our state is stale.
                if self.popup.as_ref().is_some_and(|popup| popup.id == id) {
                    self.popup = None;
                }
                self.torn_down(id)
            }
            Message::TeardownOverdue(id) => {
                if self.closing == Some(id) {
                    log::warn!("no Done for popup {id:?}; opening the next one anyway");
                }
                self.torn_down(id)
            }
            Message::PopupEvent(
                cosmic::iced::event::wayland::PopupEvent::Configured { width, height, .. },
                id,
            ) => {
                if let Some(popup) = self.popup.as_mut().filter(|popup| popup.id == id) {
                    popup.size = (width, height);
                }
                Task::none()
            }
            Message::PopupEvent(..) => Task::none(),
            Message::Module(event) => self.modules.update(event),
            Message::Tick => {
                self.now = jiff::Zoned::now();
                self.modules.date.sync_today(&self.now);
                Task::none()
            }
            // Nothing to change: the point is the frame this message causes.
            Message::CursorLeft => Task::none(),
            // A key the popup saw itself already reached its widgets; only one
            // that landed on a bar surface needs carrying over.
            Message::PopupKey(surface, key, modifiers, text) => match &self.popup {
                Some(popup) if popup.id != surface => {
                    let module = popup.module;
                    match self.modules.key(module, &key, modifiers, text.as_deref()) {
                        crate::focus::Keyed::Taken => crate::focus::unfocus(),
                        crate::focus::Keyed::Pass => {
                            crate::focus::deliver(module, key, modifiers, None)
                        }
                        crate::focus::Keyed::Otherwise(message) => {
                            crate::focus::deliver(module, key, modifiers, Some(message))
                        }
                    }
                }
                _ => Task::none(),
            },
            // Popups resize too; only a bar has a width or a scale to keep. A
            // popup's first size is iced reporting its window open, which
            // proves the surface exists and will report `Done` when destroyed.
            Message::Sized(surface, width) => {
                match self.bars.iter_mut().find(|bar| bar.surface == surface) {
                    Some(bar) => {
                        bar.width = Some(width);
                        // iced keeps a surface's fractional scale to itself:
                        // the protocol event only updates the window's
                        // viewport and is never forwarded as an application
                        // event, and the `Rescaled` event exists only for
                        // winit windows. So the bar asks, on every configure.
                        // A new scale on a layer surface spanning its output
                        // always comes with a new logical width (the output's
                        // pixels did not change), so this is also every
                        // moment it can change.
                        let query = move || {
                            cosmic::iced::window::scale_factor(surface).map(move |scale| {
                                cosmic::Action::App(Message::Scaled(surface, scale))
                            })
                        };
                        // The protocol does not order the preferred scale
                        // against the first configure, and a compositor that
                        // sends it after would leave the bar at 1 for good. A
                        // bar still at 1 asks once more, a beat later: one
                        // timer per configure, which is a handful a session.
                        match bar.output_scale == 1.0 {
                            true => Task::batch([
                                query(),
                                cosmic::Task::<()>::future(tokio::time::sleep(SCALE_RECHECK))
                                    .then(move |()| query()),
                            ]),
                            false => query(),
                        }
                    }
                    None => {
                        if let Some(popup) = self.popup.as_mut().filter(|popup| popup.id == surface)
                        {
                            popup.opened = true;
                        }
                        Task::none()
                    }
                }
            }
            Message::Scaled(surface, scale) => {
                // The viewport iced draws with is the protocol's scale times
                // the application's own scale factor.
                let factor = self.core.scale_factor();
                if let Some(bar) = self.bars.iter_mut().find(|bar| bar.surface == surface) {
                    bar.output_scale = scale;
                    bar.scale = scale * factor;
                }
                Task::none()
            }
        };
        // A group's popup keeps a part that still has something to show; tabs
        // always show one.
        if let Some(popup) = self.popup.as_mut() {
            popup.expanded = self.modules.expanded(popup.module, popup.expanded);
        }
        // A module's popup can empty out under it — an extension restarting
        // sends a frame with nothing in it — and a module with no popup has no
        // clickable cell either, so nothing on the bar would dismiss the empty
        // card left behind.
        let stale = self
            .popup
            .as_ref()
            .is_some_and(|popup| !self.has_popup(popup.parent, popup.module));
        let task = match stale {
            true => Task::batch([task, self.close_popup()]),
            false => task,
        };
        // After every message for the same reason as `set_popup` below: a
        // popup leaves by Esc, a toggle, the compositor or its output going
        // away, and the keyboard has to come back on every one of those paths.
        // Chained ahead of the rest, as a grab is only given the keyboard if
        // the compositor already has the interactivity when it arrives.
        let task = self.keyboard().chain(task);
        // Extensions are told which popup is open here rather than at each site
        // that opens or closes one: the compositor dismisses popups on its own,
        // so the only reliable moment is after whatever just happened.
        let dismissed = self.modules.set_popup(self.open());
        crate::focus::publish(
            self.popup.is_some(),
            self.popup
                .as_ref()
                .map_or_else(Default::default, |popup| self.modules.claims(popup.module)),
        );
        join(task, dismissed)
    }

    fn subscription(&self) -> Subscription<Message> {
        let open = self.open();
        let mut subscriptions = self.modules.subscriptions(&self.config, open);

        subscriptions.push(tick(
            self.config.clock_shows_seconds() || self.modules.fast_tick(&self.config, open),
        ));

        subscriptions.push(crate::control::subscription());
        subscriptions.push(Config::watch());

        subscriptions.push(crate::overflow::subscription());

        subscriptions.push(listen_with(|event, status, id| {
            // Seat state for the popup's sliders, which iced never tells (see
            // `slider`). Recorded in place: no message, no rebuild.
            if let Some(modifiers) = seat_modifiers(&event) {
                crate::slider::modifiers_changed(modifiers);
            }
            match event {
                // A key the open popup uses, that nothing where it landed
                // took. Read here rather than by a listener of its own while a
                // popup is open: every listener is handed every event, pointer
                // motion included, on its own channel and wake.
                event::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    text,
                    ..
                }) if status == event::Status::Ignored && crate::focus::wanted(&key, modifiers) => {
                    Some(Message::PopupKey(id, key, modifiers, text))
                }
                // A layer surface learns its width from the compositor's configure,
                // as `Opened` first and `Resized` on every change after.
                event::Event::Window(
                    cosmic::iced::window::Event::Opened { size, .. }
                    | cosmic::iced::window::Event::Resized(size),
                ) => Some(Message::Sized(id, size.width)),
                event::Event::PlatformSpecific(event::PlatformSpecific::Wayland(
                    WaylandEvent::Output(output_event, output),
                )) => match output_event {
                    OutputEvent::Created(info) => Some(Message::OutputReady(
                        output,
                        info.and_then(|info| info.name),
                    )),
                    OutputEvent::InfoUpdate(info) => Some(Message::OutputReady(output, info.name)),
                    OutputEvent::Removed => Some(Message::OutputRemoved(output)),
                },
                // The compositor dismisses a popup on its own when the grab is
                // broken (a click elsewhere, a keybind, focus loss). Without this
                // the bar would still believe the popup is open and the next click
                // on the module would only "close" it.
                event::Event::PlatformSpecific(event::PlatformSpecific::Wayland(
                    WaylandEvent::Popup(popup_event, _surface, id),
                )) => Some(Message::PopupEvent(popup_event, id)),
                // A cell lit under the pointer stays lit after the pointer leaves
                // the bar: iced's own `request_redraw` does not reach a layer
                // surface, so the bar repaints on the message instead.
                event::Event::Mouse(cosmic::iced::mouse::Event::CursorLeft) => {
                    Some(Message::CursorLeft)
                }
                _ => None,
            }
        }));

        Subscription::batch(subscriptions)
    }

    /// Unused: the bar has no main window.
    fn view(&self) -> Element<'_, Message> {
        widget::text("").into()
    }

    /// A popup shows one module, so an update for another module leaves it
    /// as it is: with a popup open, the samplers' beat would otherwise rebuild
    /// and redraw the card once for each module that reported. A group's
    /// popup shows its members, and changes with any of them. The overflow
    /// popup shows the cells of many, and the bars a cell of every module, so
    /// those change with any update.
    fn view_key(&self, id: SurfaceId) -> Option<u64> {
        Some(match &self.popup {
            Some(popup) if popup.id == id => self
                .revisions
                .popup(popup.module, self.config.members(popup.module)),
            _ => self.revisions.all,
        })
    }

    fn view_window(&self, id: SurfaceId) -> Element<'_, Message> {
        if let Some(popup) = &self.popup
            && popup.id == id
        {
            return self.view_popup(popup);
        }
        if self.bars.iter().any(|bar| bar.surface == id) {
            return self.view_bar(id);
        }
        log::debug!("view_window for unknown surface {id:?}");
        widget::text("").into()
    }
}

impl Bar {
    fn output_ready(&mut self, output: WlOutput, name: Option<String>) -> Task<Message> {
        crate::session::exit_with_display(&output);
        let name = if let Some((_, known_name)) =
            self.outputs.iter_mut().find(|(known, _)| *known == output)
        {
            if name.is_some() {
                *known_name = name;
            }
            known_name.clone()
        } else {
            self.outputs.push((output.clone(), name.clone()));
            name
        };
        if !self.config.wants_output(name.as_deref()) {
            return self.remove_bar(&output);
        }
        self.add_bar(output, name)
    }

    fn ctx_for(&self, surface: Option<SurfaceId>) -> Ctx {
        let bar = surface
            .or_else(|| self.popup.as_ref().map(|popup| popup.parent))
            .and_then(|surface| self.bars.iter().find(|bar| bar.surface == surface));
        let output = bar.and_then(|bar| bar.name.clone());
        Ctx {
            palette: self.config.palette(),
            height: self.config.height,
            output,
            now_ms: self.now.timestamp().as_millisecond(),
            font_size: self.config.font_size,
            terminal: self.config.terminal.clone(),
            launcher: self.config.launcher.clone(),
            launcher_icon: self.config.launcher_icon.clone(),
            time_format: self.config.time_format.clone(),
            taskbar_scope: self.config.taskbar_scope,
            width: bar.and_then(|bar| bar.width),
            scale: bar.map_or(1.0, |bar| bar.scale),
        }
    }

    fn add_bar(&mut self, output: WlOutput, name: Option<String>) -> Task<Message> {
        if let Some(existing) = self.bars.iter_mut().find(|bar| bar.output == output) {
            // InfoUpdate for an output we already carry: only the name can change.
            if name.is_some() {
                existing.name = name;
            }
            return Task::none();
        }
        if !self.config.wants_output(name.as_deref()) {
            return Task::none();
        }

        let surface = SurfaceId::unique();
        let height = self.config.height;
        self.bars.push(BarSurface {
            output: output.clone(),
            name,
            surface,
            width: None,
            scale: 1.0,
            output_scale: 1.0,
            folded: Vec::new(),
        });

        get_layer_surface(SctkLayerSurfaceSettings {
            id: surface,
            layer: if self.config.overlay_layer {
                Layer::Overlay
            } else {
                Layer::Top
            },
            // None until a popup hangs from it; see `keyboard`.
            keyboard_interactivity: KeyboardInteractivity::None,
            anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            output: IcedOutput::Output(output),
            namespace: "cosmicbar".into(),
            size: Some((None, Some(height))),
            exclusive_zone: height as i32,
            size_limits: Limits::NONE
                .min_width(1.0)
                .min_height(height as f32)
                .max_height(height as f32),
            ..Default::default()
        })
    }

    fn remove_bar(&mut self, output: &WlOutput) -> Task<Message> {
        let Some(index) = self.bars.iter().position(|bar| &bar.output == output) else {
            return Task::none();
        };
        let removed = self.bars.remove(index);
        self.tracker
            .retain(|(surface, _)| *surface != removed.surface);
        let mut tasks = vec![destroy_layer_surface(removed.surface)];
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.parent == removed.surface)
        {
            tasks.push(self.close_popup());
        }
        Task::batch(tasks)
    }

    /// Re-read the config file. Layout, palette and height are picked up live;
    /// a bar surface only has to be rebuilt when its output set, layer or height
    /// changed, and a popup for a module that is no longer placed is dropped.
    fn reload(&mut self) -> Task<Message> {
        let previous = std::mem::replace(&mut self.config, Config::load());
        crate::theme::set_fonts(&self.config);
        self.modules.sync_extensions(&self.config);
        self.modules.configure(&self.config);
        // The brightness modes file is edited by hand as well as by the popup.
        let mut tasks = vec![
            modules::brightness::State::load_modes(),
            self.modules
                .brightness
                .update(modules::brightness::Event::Rediscover),
        ];

        if self
            .popup
            .as_ref()
            .is_some_and(|popup| !self.config.wants(popup.module))
        {
            tasks.push(self.close_popup());
        }

        if previous.height != self.config.height
            || previous.outputs != self.config.outputs
            || previous.overlay_layer != self.config.overlay_layer
        {
            let outputs = self.outputs.clone();
            for (output, _) in &outputs {
                tasks.push(self.remove_bar(output));
            }
            for (output, name) in outputs {
                tasks.push(self.add_bar(output, name));
            }
        }

        Task::batch(tasks)
    }

    /// Give the bar a popup hangs from the keyboard while it is up, and no
    /// bar the keyboard at any other time.
    ///
    /// A bar takes no keyboard of its own: a click on a cell would otherwise
    /// leave the keyboard on the bar, so that after picking a window from the
    /// taskbar, or glancing at the calendar, typing goes nowhere until the
    /// window is clicked. niri keeps an on-demand layer's focus until
    /// something else is clicked, and activating a window over IPC does not
    /// end it.
    ///
    /// While a popup is up its bar is Exclusive. A keybind-opened popup has
    /// no input serial to grab with, so nothing else would give it the
    /// keyboard: keys reach the bar and the popup through `focus`. A
    /// pointer-opened one grabs, but niri only hands a grab the keyboard if
    /// the layer it hangs from can take it, and a wlroots grab leaves the
    /// keyboard wherever it was. Exclusive is sent ahead of the popup (see
    /// `update`) and libcosmic commits it at once, so the compositor has it
    /// before the grab. None, once the popup is gone, hands the keyboard
    /// straight back.
    fn keyboard(&mut self) -> Task<Message> {
        let wanted = self.popup.as_ref().map(|popup| popup.parent);
        if wanted == self.exclusive {
            return Task::none();
        }
        let previous = std::mem::replace(&mut self.exclusive, wanted);
        let mut tasks = Vec::new();
        // A bar that went with its output has nothing to hand back.
        if let Some(previous) = previous.filter(|surface| self.has_bar(*surface)) {
            tasks.push(set_keyboard_interactivity(
                previous,
                KeyboardInteractivity::None,
            ));
        }
        if let Some(wanted) = wanted {
            tasks.push(set_keyboard_interactivity(
                wanted,
                KeyboardInteractivity::Exclusive,
            ));
        }
        Task::batch(tasks)
    }

    fn has_bar(&self, surface: SurfaceId) -> bool {
        self.bars.iter().any(|bar| bar.surface == surface)
    }

    fn close_popup(&mut self) -> Task<Message> {
        match self.popup.take() {
            Some(popup) if popup.requested => {
                let id = popup.id;
                self.closing = Some(id);
                if popup.opened {
                    return destroy_popup(id);
                }
                // Not seen to open, so libcosmic may have dropped the request,
                // and a surface that never existed never reports `Done`.
                Task::batch([
                    destroy_popup(id),
                    cosmic::task::future(async move {
                        tokio::time::sleep(TEARDOWN_BACKSTOP).await;
                        Message::TeardownOverdue(id)
                    }),
                ])
            }
            // Never sent to the compositor, so there is nothing to destroy.
            _ => Task::none(),
        }
    }

    /// The popup `id` is gone (or presumed gone): a popup held back for it can
    /// be sent now.
    fn torn_down(&mut self, id: SurfaceId) -> Task<Message> {
        if self.closing != Some(id) {
            return Task::none();
        }
        self.closing = None;
        self.open_popup()
    }

    /// Send `get_popup` for the current popup, unless it was already sent or an
    /// earlier popup is still being torn down.
    fn open_popup(&mut self) -> Task<Message> {
        if self.closing.is_some() {
            return Task::none();
        }
        let Some(popup) = self.popup.as_ref().filter(|popup| !popup.requested) else {
            return Task::none();
        };
        let (id, parent, module, grab) = (popup.id, popup.parent, popup.module, popup.grab);
        let expanded = popup.expanded;
        let positioner = popup_positioner(
            self.placement(parent, module, popup.cell),
            popup.size,
            self.popup_widths(module, expanded),
        );
        if let Some(popup) = self.popup.as_mut() {
            popup.requested = true;
        }
        log::debug!(
            "opening popup {id:?} for {} on {parent:?}, grab={grab}",
            module.name()
        );
        get_popup(SctkPopupSettings {
            parent,
            id,
            positioner,
            parent_size: None,
            // A pointer-driven popup grabs so a click elsewhere dismisses it;
            // a keybind-driven one has no serial to grab with.
            grab,
            close_with_children: true,
            input_zone: None,
        })
    }

    /// Where a module's cell is on a bar surface, for positioning its popup.
    ///
    /// A folded cell is not on the bar, and the rectangle it last reported is
    /// where it used to be: its popup hangs from the `⋯` cell instead. So does
    /// a member of a folded group.
    fn anchor(&self, parent: SurfaceId, module: ModuleId) -> Rectangle {
        let folded = self.folded(parent);
        let folded = folded.contains(&module)
            || self
                .config
                .group_of(module)
                .is_some_and(|group| folded.contains(&group));
        let cell = match folded {
            true => ModuleId::Overflow,
            false => module,
        };
        // A tabs group has no cell of its own, only its members': asked for
        // by name (`cosmicbar toggle group:system`), it opens under the first.
        self.tracker
            .get(&(parent, cell))
            .or_else(|| {
                self.config
                    .members(cell)
                    .iter()
                    .find_map(|&member| self.tracker.get(&(parent, member)))
            })
            .unwrap_or(Rectangle {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: self.config.height as f32,
            })
    }

    /// Where `module`'s popup, opened from `cell`, hangs on `parent`.
    ///
    /// Centred under the cell, except the control center: its right edge at
    /// its cell's, which ends the island. A member's menu opens on its left,
    /// so the popup grows leftward into it and the control center stays
    /// where it was, under the pointer.
    fn placement(&self, parent: SurfaceId, module: ModuleId, cell: ModuleId) -> Placement {
        let anchor = self.anchor(parent, cell);
        match self.config.group(module).map(|group| group.layout) {
            Some(crate::config::GroupLayout::Quick) => Placement::Ending {
                right: quick_right(anchor.x + anchor.width),
                y: anchor.y,
                height: anchor.height,
            },
            _ => Placement::Under(anchor),
        }
    }

    /// Open `cell`'s popup on `parent`, or close it if it is open. A tabs
    /// group's member opens the group's popup on its own tab; asked for again
    /// it closes it, and another member of the same group only switches the
    /// tab. A quick group's member opens its own popup.
    fn toggle_popup(&mut self, parent: SurfaceId, cell: ModuleId, grab: bool) -> Task<Message> {
        // Every config declares the shipped groups, placed or not; a popup for
        // one that is not on the bar would anchor to nothing and show modules
        // the bar does not run.
        if matches!(cell, ModuleId::Group(_)) && !self.config.wants(cell) {
            log::debug!("{} is not placed; no popup", cell.name());
            return Task::none();
        }
        let (module, asked) = match self.config.opened_by(cell) {
            Some(group) => (group, Some(cell)),
            None => (cell, None),
        };
        let expanded = self.modules.expanded(module, asked);
        if let Some(popup) = self
            .popup
            .as_mut()
            .filter(|popup| popup.module == module && popup.parent == parent)
        {
            // Within one group's popup only the part changes; the popup stays
            // where it opened rather than chase the pointer along the island.
            if asked.is_some() && expanded.is_some() && popup.expanded != expanded {
                popup.expanded = expanded;
                return Task::none();
            }
            return self.close_popup();
        }
        if !self.has_popup(parent, module) {
            return self.close_popup();
        }

        // Keep the grabbing xdg-popup alive while moving between cells on the
        // same bar. Destroying it and creating a replacement in one update races
        // the compositor's `popup_done` and can consume the click without ever
        // mapping the replacement. Reposition is the protocol operation made
        // for this case; it also preserves the grab and lets the content
        // transition without flashing a second surface.
        let placement = self.placement(parent, module, cell);
        let widths = self.popup_widths(module, expanded);
        if let Some(popup) = self.popup.as_mut().filter(|popup| popup.parent == parent) {
            popup.module = module;
            popup.expanded = expanded;
            popup.cell = cell;
            if !popup.requested {
                // Still held back: it opens at the new cell when it is sent.
                popup.grab = grab;
                return Task::none();
            }
            return reposition(popup.id, popup_positioner(placement, popup.size, widths));
        }

        // Another bar's popup, if any, has to go first; this one waits for it.
        let close = self.close_popup();
        self.popup = Some(Popup {
            id: SurfaceId::unique(),
            parent,
            module,
            expanded,
            cell,
            grab,
            size: (360, 240),
            requested: false,
            opened: false,
        });
        if let Some(closing) = self.closing {
            log::debug!(
                "{} popup waits for {closing:?} to be torn down",
                module.name()
            );
        }
        Task::batch([close, self.open_popup()])
    }

    fn view_popup(&self, popup: &Popup) -> Element<'_, Message> {
        let ctx = self.ctx_for(Some(popup.parent));
        let content = match popup.module {
            ModuleId::Overflow => self.overflow_popup(popup.parent, &ctx),
            module => self.modules.popup(module, &ctx),
        };
        // The two must agree: `has_popup` is what makes the cell clickable and
        // what keeps this surface up, so a module answering `true` and then
        // building nothing would leave an empty card on screen.
        debug_assert_eq!(
            content.is_some(),
            self.has_popup(popup.parent, popup.module),
            "{}: has_popup disagrees with popup()",
            popup.module.name()
        );
        let content = content.unwrap_or_else(|| widget::text("").into());

        // A card taller than the compositor will map scrolls rather than
        // losing its bottom: a group's tab stacks a member's whole popup under
        // the tab strip and the process table, and a quick-settings menu can
        // run longer than the control center beside it.
        let content = crate::popup::scroll_card(
            crate::hover::guard(crate::focus::scope(content, popup.module)),
            POPUP_MAX_HEIGHT,
            crate::theme::popup_radius(),
        );
        autosize::autosize(
            crate::popup::transition(
                content
                    .apply(widget::container)
                    .class(crate::theme::popup(ctx.palette)),
                popup.module,
            ),
            AUTOSIZE_ID.clone(),
        )
        .limits({
            let (min, max) = self.popup_widths(popup.module, popup.expanded);
            Limits::NONE
                .min_width(min)
                .min_height(1.0)
                .max_width(max)
                .max_height(POPUP_MAX_HEIGHT)
        })
        .into()
    }

    /// Whether `id` has a popup to open from `surface`: the `⋯` cell has one
    /// while that bar folds something, a tabs group's member when the group
    /// does, any other cell when its module does.
    fn has_popup(&self, surface: SurfaceId, id: ModuleId) -> bool {
        match id {
            ModuleId::Overflow => !self.folded(surface).is_empty(),
            id => {
                self.modules.has_popup(id)
                    || self
                        .config
                        .opened_by(id)
                        .is_some_and(|group| self.modules.has_popup(group))
            }
        }
    }

    /// The popup on screen, as the modules see it.
    fn open(&self) -> Option<Open> {
        self.popup.as_ref().map(|popup| Open {
            id: popup.module,
            expanded: popup.expanded,
        })
    }

    /// The narrowest and widest `module`'s popup may be, with `expanded`'s
    /// part open. Quick settings are one column, or two with a menu open; tabs are a little wider than one
    /// module's popup, for the process table's three columns beside its names.
    fn popup_widths(&self, module: ModuleId, expanded: Option<ModuleId>) -> (f32, f32) {
        match (module, self.config.group(module).map(|group| group.layout)) {
            (ModuleId::Date, _) => (1.0, CALENDAR_MAX_WIDTH),
            (_, Some(crate::config::GroupLayout::Quick)) => {
                // A menu is beside the control center exactly when the
                // expanded member has a popup; one that lost it since (an
                // adapter gone, the sound server down) leaves one column.
                let width = match expanded.is_some_and(|member| self.modules.has_popup(member)) {
                    true => QUICK_WIDTH,
                    false => crate::modules::group::QUICK_COLUMN,
                };
                (width, width)
            }
            (_, Some(crate::config::GroupLayout::Tabs)) => (TABS_WIDTH, TABS_WIDTH + 40.0),
            _ => (POPUP_MIN_WIDTH, POPUP_MAX_WIDTH),
        }
    }

    /// The cells `surface` has folded into its `⋯` cell.
    fn folded(&self, surface: SurfaceId) -> &[ModuleId] {
        self.bars
            .iter()
            .find(|bar| bar.surface == surface)
            .map_or(&[], |bar| &bar.folded)
    }

    /// The `⋯` popup: each folded cell as it would read on the bar, with its
    /// name. A row opens that cell's popup, hung from the `⋯` cell, and a
    /// right-click does the cell's own verb, as on the bar.
    fn overflow_popup<'a>(&'a self, parent: SurfaceId, ctx: &Ctx) -> Option<Element<'a, Message>> {
        let folded = self.folded(parent);
        if folded.is_empty() {
            return None;
        }
        let mut list = crate::popup::column();
        let mut listed: Vec<ModuleId> = Vec::with_capacity(folded.len());
        // A folded group is listed as its cells, in bar order (its members,
        // then its own), each opening what it opens on the bar.
        let placed = self
            .config
            .left
            .iter()
            .chain(&self.config.center)
            .chain(&self.config.right);
        let cells = placed.flat_map(|&id| {
            let members = self.config.members(id).iter().copied();
            members.chain(std::iter::once(id))
        });
        for id in cells {
            let here = folded.contains(&id)
                || self
                    .config
                    .group_of(id)
                    .is_some_and(|group| folded.contains(&group));
            if !here || listed.contains(&id) {
                continue;
            }
            listed.push(id);
            let Some(content) = self.bar_cell(id, ctx) else {
                continue;
            };
            let name = match id {
                // The only group with a cell of its own is a quick one.
                ModuleId::Group(_) => "control center".into(),
                id => crate::overflow::name(id),
            };
            let line = widget::Row::new()
                .push(content)
                .push(widget::space::horizontal().width(Length::Fill))
                .push(crate::popup::detail(name, ctx))
                .spacing(crate::popup::ROW_GAP)
                .align_y(Alignment::Center);
            let row = crate::popup::row(
                line,
                ctx.palette,
                self.has_popup(parent, id)
                    .then_some(Message::Toggle(parent, id)),
            );
            list = list.push(match self.modules.right_click(id) {
                Some(message) => modules::pointer::Pointer::new(row).on_right(message).wrap(),
                None => row,
            });
        }
        Some(
            crate::popup::Card::new()
                .block(crate::popup::section("folded to fit", ctx))
                .list(list)
                .build(),
        )
    }

    fn view_bar(&self, surface: SurfaceId) -> Element<'_, Message> {
        let ctx = self.ctx_for(Some(surface));
        let height = Length::Fixed(self.config.height as f32);

        // One slot per cell, a group's members each a cell, and one for the
        // `⋯` cell.
        let cells: usize = self
            .config
            .left
            .iter()
            .chain(&self.config.center)
            .chain(&self.config.right)
            .map(|&id| self.config.cells(id))
            .sum();
        let capacity = cells + 1;
        let mut fold = crate::overflow::Fold::new(
            self.folded(surface),
            capacity,
            crate::overflow::Spacing {
                island: crate::regions::ISLAND_GAP,
                hairline: crate::hairline::width(ctx.scale),
                region: crate::regions::GAP,
            },
        );
        fold.report = self
            .fold_reporter
            .clone()
            .map(|reporter| (reporter, surface));
        // The `⋯` cell goes where the config places it, or else first in the
        // quick settings' island, or else at the inner end of the right
        // region: beside the status cells it mostly holds, either way.
        let implicit = (!self.config.wants(ModuleId::Overflow)).then_some(ModuleId::Overflow);
        let host = implicit.and_then(|_| {
            self.config.modules().find(|&id| {
                self.config
                    .group(id)
                    .is_some_and(|group| group.layout == crate::config::GroupLayout::Quick)
            })
        });
        let implicit = implicit.filter(|_| host.is_none());
        let left = self.region(
            surface,
            0,
            self.config.left.iter().copied(),
            host,
            &ctx,
            &mut fold,
        );
        // The center splits where the config's islands do, so the regions
        // widget can put the gap there on the bar's midline.
        let split = self.config.center_split();
        let (start, end) = self.config.center.split_at(split.unwrap_or(0));
        let start = self.region(surface, 1, start.iter().copied(), host, &ctx, &mut fold);
        let end = self.region(surface, 2, end.iter().copied(), host, &ctx, &mut fold);
        let right = self.region(
            surface,
            3,
            implicit
                .into_iter()
                .chain(self.config.right.iter().copied()),
            host,
            &ctx,
            &mut fold,
        );
        let regions = [left, start, end, right].map(|islands| self.islands(islands));

        crate::hover::guard(
            crate::regions::folding(
                regions,
                self.config.height as f32,
                ctx.scale,
                split.is_some(),
                fold,
            )
            .apply(widget::container)
            .class(crate::theme::bar(ctx.palette))
            .padding([0.0, 8.0])
            .width(Length::Fill)
            .height(height),
        )
    }

    /// Modules are laid out left to right; a module either opens an island or
    /// joins the one its left neighbour opened, in which case the two are welded
    /// into a single rounded pill with a hairline between them — what the waybar
    /// powerline glyphs were imitating. A group is its members' cells welded
    /// into one pill, led by the `⋯` cell when it is the group that `host`s it.
    ///
    /// Every cell is registered with `fold`, and a folded one is built all the
    /// same and handed to it to be measured instead of placed. A group's cells
    /// are registered under the group's id, so they fold as one.
    ///
    /// The islands of one of [`crate::regions`]' parts (a region, or a half
    /// of the center), in order, for [`Self::islands`] to lay out.
    fn region<'a>(
        &'a self,
        surface: SurfaceId,
        part: u8,
        ids: impl Iterator<Item = ModuleId>,
        host: Option<ModuleId>,
        ctx: &Ctx,
        fold: &mut crate::overflow::Fold<'a>,
    ) -> Vec<Element<'a, Message>> {
        let mut islands = Vec::new();

        let mut group: Vec<(ModuleId, usize, Element<'a, Message>)> = Vec::new();
        let mut group_island = None;
        // The fold id of the last cell drawn, for a slot's `after`.
        let mut last = None;

        for placed in ids {
            for cell in self.cells(placed, host, ctx, fold) {
                let Cell {
                    id,
                    fold_id,
                    island,
                    after,
                    content,
                } = cell;
                let priority = crate::overflow::priority(&self.config, fold_id);
                let Some(slot) = fold.slot(crate::overflow::Slot {
                    part,
                    id: fold_id,
                    island,
                    priority,
                    after,
                }) else {
                    continue;
                };
                let shown = match fold_id {
                    ModuleId::Overflow => !fold.current.is_empty(),
                    id => !fold.folded(id),
                };
                if !shown {
                    // Padded and wrapped as on the bar, so the width it records
                    // is the width it would take there.
                    let radius = [crate::theme::ISLAND_RADIUS; 4];
                    let cell = self.cell(surface, island.opened(), id, content, radius, ctx);
                    let probe = fold.probe(slot, cell);
                    fold.hide(probe);
                    continue;
                }
                // A `Join` continues the island to its left; anything else
                // closes it and opens its own. There has to be an island to
                // continue: first in the region, or after a module that paints
                // none, a `Join` opens one rather than losing its background to
                // a neighbour that has none. The width model in
                // `crate::overflow` reads the same rule off the same slots.
                let joins =
                    after.is_some_and(|after| last == Some(after)) || island.joins(group_island);
                if !joins && !group.is_empty() {
                    islands.push(self.island_group(
                        surface,
                        group_island,
                        std::mem::take(&mut group),
                        ctx,
                        fold,
                    ));
                }
                if !joins {
                    group_island = Some(island.opened());
                }
                last = Some(fold_id);
                group.push((id, slot, content));
            }
        }
        if !group.is_empty() {
            islands.push(self.island_group(surface, group_island, group, ctx, fold));
        }
        islands
    }

    /// `islands` side by side, an island gap apart.
    fn islands<'a>(&self, islands: Vec<Element<'a, Message>>) -> Element<'a, Message> {
        widget::Row::with_children(islands)
            .spacing(crate::regions::ISLAND_GAP)
            .align_y(Alignment::Center)
            .height(Length::Fixed(self.config.height as f32))
            .into()
    }

    /// The cells `placed` draws: its own, or a group's members' and then the
    /// group's own (a quick group's control center), led by the `⋯` cell when
    /// the group hosts it. The first opens the pill, or joins the `⋯` cell's
    /// while that shows; the rest join it.
    fn cells<'a>(
        &'a self,
        placed: ModuleId,
        host: Option<ModuleId>,
        ctx: &Ctx,
        fold: &crate::overflow::Fold<'a>,
    ) -> Vec<Cell<'a>> {
        let overflow = || {
            // Once only: a second placement would be a second count of the
            // same cells. A folded group counts as the cells it folds.
            (!fold.slots.iter().any(|slot| slot.id == ModuleId::Overflow)).then(|| {
                let count = fold.current.iter().map(|&id| self.config.cells(id)).sum();
                Cell::alone(ModuleId::Overflow, crate::overflow::cell(count, ctx))
            })
        };
        match placed {
            ModuleId::Overflow => overflow().into_iter().collect(),
            ModuleId::Group(_) => {
                let hosts = host == Some(placed);
                let mut cells: Vec<Cell<'a>> = hosts.then(overflow).flatten().into_iter().collect();
                let mut first = true;
                let members = self.config.members(placed).iter().copied();
                for member in members.chain([placed]) {
                    let Some(content) = self.bar_cell(member, ctx) else {
                        continue;
                    };
                    cells.push(Cell {
                        id: member,
                        fold_id: placed,
                        island: match first {
                            true => crate::theme::Island::Start,
                            false => crate::theme::Island::Join,
                        },
                        after: (first && hosts).then_some(ModuleId::Overflow),
                        content,
                    });
                    first = false;
                }
                cells
            }
            id => self
                .modules
                .view(id, ctx)
                .map(|content| Cell::alone(id, content))
                .into_iter()
                .collect(),
        }
    }

    /// What `id` draws on the bar: its module's cell, except a quick group's
    /// member, which leaves it to the control center while it is only a tile
    /// there ([`modules::group::member_cell`]).
    fn bar_cell<'a>(&'a self, id: ModuleId, ctx: &Ctx) -> Option<Element<'a, Message>> {
        let quick = self
            .config
            .group_of(id)
            .and_then(|group| self.config.group(group))
            .is_some_and(|group| group.layout == crate::config::GroupLayout::Quick);
        match quick {
            true => modules::group::member_cell(&self.modules, id, ctx),
            false => self.modules.view(id, ctx),
        }
    }

    fn island_group<'a>(
        &'a self,
        surface: SurfaceId,
        island: Option<crate::theme::Island>,
        members: Vec<(ModuleId, usize, Element<'a, Message>)>,
        ctx: &Ctx,
        fold: &crate::overflow::Fold<'a>,
    ) -> Element<'a, Message> {
        let height = Length::Fixed(self.config.height as f32);
        let last = members.len().saturating_sub(1);
        let island = island.unwrap_or(crate::theme::Island::Flat);
        let mut inner = widget::Row::new().align_y(Alignment::Center).height(height);

        for (index, (id, slot, content)) in members.into_iter().enumerate() {
            let radius = match (index == 0, index == last) {
                (true, true) => [crate::theme::ISLAND_RADIUS; 4],
                (true, false) => [
                    crate::theme::ISLAND_RADIUS,
                    0.0,
                    0.0,
                    crate::theme::ISLAND_RADIUS,
                ],
                (false, true) => [
                    0.0,
                    crate::theme::ISLAND_RADIUS,
                    crate::theme::ISLAND_RADIUS,
                    0.0,
                ],
                (false, false) => [0.0; 4],
            };
            let cell = self.cell(surface, island, id, content, radius, ctx);
            // Track the visible cell, including its region's scroll
            // translation. Only a cell that can open a popup is tracked: the
            // rectangle is read in exactly one place, to anchor that popup,
            // and the tracker reports changed geometry and the geometry
            // behind a click.
            let cell = match self.has_popup(surface, id) {
                true => self.tracker.container((surface, id), cell),
                false => cell,
            };
            inner = inner.push(fold.probe(slot, cell));
            // Joined cells share one pill; the hairline is what still says
            // they are two things. One device pixel, so every seam on the bar
            // is the same weight at a fractional scale.
            if index != last {
                inner = inner.push(crate::hairline::vertical(
                    ctx.palette.hairline(),
                    (ctx.height as f32 * 0.45).round(),
                    ctx.scale,
                ));
            }
        }

        inner
            .apply(widget::container)
            .height(height)
            .class(crate::theme::island(ctx.palette, island))
            .into()
    }

    /// One cell: `content` padded, clickable when it has a popup, lit under the
    /// pointer against the `island` it sits on, with its right-click verb.
    fn cell<'a>(
        &'a self,
        surface: SurfaceId,
        island: crate::theme::Island,
        id: ModuleId,
        content: Element<'a, Message>,
        radius: [f32; 4],
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let height = Length::Fixed(self.config.height as f32);
        // What the cells sit on, so a hover lifts away from it instead of
        // painting one flat colour that vanishes on the lighter roles.
        let island_bg = island
            .color(&ctx.palette)
            .unwrap_or_else(|| ctx.palette.bar_bg());
        // A state test, not a build: laying out one bar frame must not
        // construct the popup contents of every module on the bar.
        let has_popup = self.has_popup(surface, id);
        // A strip of its own targets (workspaces, windows) lights each target
        // under the pointer; lighting the whole island as well would say one
        // click does one thing when every item does its own. Its popup stays
        // reachable through the right-click below.
        let clickable = has_popup && !matches!(id, ModuleId::Workspaces | ModuleId::Taskbar);
        // A clickable cell lights up under the pointer, the way the waybar
        // `:hover` rules did; a passive one is a plain container and stays
        // inert. The button carries the click, `fill` carries the paint: it
        // fades between the island colour and the lift instead of swapping
        // one flat style for another on the frame the pointer arrives.
        let cell: Element<'a, Message> = if clickable {
            // The inner container is what centers: a `button` lays its
            // content out at the top of its bounds, so without this a cell
            // whose content is shorter than the bar — every icon — sits
            // high by half the slack.
            let content = content
                .apply(widget::container)
                .height(height)
                .align_y(Alignment::Center);
            let button = widget::button::custom(content)
                .padding([0.0, modules::ISLAND_PADDING])
                .height(height)
                .class(crate::theme::cell(ctx.palette.fg(), radius))
                .on_press(Message::Toggle(surface, id));
            crate::fill::fill(
                button,
                crate::fill::Fill {
                    base: None,
                    over: Some(ctx.palette.hover_over(island_bg)),
                    pressed: Some(ctx.palette.press_over(island_bg)),
                },
                radius,
            )
        } else {
            content
                .apply(widget::container)
                .padding([0.0, modules::ISLAND_PADDING])
                .height(height)
                .align_y(Alignment::Center)
                .into()
        };
        // Right-click: the module's one obvious verb, done in place. It
        // wraps *outside* the button, which claims only left presses, so
        // both buttons keep working on the same cell. A module with no verb
        // of its own gets its popup, which is how the window list stays
        // reachable now that the taskbar strip is nothing but items, each
        // eating its own left click.
        let on_right = self
            .modules
            .right_click(id)
            .or_else(|| has_popup.then(|| Message::Toggle(surface, id)));
        match on_right {
            Some(message) => modules::pointer::Pointer::new(cell)
                .on_right(message)
                .wrap(),
            None => cell,
        }
    }
}

/// Where a popup hangs from; see [`Bar::placement`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum Placement {
    /// Centred under this rectangle.
    Under(Rectangle),
    /// Its right edge at `right`, under a bar cell `height` tall at `y`,
    /// growing to the left.
    Ending { right: f32, y: f32, height: f32 },
}

/// The control center's right edge under a cell ending at `right`: there, or
/// far enough in from the output's left edge that both columns fit. A popup
/// that would run off the left the compositor flips to grow rightward, and
/// the control center, the right column, would jump away from the pointer
/// the moment a menu opened.
fn quick_right(right: f32) -> f32 {
    right.max(QUICK_WIDTH + POPUP_EDGE)
}

fn popup_positioner(
    placement: Placement,
    size: (u32, u32),
    (min, max): (f32, f32),
) -> SctkPositioner {
    use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
        Anchor, Gravity,
    };
    let (anchor, edge, gravity) = match placement {
        Placement::Under(anchor) => (anchor, Anchor::Bottom, Gravity::Bottom),
        // A resize repositions the popup with this same positioner, so it
        // keeps its right edge as it grows.
        Placement::Ending { right, y, height } => (
            Rectangle {
                x: right - 1.0,
                y,
                width: 1.0,
                height,
            },
            Anchor::BottomRight,
            Gravity::BottomLeft,
        ),
    };
    SctkPositioner {
        size: Some(size),
        size_limits: Limits::NONE
            .min_width(min)
            .min_height(1.0)
            .max_width(max)
            .max_height(POPUP_MAX_HEIGHT),
        anchor_rect: Rectangle {
            x: anchor.x.round() as i32,
            y: anchor.y.round() as i32,
            width: anchor.width.round().max(1.0) as i32,
            height: anchor.height.round().max(1.0) as i32,
        },
        anchor: edge,
        gravity,
        // slide_x | slide_y | flip_x | flip_y
        constraint_adjustment: 15,
        offset: (0, 4),
        reactive: true,
    }
}

/// The next beat of `period` on the bar's shared sampling grid.
///
/// Every periodic reader in the bar (cpu, memory, gpu, the network popup's
/// rates) sleeps until a multiple of its period counted from one process-wide
/// origin, instead of `period` after its own last read. Deadlines that land on
/// the same instant land in the same timer-wheel slot, so the runtime wakes
/// once per beat for all of them rather than once per reader at three
/// unrelated phases, and their messages reach the bar together and share one
/// frame.
///
/// At least half a period away, so every window a reader measures is at least
/// that long: a reader that has just taken its first reading, at any phase of
/// the grid, does not take its second a few milliseconds later and divide a
/// tick of `/proc/stat` by nothing. A reader that wakes on a beat and reads
/// in less than half a period meets the very next one.
pub fn beat(period: std::time::Duration) -> tokio::time::Instant {
    static ORIGIN: std::sync::LazyLock<tokio::time::Instant> =
        std::sync::LazyLock::new(tokio::time::Instant::now);
    let elapsed = ORIGIN.elapsed().as_nanos();
    let period_ns = period.as_nanos().max(1);
    let beats = (elapsed + period_ns / 2) / period_ns + 1;
    *ORIGIN + std::time::Duration::from_nanos((beats * period_ns) as u64)
}

/// Both tasks, without a batch when either is empty. `Task::batch` always
/// builds and spawns a stream, even around two empty tasks, and this runs after
/// every message the bar handles.
fn join(first: Task<Message>, second: Task<Message>) -> Task<Message> {
    // Every task constructor that does work counts one unit, so zero units is
    // a task with nothing to run.
    match (first.units(), second.units()) {
        (_, 0) => first,
        (0, _) => second,
        _ => Task::batch([first, second]),
    }
}

/// Wall clock for a `Ctx::now_ms` timestamp.
///
/// A timestamp is absolute, so it converts straight into the system zone: going
/// through a named zone first costs a tz-database lookup and a second zone
/// construction for a value that is thrown away.
pub fn local(now_ms: i64) -> jiff::Zoned {
    jiff::Timestamp::from_millisecond(now_ms)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_zoned(jiff::tz::TimeZone::system())
}

/// The bar's own clock, aligned to the boundary it renders: every module that
/// shows a wall-clock time flips at the same instant, and the bar sleeps a full
/// minute unless a module renders per-second detail.
///
/// The alignment lives *inside* the stream. Recomputing the interval outside it
/// would change the subscription's identity on every update, and iced would
/// tear the timer down and start a new one each time — which fires immediately,
/// so the bar would spin instead of tick.
fn tick(fast: bool) -> Subscription<Message> {
    Subscription::run_with(fast, |fast| {
        let fast = *fast;
        cosmic::iced::stream::channel(1, async move |mut sender| {
            use cosmic::iced::futures::SinkExt;

            loop {
                let now = jiff::Zoned::now();
                let into_second = now.millisecond() as u64;
                let wait = if fast {
                    1_000 - into_second
                } else {
                    60_000 - (now.second() as u64 * 1_000 + into_second)
                };
                tokio::time::sleep(std::time::Duration::from_millis(wait.max(20))).await;
                if sender.send(Message::Tick).await.is_err() {
                    return;
                }
            }
        })
    })
}

#[cfg(test)]
mod beat_tests {
    use std::time::Duration;

    #[test]
    fn readers_of_one_period_share_a_deadline() {
        let period = Duration::from_millis(50);
        let first = super::beat(period);
        std::thread::sleep(Duration::from_millis(3));
        let second = super::beat(period);
        // Unless the 3 ms straddled a beat, both name the same instant.
        assert!(first == second || second - first == period);
        // A reader of a multiple of the period meets the faster one's beats.
        let slow = super::beat(period * 4);
        let fast = super::beat(period);
        assert!(slow >= fast);
        assert_eq!((slow - fast).as_nanos() % period.as_nanos(), 0);
    }

    #[test]
    fn a_beat_is_never_less_than_half_a_period_away() {
        let period = Duration::from_millis(40);
        for _ in 0..20 {
            let now = tokio::time::Instant::now();
            let next = super::beat(period);
            assert!(next - now >= period / 2, "{:?}", next - now);
            assert!(next - now <= period * 3 / 2 + Duration::from_millis(1));
            std::thread::sleep(Duration::from_millis(7));
        }
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    #[test]
    fn a_popup_changes_with_its_module_and_shared_state_only() {
        let mut revisions = Revisions::default();
        let cpu = revisions.popup(ModuleId::Cpu, &[]);
        let overflow = revisions.popup(ModuleId::Overflow, &[]);

        revisions.record(Some(ModuleId::Memory));
        assert_eq!(revisions.popup(ModuleId::Cpu, &[]), cpu);
        assert_ne!(revisions.popup(ModuleId::Overflow, &[]), overflow);

        revisions.record(Some(ModuleId::Cpu));
        let cpu_after = revisions.popup(ModuleId::Cpu, &[]);
        assert_ne!(cpu_after, cpu);

        revisions.record(None);
        assert_ne!(revisions.popup(ModuleId::Cpu, &[]), cpu_after);
        assert_eq!(revisions.all, 3);
    }

    #[test]
    fn a_group_popup_changes_with_any_of_its_members() {
        let mut revisions = Revisions::default();
        let group = ModuleId::group("system");
        let members = [ModuleId::Cpu, ModuleId::Memory];
        let before = revisions.popup(group, &members);
        revisions.record(Some(ModuleId::Volume));
        assert_eq!(revisions.popup(group, &members), before);
        for member in members {
            let before = revisions.popup(group, &members);
            revisions.record(Some(member));
            assert_ne!(revisions.popup(group, &members), before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::Application;
    use cosmic::iced::event::wayland::PopupEvent;

    #[test]
    fn the_control_center_keeps_room_for_a_menu_on_its_left() {
        assert_eq!(quick_right(2000.0), 2000.0);
        assert_eq!(quick_right(300.0), QUICK_WIDTH + POPUP_EDGE);
    }

    // Date and power always have a popup, so neither needs live data.
    const A: ModuleId = ModuleId::Date;
    const B: ModuleId = ModuleId::Power;

    /// A popup request as libcosmic receives it.
    #[derive(Debug, PartialEq)]
    enum Sent {
        Open(SurfaceId),
        Destroy(SurfaceId),
        Reposition(SurfaceId),
    }

    struct Harness {
        bar: Bar,
        parent: SurfaceId,
    }

    impl Harness {
        fn new() -> Self {
            Self::with(Config::default())
        }

        fn with(config: Config) -> Self {
            Self {
                bar: Bar::init(Core::default(), config).0,
                parent: SurfaceId::unique(),
            }
        }

        /// Runs one update and returns the popup requests it sends right away,
        /// and whether anything is left running (the teardown backstop).
        fn step(&mut self, message: Message) -> (Vec<Sent>, bool) {
            use cosmic::iced::runtime::{Action, platform_specific, task};
            use futures::{FutureExt, StreamExt};
            use platform_specific::wayland::{self, popup};

            let Some(mut stream) = task::into_stream(self.bar.update(message)) else {
                return (Vec::new(), false);
            };
            let mut sent = Vec::new();
            loop {
                match stream.next().now_or_never() {
                    Some(Some(Action::PlatformSpecific(platform_specific::Action::Wayland(
                        wayland::Action::Popup(action),
                    )))) => sent.push(match action {
                        popup::Action::Popup { popup } => Sent::Open(popup.id),
                        popup::Action::Destroy { id } => Sent::Destroy(id),
                        popup::Action::Reposition { id, .. } => Sent::Reposition(id),
                        other => panic!("unexpected popup action {other:?}"),
                    }),
                    Some(Some(_)) => {}
                    Some(None) => return (sent, false),
                    None => return (sent, true),
                }
            }
        }

        fn toggle(&mut self, module: ModuleId) -> (Vec<Sent>, bool) {
            self.step(Message::Toggle(self.parent, module))
        }

        fn done(&mut self, id: SurfaceId) -> (Vec<Sent>, bool) {
            self.step(Message::PopupEvent(PopupEvent::Done, id))
        }

        /// iced reports the popup's window open.
        fn opened(&mut self) {
            let id = self.id();
            self.step(Message::Sized(id, 420.0));
        }

        fn id(&self) -> SurfaceId {
            self.bar.popup.as_ref().expect("a popup").id
        }

        fn module(&self) -> Option<ModuleId> {
            self.bar.popup.as_ref().map(|popup| popup.module)
        }

        fn expanded(&self) -> Option<ModuleId> {
            self.bar.popup.as_ref().and_then(|popup| popup.expanded)
        }
    }

    /// A tabs group of the two modules that always have a popup.
    fn grouped() -> (Harness, ModuleId) {
        let config = Config::from_toml(
            r#"
            left = []
            center = []
            right = ["group:pair"]
            [groups.pair]
            members = ["date", "power"]
            "#,
        )
        .unwrap();
        (Harness::with(config), ModuleId::group("pair"))
    }

    #[tokio::test]
    async fn a_member_opens_its_groups_popup_and_another_only_switches_the_part() {
        let (mut h, pair) = grouped();
        let (sent, _) = h.toggle(A);
        let id = h.id();
        assert_eq!(sent, [Sent::Open(id)]);
        assert_eq!((h.module(), h.expanded()), (Some(pair), Some(A)));
        // The pointer is on the island and then in the popup; the popup does
        // not chase it.
        assert_eq!(h.toggle(B), (vec![], false));
        assert_eq!((h.id(), h.expanded()), (id, Some(B)));
        assert_eq!(h.step(Message::Expand(Some(A))), (vec![], false));
        assert_eq!(h.expanded(), Some(A));
        // Tabs always show one: collapsing lands on the first.
        h.step(Message::Expand(None));
        assert_eq!(h.expanded(), Some(A));
        // The expanded member again closes it.
        assert_eq!(h.toggle(A), (vec![Sent::Destroy(id)], true));
        assert_eq!(h.module(), None);
    }

    #[tokio::test]
    async fn a_quick_member_opens_its_own_popup_and_the_group_the_control_center() {
        let config = Config::from_toml(
            r#"
            left = []
            center = []
            right = ["group:pair"]
            [groups.pair]
            members = ["date", "power"]
            layout = "quick"
            "#,
        )
        .unwrap();
        let pair = ModuleId::group("pair");
        let mut h = Harness::with(config);
        let (sent, _) = h.toggle(A);
        let id = h.id();
        assert_eq!(sent, [Sent::Open(id)]);
        assert_eq!((h.module(), h.expanded()), (Some(A), None));
        // Another cell of the island moves the one popup to its own.
        h.opened();
        assert_eq!(h.toggle(pair), (vec![Sent::Reposition(id)], false));
        assert_eq!((h.module(), h.expanded()), (Some(pair), None));
        // A tile's chevron opens a member's menu beside the control center.
        h.step(Message::Expand(Some(B)));
        assert_eq!((h.module(), h.expanded()), (Some(pair), Some(B)));
        // The control center's cell again closes it.
        assert_eq!(h.toggle(pair), (vec![Sent::Destroy(id)], false));
        assert_eq!(h.module(), None);
        assert_eq!(h.bar.config.cells(pair), 3);
    }

    #[tokio::test]
    async fn a_group_toggled_by_name_opens_on_its_first_tab_and_closes_whole() {
        let (mut h, pair) = grouped();
        h.toggle(pair);
        let id = h.id();
        assert_eq!((h.module(), h.expanded()), (Some(pair), Some(A)));
        assert_eq!(h.toggle(pair), (vec![Sent::Destroy(id)], true));
    }

    #[tokio::test]
    async fn a_shipped_group_that_is_not_placed_opens_nothing() {
        let (mut h, _) = grouped();
        assert_eq!(h.toggle(ModuleId::group("status")), (vec![], false));
        assert_eq!(h.module(), None);
    }

    #[tokio::test]
    async fn an_answer_closes_the_group_popup_only_while_its_part_is_shown() {
        let (mut h, _) = grouped();
        h.toggle(B);
        let id = h.id();
        assert_eq!(h.step(Message::ClosePopupOf(A)), (vec![], false));
        assert!(h.module().is_some());
        assert_eq!(
            h.step(Message::ClosePopupOf(B)),
            (vec![Sent::Destroy(id)], true)
        );
    }

    #[tokio::test]
    async fn popup_asked_for_during_teardown_is_sent_after_done() {
        let mut h = Harness::new();
        let (sent, _) = h.toggle(A);
        let old = h.id();
        assert_eq!(sent, [Sent::Open(old)]);
        h.opened();

        // Seen open, so its Done is certain: no backstop.
        assert_eq!(h.toggle(A), (vec![Sent::Destroy(old)], false));
        assert_eq!(h.toggle(B), (vec![], false), "held back");
        // Moving to another cell meanwhile only retargets it.
        assert_eq!(h.toggle(A), (vec![], false));
        assert_eq!(h.done(SurfaceId::unique()), (vec![], false));

        let (sent, _) = h.done(old);
        let new = h.id();
        assert_ne!(new, old);
        assert_eq!((sent, h.module()), (vec![Sent::Open(new)], Some(A)));
        // A second Done, or the backstop, for the old one changes nothing.
        assert_eq!(h.done(old), (vec![], false));
        assert_eq!(h.step(Message::TeardownOverdue(old)), (vec![], false));
        assert_eq!(h.module(), Some(A));
    }

    #[tokio::test]
    async fn closing_a_held_back_popup_sends_nothing() {
        let mut h = Harness::new();
        h.toggle(A);
        let old = h.id();
        h.opened();
        assert_eq!(
            h.step(Message::ClosePopup),
            (vec![Sent::Destroy(old)], false)
        );
        h.toggle(B);
        assert_eq!(h.toggle(B), (vec![], false));
        h.toggle(A);
        assert_eq!(
            h.step(Message::Control(crate::control::Command::Close)),
            (vec![], false)
        );
        assert_eq!((h.done(old), h.module()), ((vec![], false), None));
    }

    #[tokio::test]
    async fn popup_on_another_bar_waits_for_the_old_one() {
        let mut h = Harness::new();
        h.toggle(A);
        let old = h.id();
        h.opened();
        h.parent = SurfaceId::unique();
        assert_eq!(h.toggle(A), (vec![Sent::Destroy(old)], false));
        let (sent, _) = h.done(old);
        assert_eq!(sent, [Sent::Open(h.id())]);
        assert_eq!(
            h.bar.popup.as_ref().map(|popup| popup.parent),
            Some(h.parent)
        );
    }

    #[tokio::test]
    async fn a_held_back_keybind_popup_has_the_keyboard_while_it_waits() {
        let mut h = Harness::new();
        h.toggle(A);
        let old = h.id();
        let pointer = h.parent;
        h.opened();
        assert_eq!(h.bar.exclusive, Some(pointer), "lets the grab have it");

        // A keybind opens B on another bar while A is torn down. The keyboard
        // moves at once, or typing would reach the window under the popup
        // for as long as the teardown takes.
        let keybind = SurfaceId::unique();
        let _ = h.bar.toggle_popup(keybind, B, false);
        h.step(Message::CursorLeft);
        assert!(!h.bar.popup.as_ref().unwrap().requested, "held back");
        assert_eq!(h.bar.exclusive, Some(keybind));
        let (sent, _) = h.done(old);
        assert_eq!(sent, [Sent::Open(h.id())]);
        assert_eq!(h.bar.exclusive, Some(keybind));

        // Dropped before it was ever sent, it gives the keyboard straight back.
        h.toggle(A);
        let _ = h.bar.toggle_popup(keybind, B, false);
        h.step(Message::CursorLeft);
        h.step(Message::ClosePopup);
        assert_eq!((h.bar.popup.is_none(), h.bar.exclusive), (true, None));
    }

    #[tokio::test]
    async fn interactivity_reaches_the_compositor_before_the_popup() {
        use cosmic::iced::runtime::{Action, platform_specific, task};
        use futures::{FutureExt, StreamExt};
        use platform_specific::wayland::{self, layer_surface, popup};

        let mut h = Harness::new();
        let mut stream = task::into_stream(h.bar.update(Message::Toggle(h.parent, A))).unwrap();
        let mut order = Vec::new();
        while let Some(Some(action)) = stream.next().now_or_never() {
            match action {
                Action::PlatformSpecific(platform_specific::Action::Wayland(
                    wayland::Action::LayerSurface(layer_surface::Action::KeyboardInteractivity {
                        keyboard_interactivity,
                        ..
                    }),
                )) => order.push(format!("{keyboard_interactivity:?}")),
                Action::PlatformSpecific(platform_specific::Action::Wayland(
                    wayland::Action::Popup(popup::Action::Popup { .. }),
                )) => order.push("popup".into()),
                _ => {}
            }
        }
        assert_eq!(order, ["Exclusive", "popup"]);
    }

    #[tokio::test]
    async fn popup_closed_before_it_opened_arms_the_backstop() {
        let mut h = Harness::new();
        h.toggle(A);
        let old = h.id();
        // libcosmic may have dropped it, and then no Done comes.
        assert_eq!(h.toggle(A), (vec![Sent::Destroy(old)], true));
        h.toggle(B);
        let (sent, _) = h.step(Message::TeardownOverdue(old));
        assert_eq!((sent, h.module()), (vec![Sent::Open(h.id())], Some(B)));
        assert_eq!(
            h.done(old),
            (vec![], false),
            "a late Done belongs to nothing"
        );
    }

    #[tokio::test]
    async fn moving_between_cells_repositions_an_open_popup() {
        let mut h = Harness::new();
        h.toggle(A);
        let id = h.id();
        assert_eq!(h.toggle(B), (vec![Sent::Reposition(id)], false));
        assert_eq!((h.id(), h.module()), (id, Some(B)));
    }

    #[tokio::test]
    async fn compositor_dismissal_needs_no_wait() {
        let mut h = Harness::new();
        h.toggle(A);
        let old = h.id();
        assert_eq!(h.done(old), (vec![], false));
        let (sent, _) = h.toggle(B);
        assert_eq!(sent, [Sent::Open(h.id())]);
    }
}
