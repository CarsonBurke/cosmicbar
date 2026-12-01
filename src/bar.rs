//! The bar application: one wlr-layer-shell surface per output, plus the
//! popup surfaces its modules open.

use std::collections::HashMap;

use crate::tracked::{Tracker, Update as RectangleUpdate};
use cosmic::app::{Core, Task};
use cosmic::cctk::sctk::reexports::client::protocol::wl_output::WlOutput;
use cosmic::cctk::sctk::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer};
use cosmic::iced::event::wayland::{Event as WaylandEvent, OutputEvent};
use cosmic::iced::event::{self, listen_with};
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    destroy_layer_surface, get_layer_surface,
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
use crate::modules::{self, Ctx, ModuleId, Modules};

/// Popup width bounds; the height follows the content.
const POPUP_MIN_WIDTH: f32 = 280.0;
pub const POPUP_MAX_WIDTH: f32 = 420.0;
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
    Rect(RectangleUpdate),
    /// A module was clicked on a particular bar surface.
    Toggle(SurfaceId, ModuleId),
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
    /// A module's own event.
    Module(modules::ModuleEvent),
    /// Wall-clock tick: minute aligned, or per-second while a module asks.
    Tick,
    /// A key nothing on the surface it reached took, while a popup is open.
    /// It goes on to the popup's focused slider; see [`crate::slider::route`].
    PopupKey(SurfaceId, cosmic::iced::keyboard::Key),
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
            Self::Rect(RectangleUpdate::Init(_)) => "Rect(Init)".into(),
            Self::Rect(RectangleUpdate::Rectangle(((_, id), Some(rect)))) => {
                format!(
                    "Rect({} @ {},{} {}x{})",
                    id.name(),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height
                )
            }
            Self::Rect(RectangleUpdate::Rectangle(((_, id), None))) => {
                format!("Rect({} hidden)", id.name())
            }
            Self::Toggle(_, id) => format!("Toggle({})", id.name()),
            Self::ClosePopup => "ClosePopup".into(),
            Self::ClosePopupOf(id) => format!("ClosePopupOf({})", id.name()),
            Self::Control(command) => format!("Control({command:?})"),
            Self::PopupEvent(event, id) => format!("PopupEvent({event:?}, {id:?})"),
            Self::Module(event) => format!("Module({})", event.label()),
            Self::Tick => "Tick".into(),
            Self::CursorLeft => "CursorLeft".into(),
            Self::PopupKey(_, key) => format!("PopupKey({key:?})"),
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

struct Popup {
    id: SurfaceId,
    parent: SurfaceId,
    module: ModuleId,
    /// Last compositor-confirmed geometry, required by xdg-popup reposition.
    size: (u32, u32),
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
    tracker: Option<Tracker>,
    rects: HashMap<TrackedRect, Rectangle>,
    /// Where the bars' layouts send fold plans, once its subscription is up.
    fold_reporter: Option<crate::overflow::Reporter>,
}

impl cosmic::Application for Bar {
    type Executor = cosmic::executor::Default;
    type Flags = Config;
    type Message = Message;
    const APP_ID: &'static str = "dev.cosmicbar.Bar";

    fn init(core: Core, config: Config) -> (Self, Task<Message>) {
        let mut modules = Modules::default();
        modules.sync_extensions(&config);
        (
            Self {
                core,
                now: jiff::Zoned::now(),
                config,
                modules,
                outputs: Vec::new(),
                bars: Vec::new(),
                popup: None,
                tracker: None,
                rects: HashMap::new(),
                fold_reporter: None,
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
            Message::Rect(RectangleUpdate::Init(tracker)) => {
                self.tracker = Some(tracker);
                Task::none()
            }
            Message::Rect(RectangleUpdate::Rectangle((key, rect))) => {
                if let Some(rect) = rect {
                    self.rects.insert(key, rect);
                } else {
                    self.rects.remove(&key);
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
                Some(popup) if popup.module == module => self.close_popup(),
                _ => Task::none(),
            },
            Message::PopupEvent(cosmic::iced::event::wayland::PopupEvent::Done, id) => {
                // The compositor already destroyed it; only our state is stale.
                if self.popup.as_ref().is_some_and(|popup| popup.id == id) {
                    self.popup = None;
                }
                Task::none()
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
                self.modules.date.sync_today(self.now.date());
                Task::none()
            }
            // Nothing to change: the point is the frame this message causes.
            Message::CursorLeft => Task::none(),
            // A key the popup saw itself already reached its widgets; only one
            // that landed on a bar surface needs carrying over.
            Message::PopupKey(surface, key) => match &self.popup {
                Some(popup) if popup.id != surface => crate::slider::route(key),
                _ => Task::none(),
            },
            // Popups resize too; only a bar has a width or a scale to keep.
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
                    None => Task::none(),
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
        // Extensions are told which popup is open here rather than at each site
        // that opens or closes one: the compositor dismisses popups on its own,
        // so the only reliable moment is after whatever just happened.
        self.modules
            .set_popup(self.popup.as_ref().map(|popup| popup.module));
        crate::slider::set_routing(self.popup.is_some());
        task
    }

    fn subscription(&self) -> Subscription<Message> {
        let open = self.popup.as_ref().map(|popup| popup.module);
        let mut subscriptions = self.modules.subscriptions(&self.config, open);

        subscriptions.push(tick(self.modules.fast_tick(&self.config, open)));

        subscriptions.push(crate::control::subscription());
        subscriptions.push(Config::watch());

        subscriptions.push(crate::tracked::subscription());
        subscriptions.push(crate::overflow::subscription());

        subscriptions.push(listen_with(|event, status, id| {
            // Seat state for the popup's sliders, which iced never tells (see
            // `slider`). Recorded in place: no message, no rebuild.
            if let Some(modifiers) = seat_modifiers(&event) {
                crate::slider::modifiers_changed(modifiers);
            }
            match event {
                // A key a popup's slider could use, that nothing where it
                // landed took. Read here rather than by a listener of its own
                // while a popup is open: every listener is handed every event,
                // pointer motion included, on its own channel and wake. And
                // only while a popup is open, or each arrow key on a focused
                // bar would rebuild every surface to do nothing.
                event::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                    key, ..
                }) if status == event::Status::Ignored
                    && crate::slider::routing()
                    && crate::slider::steps(&key) =>
                {
                    Some(Message::PopupKey(id, key))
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
            // OnDemand (not None): a wlr-layer-shell popup grab is only
            // granted to a surface that can take keyboard focus, and the
            // grab is what dismisses a popup when you click elsewhere.
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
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
        self.rects
            .retain(|(surface, _), _| *surface != removed.surface);
        let mut tasks = vec![destroy_layer_surface(removed.surface)];
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.parent == removed.surface)
            && let Some(popup) = self.popup.take()
        {
            tasks.push(destroy_popup(popup.id));
        }
        Task::batch(tasks)
    }

    /// Re-read the config file. Layout, palette and height are picked up live;
    /// a bar surface only has to be rebuilt when its output set, layer or height
    /// changed, and a popup for a module that is no longer placed is dropped.
    fn reload(&mut self) -> Task<Message> {
        let previous = std::mem::replace(&mut self.config, Config::load());
        crate::theme::set_font(crate::theme::font(self.config.font_weight_bold));
        crate::theme::set_icon_font(crate::theme::icon_font(self.config.font_weight_bold));
        self.modules.sync_extensions(&self.config);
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

    fn close_popup(&mut self) -> Task<Message> {
        match self.popup.take() {
            Some(popup) => destroy_popup(popup.id),
            None => Task::none(),
        }
    }

    fn toggle_popup(&mut self, parent: SurfaceId, module: ModuleId, grab: bool) -> Task<Message> {
        let already_open = self
            .popup
            .as_ref()
            .is_some_and(|popup| popup.module == module && popup.parent == parent);
        if already_open || !self.has_popup(parent, module) {
            return self.close_popup();
        }

        // A folded cell is not on the bar, and the rectangle it last reported
        // is where it used to be: its popup hangs from the `⋯` cell instead.
        let anchor_cell = match self.folded(parent).contains(&module) {
            true => ModuleId::Overflow,
            false => module,
        };
        let anchor = self
            .rects
            .get(&(parent, anchor_cell))
            .copied()
            .unwrap_or(Rectangle {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: self.config.height as f32,
            });
        let size = self.popup.as_ref().map_or((360, 240), |popup| popup.size);
        let positioner = popup_positioner(anchor, size, module);

        // Keep the grabbing xdg-popup alive while moving between cells on the
        // same bar. Destroying it and creating a replacement in one update races
        // the compositor's `popup_done` and can consume the click without ever
        // mapping the replacement. Reposition is the protocol operation made
        // for this case; it also preserves the grab and lets the content
        // transition without flashing a second surface.
        if let Some(popup) = self.popup.as_mut().filter(|popup| popup.parent == parent) {
            popup.module = module;
            return reposition(popup.id, positioner);
        }

        let previous = self.popup.take();
        let id = SurfaceId::unique();
        self.popup = Some(Popup {
            id,
            parent,
            module,
            size: (360, 240),
        });
        log::debug!(
            "opening popup {id:?} for {} on {parent:?}, anchor {anchor:?}, grab={grab}",
            module.name()
        );

        let open = get_popup(SctkPopupSettings {
            parent,
            id,
            positioner,
            parent_size: None,
            // A pointer-driven popup grabs so a click elsewhere dismisses it;
            // a keybind-driven one has no serial to grab with.
            grab,
            close_with_children: true,
            input_zone: None,
        });

        match previous {
            Some(previous) => destroy_popup(previous.id).chain(open),
            None => open,
        }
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

        autosize::autosize(
            crate::popup::transition(
                crate::hover::guard(content)
                    .apply(widget::container)
                    .class(crate::theme::popup(ctx.palette)),
                popup.module,
            ),
            AUTOSIZE_ID.clone(),
        )
        .limits(
            Limits::NONE
                .min_width(popup_min_width(popup.module))
                .min_height(1.0)
                .max_width(popup_max_width(popup.module))
                .max_height(POPUP_MAX_HEIGHT),
        )
        .into()
    }

    /// Whether `id` has a popup to open from `surface`: the `⋯` cell has one
    /// while that bar folds something, any other cell when its module does.
    fn has_popup(&self, surface: SurfaceId, id: ModuleId) -> bool {
        match id {
            ModuleId::Overflow => !self.folded(surface).is_empty(),
            id => self.modules.has_popup(id),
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
        for id in self.config.modules() {
            if !folded.contains(&id) || listed.contains(&id) {
                continue;
            }
            listed.push(id);
            let Some(content) = self.modules.view(id, ctx) else {
                continue;
            };
            let line = widget::Row::new()
                .push(content)
                .push(widget::space::horizontal().width(Length::Fill))
                .push(crate::popup::detail(crate::overflow::name(id), ctx))
                .spacing(crate::popup::ROW_GAP)
                .align_y(Alignment::Center);
            let row = crate::popup::row(
                line,
                ctx.palette,
                self.modules
                    .has_popup(id)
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

        // One slot per placement, and one for the `⋯` cell.
        let capacity =
            self.config.left.len() + self.config.center.len() + self.config.right.len() + 1;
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
        // The `⋯` cell goes where the config places it, or else at the inner
        // end of the right region, beside the status cells it mostly holds.
        let implicit = (!self.config.wants(ModuleId::Overflow)).then_some(ModuleId::Overflow);
        let regions = [
            self.region(
                surface,
                0,
                self.config.left.iter().copied(),
                &ctx,
                &mut fold,
            ),
            self.region(
                surface,
                1,
                self.config.center.iter().copied(),
                &ctx,
                &mut fold,
            ),
            self.region(
                surface,
                2,
                implicit
                    .into_iter()
                    .chain(self.config.right.iter().copied()),
                &ctx,
                &mut fold,
            ),
        ];

        crate::hover::guard(
            crate::regions::folding(regions, self.config.height as f32, fold)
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
    /// powerline glyphs were imitating.
    ///
    /// Every cell is registered with `fold`, and a folded one is built all the
    /// same and handed to it to be measured instead of placed.
    fn region<'a>(
        &'a self,
        surface: SurfaceId,
        region: u8,
        ids: impl Iterator<Item = ModuleId>,
        ctx: &Ctx,
        fold: &mut crate::overflow::Fold<'a>,
    ) -> Element<'a, Message> {
        let height = Length::Fixed(self.config.height as f32);
        let mut row = widget::Row::new()
            .spacing(crate::regions::ISLAND_GAP)
            .align_y(Alignment::Center)
            .height(height);

        let mut group: Vec<(ModuleId, usize, Element<'a, Message>)> = Vec::new();
        let mut group_island = None;

        for id in ids {
            let content = match id {
                // Once only: a second placement would be a second count of
                // the same cells.
                ModuleId::Overflow if fold.slots.iter().any(|slot| slot.id == id) => None,
                ModuleId::Overflow => Some(crate::overflow::cell(fold.current.len(), ctx)),
                id => self.modules.view(id, ctx),
            };
            let Some(content) = content else {
                continue;
            };
            let island = id.island();
            let Some(slot) = fold.slot(crate::overflow::Slot {
                region,
                id,
                island,
                priority: crate::overflow::priority(&self.config, id),
            }) else {
                continue;
            };
            let shown = match id {
                ModuleId::Overflow => !fold.current.is_empty(),
                id => !fold.folded(id),
            };
            if !shown {
                // Padded and wrapped as on the bar, so the width it records is
                // the width it would take there.
                let radius = [crate::theme::ISLAND_RADIUS; 4];
                let cell = self.cell(surface, island.opened(), id, content, radius, ctx);
                let probe = fold.probe(slot, cell);
                fold.hide(probe);
                continue;
            }
            // A `Join` continues the island to its left; anything else closes it
            // and opens its own. There has to be an island to continue: first in
            // the region, or after a module that paints none, a `Join` opens one
            // rather than losing its background to a neighbour that has none.
            let joins = island.joins(group_island);
            if !joins && !group.is_empty() {
                row = row.push(self.island_group(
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
            group.push((id, slot, content));
        }
        if !group.is_empty() {
            row = row.push(self.island_group(surface, group_island, group, ctx, fold));
        }

        row.into()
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
            inner =
                inner.push(fold.probe(slot, self.cell(surface, island, id, content, radius, ctx)));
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
    /// pointer against the `island` it sits on, with its right-click verb and
    /// its tracked rectangle.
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
        let clickable = self.has_popup(surface, id);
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
            .or_else(|| clickable.then(|| Message::Toggle(surface, id)));
        let cell: Element<'a, Message> = match on_right {
            Some(message) => modules::pointer::Pointer::new(cell)
                .on_right(message)
                .wrap(),
            None => cell,
        };
        // Track the visible cell, including its region's scroll translation.
        // Only a cell that can open a popup is tracked: the rectangle is
        // read in exactly one place, to anchor that popup, and the tracker
        // reports changed geometry and the geometry behind a click.
        match (&self.tracker, clickable) {
            (Some(tracker), true) => tracker.container((surface, id), cell),
            _ => cell,
        }
    }
}

fn popup_min_width(module: ModuleId) -> f32 {
    if module == ModuleId::Date {
        1.0
    } else {
        POPUP_MIN_WIDTH
    }
}

fn popup_max_width(module: ModuleId) -> f32 {
    if module == ModuleId::Date {
        CALENDAR_MAX_WIDTH
    } else {
        POPUP_MAX_WIDTH
    }
}

fn popup_positioner(anchor: Rectangle, size: (u32, u32), module: ModuleId) -> SctkPositioner {
    SctkPositioner {
        size: Some(size),
        size_limits: Limits::NONE
            .min_width(popup_min_width(module))
            .min_height(1.0)
            .max_width(popup_max_width(module))
            .max_height(POPUP_MAX_HEIGHT),
        anchor_rect: Rectangle {
            x: anchor.x.round() as i32,
            y: anchor.y.round() as i32,
            width: anchor.width.round().max(1.0) as i32,
            height: anchor.height.round().max(1.0) as i32,
        },
        anchor: cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Anchor::Bottom,
        gravity: cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Gravity::Bottom,
        // slide_x | slide_y | flip_x | flip_y
        constraint_adjustment: 15,
        offset: (0, 4),
        reactive: true,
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
